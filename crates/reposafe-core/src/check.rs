use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::config::{Remote, RepoConfig};
use crate::git::{Git, GitError, path_from_bytes};
use crate::gitdir::GitDirs;
use crate::ignored::{self, IgnoredFilesOptions};
use crate::index;
use crate::local_remote;
use crate::model::{Finding, FindingKind, Level, RepoKind, RepoLocation, RepoReport};
use crate::network::{Network, RemoteState, RemoteStatus, ServerRef, absolute_url};
use crate::refs::{Pushed, RefCheck, Refs, unpushed_findings};
use crate::walk::{WalkOptions, walk_reaches};

/// How the scan that found a repo walked, which decides what it reports on its own.
#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    /// The walk's options. A nested repo the walk would reach is left to its own report.
    pub walk: WalkOptions,
    /// Which ignored files count as rebuildable.
    pub ignored_files: IgnoredFilesOptions,
}

/// Runs every check on one repo with the default options, waiting for its servers. Never
/// fails: problems become findings.
pub fn check_repo(git: &Git, network: &Network, location: RepoLocation) -> RepoReport {
    check_repo_with(git, network, location, &CheckOptions::default())
}

/// [`check_repo`] for a repo found by a walk with `options`.
pub fn check_repo_with(
    git: &Git,
    network: &Network,
    location: RepoLocation,
    options: &CheckOptions,
) -> RepoReport {
    check_repo_and_worktrees(git, network, location, options).0
}

/// [`check_repo_with`], also returning the repo's other working trees, which a scan checks too.
/// Checking one repo again this way judges it exactly as a scan does.
pub fn check_repo_and_worktrees(
    git: &Git,
    network: &Network,
    location: RepoLocation,
    options: &CheckOptions,
) -> (RepoReport, Vec<RepoLocation>) {
    let (pending, related) = start_repo_check(git, location, options, network.options().offline);
    let servers = pending
        .urls()
        .into_iter()
        .map(|url| {
            let status = network.status(&url);
            (url, status)
        })
        .collect();
    (pending.finish(git, &servers), related)
}

/// [`start_check`], plus what the repo's linked worktrees say about it: returns the check and
/// the repo's other working trees, which need checking too. A worktree list that can't be read
/// is a finding, so the repo is never shown safe without its worktrees.
pub fn start_repo_check(
    git: &Git,
    location: RepoLocation,
    options: &CheckOptions,
    offline: bool,
) -> (PendingCheck, Vec<RepoLocation>) {
    let (related, problem) = related_repos(git, &location);
    let mut pending = start_check(git, location, options, offline);
    if let Some(finding) = problem {
        pending.push_finding(finding);
    }
    pending.worktrees = related.iter().map(|r| r.path.clone()).collect();
    pending.worktrees.sort();
    (pending, related)
}

/// Runs the checks that need no server. [`PendingCheck::finish`] does the rest once the
/// servers of [`PendingCheck::urls`] have answered, so a scan never waits on the network.
pub fn start_check(
    git: &Git,
    location: RepoLocation,
    options: &CheckOptions,
    offline: bool,
) -> PendingCheck {
    let (branch, findings, refs) = match run_checks(git, &location, options) {
        Ok(local) => local,
        Err(err) => (None, vec![unreadable(&err)], None),
    };
    PendingCheck {
        location,
        branch,
        findings,
        refs,
        offline,
        worktrees: Vec::new(),
    }
}

/// A repo whose local checks are done and whose remote checks wait for its servers.
pub struct PendingCheck {
    location: RepoLocation,
    branch: Option<String>,
    findings: Vec<Finding>,
    refs: Option<RefsToCheck>,
    offline: bool,
    worktrees: Vec<std::path::PathBuf>,
}

struct RefsToCheck {
    refs: Refs,
    remotes: Vec<Remote>,
    detached_head: Option<String>,
    shared_refs: bool,
    orphan_heads: Vec<(String, String)>,
    /// Local findings reported after the unpushed work, such as legacy grafts.
    after: Vec<Finding>,
}

impl RefsToCheck {
    fn check(&self) -> RefCheck<'_> {
        RefCheck {
            detached_head: self.detached_head.as_deref(),
            shared_refs: self.shared_refs,
            orphan_heads: self.orphan_heads.clone(),
        }
    }
}

impl PendingCheck {
    /// Server URLs whose branches and tags [`PendingCheck::finish`] needs: every fetch and push
    /// URL of every remote. None offline.
    pub fn urls(&self) -> Vec<String> {
        let Some(refs) = self.refs.as_ref().filter(|_| !self.offline) else {
            return Vec::new();
        };
        let mut urls: Vec<String> = refs
            .remotes
            .iter()
            .filter(|remote| !remote.non_utf8)
            .flat_map(Remote::all_urls)
            .map(|url| absolute_url(url, &self.location.path))
            .collect();
        urls.sort();
        urls.dedup();
        urls
    }

    pub(crate) fn push_finding(&mut self, finding: Finding) {
        self.findings.push(finding);
    }

    /// Compares local work with what the servers reported, keyed by URL as in
    /// [`PendingCheck::urls`].
    pub fn finish(mut self, git: &Git, servers: &HashMap<String, Arc<RemoteStatus>>) -> RepoReport {
        let worktrees = std::mem::take(&mut self.worktrees);
        let mut report = self.finish_report(git, servers);
        report.worktrees = worktrees;
        report
    }

    fn finish_report(self, git: &Git, servers: &HashMap<String, Arc<RemoteStatus>>) -> RepoReport {
        let Self {
            location,
            branch,
            mut findings,
            refs,
            offline,
            worktrees: _,
        } = self;
        let Some(to_check) = refs else {
            return RepoReport::new(location, branch, findings);
        };
        match remote_findings(git, &location.path, &to_check, offline, servers) {
            Ok(more) => {
                findings.extend(more);
                findings.extend(to_check.after);
                RepoReport::new(location, branch, findings)
            }
            Err(err) => RepoReport::new(location, None, vec![unreadable(&err)]),
        }
    }
}

/// Reachability of every URL, then unpushed work against what the push URLs' servers have.
/// A fetch URL that differs from the push URL is checked for reachability only: pushes don't
/// go there.
fn remote_findings(
    git: &Git,
    path: &Path,
    to_check: &RefsToCheck,
    offline: bool,
    servers: &HashMap<String, Arc<RemoteStatus>>,
) -> Result<Vec<Finding>, GitError> {
    if offline {
        let pushed = Pushed::offline(&to_check.refs);
        let mut findings = unpushed_findings(git, path, &to_check.refs, &pushed, to_check.check())?;
        findings.push(
            Finding::new(
                FindingKind::Offline,
                Level::NotVerified,
                "Offline, so reposafe didn't ask the servers whether they still have the work",
            )
            .evidence("git ls-remote"),
        );
        return Ok(findings);
    }
    let mut findings = Vec::new();
    let mut live: Vec<ServerRef> = Vec::new();
    for remote in &to_check.remotes {
        if remote.non_utf8 {
            tracing::warn!(repo = ?path, remote = %remote.name, "remote URL isn't UTF-8");
            findings.push(
                Finding::new(
                    FindingKind::RemoteUnreachable,
                    Level::AtRisk,
                    format!(
                        "Remote {} has a URL that isn't valid UTF-8, so reposafe can't ask its \
                         server",
                        remote.name
                    ),
                )
                .details(remote.all_urls().into_iter().map(String::from).collect())
                .evidence(format!("git remote get-url --all {}", remote.name)),
            );
            continue;
        }
        for url in remote.all_urls() {
            let Some(status) = servers.get(&absolute_url(url, path)) else {
                continue;
            };
            let message = match status.state {
                RemoteState::Reachable => {
                    if remote.push_urls.iter().any(|u| u == url) {
                        live.extend(status.refs.iter().cloned());
                        if status.shallow {
                            findings.push(
                                Finding::new(
                                    FindingKind::UnpushedCommits,
                                    Level::NotVerified,
                                    format!(
                                        "Remote {} didn't show it has the history before its \
                                         branch tips (a shallow repo, or a server such as dumb \
                                         HTTP that doesn't say), so older commits may be only \
                                         on this disk",
                                        remote.name
                                    ),
                                )
                                .details(vec![url.to_string()])
                                .evidence(format!(
                                    "GIT_TRACE_PACKET=1 git -c protocol.version=0 ls-remote {url}"
                                )),
                            );
                        }
                    }
                    continue;
                }
                RemoteState::Unreachable => format!("Remote {} can't be reached", remote.name),
                RemoteState::AuthRefused => {
                    format!("Remote {} refused authentication", remote.name)
                }
                RemoteState::NotFound => {
                    format!("Remote {} has no repository at {url}", remote.name)
                }
            };
            let reason = status.message.as_deref().unwrap_or_default();
            findings.push(
                Finding::new(
                    FindingKind::RemoteUnreachable,
                    Level::AtRisk,
                    format!("{message}:\n{reason}"),
                )
                .details(vec![url.to_string()])
                .evidence(format!("git ls-remote {url}")),
            );
        }
    }
    let check = to_check.check();
    let pushed = Pushed::online(git, path, &to_check.refs, &live, &check)?;
    findings.extend(unpushed_findings(
        git,
        path,
        &to_check.refs,
        &pushed,
        check,
    )?);
    Ok(findings)
}

/// The other working trees of the same repository: its main working tree and linked worktrees.
///
/// Runs `git worktree list` only for repos that have linked worktrees. A scan checks these too,
/// so a worktree outside the scanned folders isn't missed, and the main repo reports the
/// branches and tags they share. When the list can't be trusted, the finding says so.
pub fn related_repos(git: &Git, location: &RepoLocation) -> (Vec<RepoLocation>, Option<Finding>) {
    let Ok(dirs) = GitDirs::resolve(location) else {
        return (Vec::new(), None);
    };
    if !dirs.is_linked_worktree() && !dirs.has_linked_worktrees() {
        return (Vec::new(), None);
    }
    match list_worktrees(git, location, &dirs) {
        Ok(related) => (related, None),
        Err(message) => {
            tracing::warn!(repo = ?location.path, %message, "couldn't list worktrees");
            let finding = Finding::new(
                FindingKind::Unreadable,
                Level::AtRisk,
                format!(
                    "Couldn't list this repo's linked worktrees, so some may not have been checked: {message}"
                ),
            )
            .evidence("git worktree list --porcelain");
            (Vec::new(), Some(finding))
        }
    }
}

fn list_worktrees(
    git: &Git,
    location: &RepoLocation,
    dirs: &GitDirs,
) -> Result<Vec<RepoLocation>, String> {
    let nul = git.version().worktree_list_nul();
    let args: &[&str] = if nul {
        &["worktree", "list", "--porcelain", "-z"]
    } else {
        // Older Git prints paths unquoted, one field per line, so a path holding a newline
        // breaks the list. Every listed path must then exist, and the count must match.
        &["worktree", "list", "--porcelain"]
    };
    let out = git.run(&location.path, args).map_err(|e| e.git_message())?;
    let terminator = if nul { b'\0' } else { b'\n' };
    let mut entries: Vec<(Vec<u8>, bool, bool)> = Vec::new();
    for field in out.split(|b| *b == terminator) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            entries.push((path.to_vec(), false, false));
        } else if let Some((_, bare, prunable)) = entries.last_mut() {
            *bare |= field == b"bare";
            *prunable |= field.starts_with(b"prunable");
        }
    }
    if !nul {
        let linked = std::fs::read_dir(dirs.common_dir.join("worktrees"))
            .map(|d| d.count())
            .unwrap_or(0);
        if entries.len() != linked + 1 {
            return Err(format!(
                "Git listed {} worktrees but the repo has {}",
                entries.len(),
                linked + 1
            ));
        }
    }
    let mut related = Vec::new();
    for (raw, bare, prunable) in entries {
        let listed = path_from_bytes(&raw);
        let path = match dunce::canonicalize(&listed) {
            Ok(path) => path,
            // Git reports a worktree whose folder was deleted as prunable; nothing is left to lose.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && prunable => continue,
            Err(err) => return Err(format!("{}: {err}", listed.display())),
        };
        let kind = if bare {
            RepoKind::Bare
        } else if path.join(".git").is_dir() {
            RepoKind::WorkTree
        } else {
            RepoKind::GitFile
        };
        if path != location.path {
            related.push(RepoLocation { path, kind });
        }
    }
    Ok(related)
}

type LocalChecks = (Option<String>, Vec<Finding>, Option<RefsToCheck>);

fn run_checks(
    git: &Git,
    location: &RepoLocation,
    options: &CheckOptions,
) -> Result<LocalChecks, GitError> {
    let path = &location.path;
    let mut findings = Vec::new();
    let mut ignored_finding = None;
    let mut branch = None;
    let config = RepoConfig::read(git, path)?;
    // Older Git can't stop a partial clone from fetching objects, and nearly every check reads
    // some, `git status` included. Only the remotes are safe to read.
    if config.is_partial_clone() && !git.version().stops_lazy_fetch() {
        tracing::warn!(repo = ?path, version = %git.version(), "partial clone needs Git 2.45");
        let remotes = config.remotes(git, path)?;
        findings.extend(local_remote::findings(path, &remotes));
        findings.push(
            Finding::new(
                FindingKind::Unreadable,
                Level::NotVerified,
                format!(
                    "Partial clone: checking it needs Git 2.45 or later, so reposafe doesn't \
                     fetch missing objects; this is Git {}",
                    git.version()
                ),
            )
            .evidence("git config extensions.partialClone"),
        );
        return Ok((None, findings, None));
    }
    let no_repo_filters = config.untrusted_filter_overrides();

    let dirs = GitDirs::resolve(location)
        .inspect_err(|err| {
            tracing::warn!(repo = ?path, %err, "couldn't find git folder");
            findings.push(
                Finding::new(
                    FindingKind::Unreadable,
                    Level::AtRisk,
                    format!(
                        "Couldn't find this repo's git folder, so some checks didn't run: {err}"
                    ),
                )
                .evidence("git rev-parse --git-dir"),
            );
        })
        .ok();
    let detached_head;
    if location.kind != RepoKind::Bare {
        let out = git.run(
            path,
            no_repo_filters.iter().map(String::as_str).chain([
                "status",
                "--porcelain=v2",
                "--branch",
                "--show-stash",
                "--untracked-files=all",
                "--ignored=matching",
                "-z",
            ]),
        )?;
        let mut status = Status::parse(&out);
        if !git.version().status_shows_stash() {
            status.stashes = String::from_utf8_lossy(&git.run(path, ["stash", "list"])?)
                .lines()
                .count();
        }
        status
            .untracked
            .retain(|p| !is_nested_repo(path, p, &options.walk));
        // A submodule whose only changes are inside it reports them in its own scan, if any.
        for sub in std::mem::take(&mut status.inside_submodules) {
            if !child_scanned(path, &path.join(&sub), &options.walk) {
                status.unstaged.push(sub);
            }
        }
        branch = status.branch.clone();
        detached_head = status.detached_head();
        findings.extend(status.findings());
        ignored_finding = ignored::finding(path, &status.ignored, &options.ignored_files);
        if let Some(dirs) = &dirs {
            findings.extend(index_findings(git, path, dirs, &config, &no_repo_filters)?);
        }
    } else {
        detached_head = None;
    }

    if let Some(dirs) = &dirs {
        findings.extend(operation_findings(dirs));
        let worktree = (location.kind != RepoKind::Bare).then_some(path.as_path());
        let message = match dirs.uses_lfs(worktree) {
            Ok(true) => {
                "Uses Git LFS; reposafe v1 doesn't check that LFS files were pushed".to_string()
            }
            Ok(false) => String::new(),
            Err(err) => {
                tracing::warn!(repo = ?path, %err, "couldn't read .gitattributes");
                format!("Couldn't read .gitattributes to check for Git LFS: {err}")
            }
        };
        if !message.is_empty() {
            findings.push(
                Finding::new(FindingKind::Lfs, Level::NotVerified, message)
                    .evidence("git lfs status"),
            );
        }
    }

    let remotes = config.remotes(git, path)?;
    findings.extend(local_remote::findings(path, &remotes));
    let is_bare = location.kind == RepoKind::Bare;
    let refs = if is_bare || !remotes.is_empty() {
        Some(Refs::read(git, path)?)
    } else {
        None
    };
    // A working tree's status counts stashes; a bare repo has no status to ask.
    if is_bare && refs.as_ref().is_some_and(|r| r.has_stash) {
        let out = git.run(path, ["log", "-g", "--format=%H", "refs/stash"])?;
        let n = out.split(|b| *b == b'\n').filter(|l| !l.is_empty()).count();
        findings.push(
            Finding::new(FindingKind::Stash, Level::AtRisk, count(n.max(1), "stash"))
                .evidence("git log -g --oneline refs/stash"),
        );
    }
    let mut to_check = None;
    if let Some(refs) = refs.filter(|_| !remotes.is_empty()) {
        let detached_head = match is_bare {
            true => bare_detached_head(git, path)?,
            false => detached_head,
        };
        let shared_refs = !dirs.as_ref().is_some_and(GitDirs::is_linked_worktree);
        let mut orphan_heads = Vec::new();
        if let Some(dirs) = dirs.as_ref().filter(|_| shared_refs) {
            orphan_heads = unlinked_worktrees(git, path, dirs, &mut findings)?;
        }
        let mut after = Vec::new();
        // reposafe reads history without grafts, but the file is local-only state.
        if let Some(dirs) = dirs.as_ref().filter(|_| shared_refs)
            && dirs.common_dir.join("info/grafts").exists()
        {
            after.push(
                Finding::new(
                    FindingKind::UnpushedCommits,
                    Level::AtRisk,
                    "A legacy info/grafts file rewrites history here; git push doesn't send it",
                )
                .details(vec!["info/grafts".to_string()])
                .evidence("git rev-parse --git-path info/grafts"),
            );
        }
        to_check = Some(RefsToCheck {
            refs,
            remotes,
            detached_head,
            shared_refs,
            orphan_heads,
            after,
        });
    } else {
        findings.push(
            Finding::new(
                FindingKind::NoRemote,
                Level::AtRisk,
                "No remote configured, so this disk holds the only copy",
            )
            .evidence("git remote -v"),
        );
    }

    // Ignored files come last, after the remote checks a pending repo still has to run.
    match to_check.as_mut() {
        Some(to_check) => to_check.after.extend(ignored_finding),
        None => findings.extend(ignored_finding),
    }
    Ok((branch, findings, to_check))
}

/// Work `git status` doesn't show, found from the index: files marked skip-worktree or
/// assume-unchanged whose content differs from the index, and files inside submodule folders
/// that hold no repo.
///
/// Staged differences from HEAD still show in status, so comparing with the index is enough.
/// Costs no git call unless the index has such marks or a submodule.
fn index_findings(
    git: &Git,
    path: &Path,
    dirs: &GitDirs,
    config: &RepoConfig,
    no_repo_filters: &[String],
) -> Result<Vec<Finding>, GitError> {
    let mut findings = Vec::new();
    if !index::needs_listing(&dirs.git_dir.join("index"), config.hash_len()) {
        return Ok(findings);
    }
    let out = git.run(path, ["ls-files", "-v", "-s", "-z"])?;
    let symlinks = config.get_bool("core.symlinks", true);
    let filemode = config.get_bool("core.filemode", true);
    let sparse = config.get_bool("core.sparsecheckout", false);
    let mut changed: Vec<String> = Vec::new();
    // Submodule folders holding files but no repo, which neither status nor a scan sees.
    let mut gitlink_work: Vec<String> = Vec::new();
    // Regular files whose content is compared by hashing them, and symlinks by their target.
    let mut to_hash: Vec<(&[u8], &[u8])> = Vec::new();
    let mut links: Vec<(&[u8], &[u8], Vec<u8>)> = Vec::new();
    // `<tag> <mode> <object> <stage>\t<path>`, where `S` or a lowercase tag marks a hidden file.
    // Paths stay raw bytes: they may hold newlines or bytes that aren't UTF-8.
    for record in out.split(|b| *b == 0) {
        let Some(tab) = record.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let (meta, file) = (&record[..tab], &record[tab + 1..]);
        let mut fields = meta.split(|b| *b == b' ');
        let (Some(tag), Some(mode), Some(oid), Some(stage)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let skip_worktree = tag == b"S";
        let hidden = skip_worktree || tag.iter().all(u8::is_ascii_lowercase);
        if mode == b"160000"
            && stage == b"0"
            && let Some(entry) = files_outside_any_repo(&path.join(path_from_bytes(file)), file)
        {
            gitlink_work.push(entry);
        }
        if !hidden || stage != b"0" {
            continue;
        }
        let name = || String::from_utf8_lossy(file).into_owned();
        let full = path.join(path_from_bytes(file));
        let meta = match full.symlink_metadata() {
            Ok(meta) => meta,
            // A sparse checkout leaves skip-worktree files off the disk; nothing was edited.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !(skip_worktree && sparse) {
                    changed.push(name());
                }
                continue;
            }
            Err(err) => {
                tracing::warn!(file = %name(), %err, "couldn't read hidden file");
                changed.push(format!("{} (couldn't read: {err})", name()));
                continue;
            }
        };
        // A submodule folder reports its own changes; anything else where a gitlink is recorded
        // replaced it.
        if mode == b"160000" {
            if !meta.is_dir() {
                changed.push(name());
            }
            continue;
        }
        if mode == b"120000" {
            // An actual symlink is compared by its target. With core.symlinks off, Git keeps a
            // symlink as a plain file holding the target, which hashing compares.
            if meta.file_type().is_symlink() {
                match link_target(&full) {
                    Ok(target) => links.push((file, oid, target)),
                    Err(err) => changed.push(format!("{} (couldn't read: {err})", name())),
                }
            } else if meta.is_file() && !symlinks {
                to_hash.push((file, oid));
            } else {
                changed.push(name());
            }
            continue;
        }
        if !meta.is_file() || exec_bit_differs(&meta, mode, filemode) {
            changed.push(name());
        } else {
            to_hash.push((file, oid));
        }
    }

    // Paths go on the command line after `--`, in batches that fit Windows' 32 KB limit.
    let mut hashes = Vec::new();
    let mut batch: Vec<std::ffi::OsString> = Vec::new();
    let mut batch_len = 0;
    for (i, (file, _)) in to_hash.iter().enumerate() {
        batch.push(path_from_bytes(file).into_os_string());
        batch_len += file.len() + 3;
        if batch_len > 24_000 || i + 1 == to_hash.len() {
            let args = no_repo_filters
                .iter()
                .map(std::ffi::OsString::from)
                .chain(["hash-object".into(), "--".into()])
                .chain(batch.drain(..));
            hashes.extend(
                git.run(path, args)?
                    .split(|b| *b == b'\n')
                    .filter(|line| !line.is_empty())
                    .map(<[u8]>::to_vec),
            );
            batch_len = 0;
        }
    }
    for (hash, (file, oid)) in hashes.iter().zip(&to_hash) {
        if hash.as_slice() != *oid {
            changed.push(String::from_utf8_lossy(file).into_owned());
        }
    }
    if !links.is_empty() {
        let oids: Vec<&[u8]> = links.iter().map(|(_, oid, _)| *oid).collect();
        let targets = blob_contents(git, path, &oids)?;
        for ((file, _, on_disk), in_index) in links.iter().zip(&targets) {
            if on_disk != in_index {
                changed.push(String::from_utf8_lossy(file).into_owned());
            }
        }
    }
    if !gitlink_work.is_empty() {
        let message = match gitlink_work.len() {
            1 => "1 submodule folder holds files outside any repo".to_string(),
            n => format!("{n} submodule folders hold files outside any repo"),
        };
        findings.push(
            Finding::new(FindingKind::Untracked, Level::AtRisk, message)
                .details(gitlink_work)
                .evidence("git submodule status"),
        );
    }
    if !changed.is_empty() {
        changed.sort();
        let message = format!(
            "{} with changes Git is told to ignore (skip-worktree or assume-unchanged)",
            match changed.len() {
                1 => "1 file".to_string(),
                n => format!("{n} files"),
            }
        );
        findings.push(
            Finding::new(FindingKind::HiddenChanges, Level::AtRisk, message)
                .details(changed)
                .evidence("git ls-files -v"),
        );
    }
    Ok(findings)
}

/// A submodule folder with files in it but no repo: Git shows nothing there, and the scan finds
/// no repo to check, so the files are reported. A folder that can't be read counts as holding
/// files.
fn files_outside_any_repo(folder: &Path, file: &[u8]) -> Option<String> {
    let name = String::from_utf8_lossy(file).into_owned();
    if !folder.symlink_metadata().is_ok_and(|m| m.is_dir()) || folder.join(".git").exists() {
        return None;
    }
    match std::fs::read_dir(folder) {
        Ok(mut entries) => entries.next().is_some().then_some(name),
        Err(err) => Some(format!("{name} (couldn't read: {err})")),
    }
}

/// Linked worktree entries in this repo that no working tree uses any more, such as one whose
/// folder was deleted, or replaced by something else, outside Git. Their HEAD and index stay in
/// this repo, and no other scan checks them. Returns their HEAD commits by name, and adds a
/// finding for each whose index holds staged changes or that can't be read. Costs nothing
/// without such entries, otherwise one `cat-file` call plus one `diff-index` call each.
fn unlinked_worktrees(
    git: &Git,
    path: &Path,
    dirs: &GitDirs,
    findings: &mut Vec<Finding>,
) -> Result<Vec<(String, String)>, GitError> {
    let entries = match std::fs::read_dir(dirs.common_dir.join("worktrees")) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            findings.push(unreadable_worktree("worktrees", &err.to_string()));
            return Ok(Vec::new());
        }
    };
    let mut deleted = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                findings.push(unreadable_worktree("?", &err.to_string()));
                continue;
            }
        };
        let admin = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !admin.is_dir() || is_linked_back(&admin) {
            continue;
        }
        if !admin.join("HEAD").is_file() {
            findings.push(unreadable_worktree(&name, "it has no HEAD file"));
            continue;
        }
        deleted.push((name, admin));
    }
    if deleted.is_empty() {
        return Ok(Vec::new());
    }
    deleted.sort();

    let input: String = deleted
        .iter()
        .map(|(name, _)| format!("worktrees/{name}/HEAD\n"))
        .collect();
    let out = git.run_with_input(path, ["cat-file", "--batch-check"], input.as_bytes())?;
    let mut heads = Vec::new();
    for ((name, admin), line) in deleted.iter().zip(String::from_utf8_lossy(&out).lines()) {
        let mut fields = line.split(' ');
        let head = match (fields.next(), fields.next()) {
            (Some(oid), Some("commit")) => Some(oid.to_string()),
            _ => None,
        };
        let staged = match &head {
            Some(oid) => {
                let git_dir = std::ffi::OsString::from(format!("--git-dir={}", admin.display()));
                let args = [
                    git_dir,
                    "diff-index".into(),
                    "--cached".into(),
                    "--name-only".into(),
                    oid.into(),
                ];
                !git.run(path, args)?.is_empty()
            }
            // An unborn HEAD leaves only the index to go by.
            None => admin.join("index").exists(),
        };
        if staged {
            findings.push(
                Finding::new(
                    FindingKind::Staged,
                    Level::AtRisk,
                    format!("Unlinked worktree {name} has staged changes in its index"),
                )
                .details(vec![name.clone()])
                .evidence(format!(
                    "git --git-dir=\"$(git rev-parse --git-common-dir)/worktrees/{name}\" diff --cached --stat"
                )),
            );
        }
        if let Some(oid) = head {
            heads.push((name.clone(), oid));
        }
    }
    Ok(heads)
}

/// A worktree entry is in use only when its `gitdir` file names a `.git` file that points back to
/// the same entry. Anything else, including an entry reposafe can't read, isn't trusted.
fn is_linked_back(admin: &Path) -> bool {
    let target = |file: &Path, base: &Path| -> Option<std::path::PathBuf> {
        let text = std::fs::read(file).ok()?;
        let end = text
            .iter()
            .rposition(|b| !matches!(b, b'\n' | b'\r'))
            .map_or(0, |i| i + 1);
        let line = &text[..end];
        let target = crate::gitdir::gitfile_target(line).unwrap_or(line);
        Some(base.join(path_from_bytes(target)))
    };
    let Some(gitfile) = target(&admin.join("gitdir"), admin) else {
        return false;
    };
    if !gitfile.is_file() {
        return false;
    }
    let Some(back) = gitfile.parent().and_then(|w| target(&gitfile, w)) else {
        return false;
    };
    match (dunce::canonicalize(back), dunce::canonicalize(admin)) {
        (Ok(back), Ok(admin)) => back == admin,
        _ => false,
    }
}

fn unreadable_worktree(name: &str, why: &str) -> Finding {
    Finding::new(
        FindingKind::Unreadable,
        Level::AtRisk,
        format!("Couldn't read linked worktree entry {name}: {why}"),
    )
    .details(vec![name.to_string()])
    .evidence("git worktree list --porcelain")
}

/// Whether the executable bit on disk differs from the index, where Git tracks it.
fn exec_bit_differs(meta: &std::fs::Metadata, mode: &[u8], filemode: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Git looks only at the owner's execute bit.
        let on_disk = meta.permissions().mode() & 0o100 != 0;
        filemode && meta.is_file() && on_disk != (mode == b"100755")
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, mode, filemode);
        false
    }
}

/// A symlink's target as Git stores it: raw bytes, with `/` separators.
fn link_target(link: &Path) -> std::io::Result<Vec<u8>> {
    let target = std::fs::read_link(link)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(target.as_os_str().as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        Ok(target.to_string_lossy().replace('\\', "/").into_bytes())
    }
}

/// The contents of `oids`, read with one `git cat-file --batch` call.
fn blob_contents(git: &Git, path: &Path, oids: &[&[u8]]) -> Result<Vec<Vec<u8>>, GitError> {
    let mut input = Vec::new();
    for oid in oids {
        input.extend_from_slice(oid);
        input.push(b'\n');
    }
    let out = git.run_with_input(path, ["cat-file", "--batch"], &input)?;
    let mut rest = out.as_slice();
    let mut contents = Vec::new();
    // Each object is `<oid> <type> <size>\n<content>\n`.
    while let Some(eol) = rest.iter().position(|b| *b == b'\n') {
        let header = String::from_utf8_lossy(&rest[..eol]);
        if header.ends_with(" missing") {
            contents.push(Vec::new());
            rest = &rest[eol + 1..];
            continue;
        }
        let size: usize = header
            .rsplit(' ')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        let start = eol + 1;
        let end = (start + size).min(rest.len());
        contents.push(rest[start..end].to_vec());
        rest = rest.get(end + 1..).unwrap_or_default();
    }
    Ok(contents)
}

fn operation_findings(dirs: &GitDirs) -> Option<Finding> {
    let operations = dirs.operations_in_progress();
    let message = match operations.as_slice() {
        [] => return None,
        [one] => format!("{one} in progress"),
        many => format!("{} in progress", many.join(" and ")),
    };
    Some(
        Finding::new(FindingKind::OperationInProgress, Level::AtRisk, message)
            .details(operations.iter().map(|o| o.to_lowercase()).collect())
            .evidence("git status"),
    )
}

/// The commit a bare repo's HEAD points at when detached. Asks Git, since with the reftable
/// backend the `HEAD` file is only a placeholder. An unborn branch has no commit.
fn bare_detached_head(git: &Git, path: &Path) -> Result<Option<String>, GitError> {
    let name = match git.run(
        path,
        [
            "rev-parse",
            "--symbolic-full-name",
            "--verify",
            "-q",
            "HEAD",
        ],
    ) {
        Ok(name) => name,
        Err(GitError::Failed { stderr, .. }) if stderr.is_empty() => return Ok(None),
        Err(err) => return Err(err),
    };
    if name.trim_ascii() != b"HEAD" {
        return Ok(None);
    }
    let oid = git.run(path, ["rev-parse", "--verify", "HEAD"])?;
    Ok(Some(String::from_utf8_lossy(&oid).trim().to_string()))
}

fn unreadable(err: &GitError) -> Finding {
    Finding::new(
        FindingKind::Unreadable,
        Level::AtRisk,
        format!("Git can't read this repository:\n{}", err.git_message()),
    )
    .evidence("git status")
}

/// With `--untracked-files=all`, Git lists a nested repo as its folder with a trailing slash.
/// The walk reports that repo on its own, so it isn't untracked work of this one, unless the
/// walk wouldn't reach it, such as through another filesystem. That costs a few stats per
/// nested repo.
fn is_nested_repo(repo: &Path, untracked: &str, walk: &WalkOptions) -> bool {
    untracked
        .strip_suffix('/')
        .is_some_and(|dir| child_scanned(repo, &repo.join(dir), walk))
}

/// Whether the scan checks the repo at `dir` on its own: the walk must reach it, and find a real
/// `.git` file or folder there, since it doesn't follow a symlinked one.
fn child_scanned(repo: &Path, dir: &Path, walk: &WalkOptions) -> bool {
    dir.join(".git")
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir() || m.is_file())
        && walk_reaches(&[repo.to_path_buf()], walk, dir)
}

#[derive(Debug, Default)]
struct Status {
    branch: Option<String>,
    /// The commit HEAD points at, or `None` before the first commit.
    head: Option<String>,
    staged: Vec<String>,
    unstaged: Vec<String>,
    conflicted: Vec<String>,
    untracked: Vec<String>,
    /// Submodules whose only changes are inside their own checkout.
    inside_submodules: Vec<String>,
    /// Ignored files, with ignored folders collapsed to one path with a trailing slash.
    ignored: Vec<String>,
    stashes: usize,
}

impl Status {
    /// Parses `git status --porcelain=v2 --branch --show-stash --ignored=matching -z`.
    fn parse(out: &[u8]) -> Self {
        let mut status = Status::default();
        let mut records = out
            .split(|b| *b == 0)
            .filter(|r| !r.is_empty())
            .map(String::from_utf8_lossy);
        while let Some(record) = records.next() {
            let (tag, rest) = record.split_once(' ').unwrap_or((&record, ""));
            match tag {
                "#" => {
                    if let Some(oid) = rest.strip_prefix("branch.oid ") {
                        status.head = (oid != "(initial)").then(|| oid.to_string());
                    } else if let Some(head) = rest.strip_prefix("branch.head ") {
                        status.branch = (head != "(detached)").then(|| head.to_string());
                    } else if let Some(n) = rest.strip_prefix("stash ") {
                        status.stashes = n.trim().parse().unwrap_or(0);
                    }
                }
                "1" | "2" => {
                    // XY sub mH mI mW hH hI [score] path
                    let fields = if tag == "1" { 8 } else { 9 };
                    let parts: Vec<&str> = rest.splitn(fields, ' ').collect();
                    let (Some(xy), Some(sub), Some(path)) =
                        (parts.first(), parts.get(1), parts.get(fields - 1))
                    else {
                        continue;
                    };
                    let xy = xy.as_bytes();
                    if xy[0] != b'.' {
                        status.staged.push(path.to_string());
                    }
                    let changes_only_inside_submodule =
                        sub.starts_with('S') && sub.as_bytes().get(1) == Some(&b'.');
                    if xy.get(1).is_some_and(|y| *y != b'.') {
                        if changes_only_inside_submodule {
                            status.inside_submodules.push(path.to_string());
                        } else {
                            status.unstaged.push(path.to_string());
                        }
                    }
                    if tag == "2" {
                        records.next(); // the original path of a rename or copy
                    }
                }
                "u" => {
                    if let Some(path) = rest.splitn(10, ' ').nth(9) {
                        status.conflicted.push(path.to_string());
                    }
                }
                "?" => status.untracked.push(rest.to_string()),
                "!" => status.ignored.push(rest.to_string()),
                _ => {}
            }
        }
        status
    }

    fn detached_head(&self) -> Option<String> {
        self.branch.is_none().then(|| self.head.clone()).flatten()
    }

    fn findings(&self) -> Vec<Finding> {
        let mut findings = Vec::new();
        let mut add = |kind, paths: &[String], what: &str, evidence: &str| {
            if !paths.is_empty() {
                findings.push(
                    Finding::new(kind, Level::AtRisk, count(paths.len(), what))
                        .details(paths.to_vec())
                        .evidence(evidence),
                );
            }
        };
        add(
            FindingKind::Staged,
            &self.staged,
            "staged change",
            "git diff --cached --stat",
        );
        add(
            FindingKind::Unstaged,
            &self.unstaged,
            "file with unstaged changes",
            "git diff --stat",
        );
        add(
            FindingKind::Conflicted,
            &self.conflicted,
            "conflicted file",
            "git diff --name-only --diff-filter=U",
        );
        add(
            FindingKind::Untracked,
            &self.untracked,
            "untracked file",
            "git status --untracked-files=all",
        );
        if self.stashes > 0 {
            findings.push(
                Finding::new(
                    FindingKind::Stash,
                    Level::AtRisk,
                    count(self.stashes, "stash"),
                )
                .evidence("git stash list"),
            );
        }
        findings
    }
}

fn count(n: usize, what: &str) -> String {
    match (n, what) {
        (1, _) => format!("1 {what}"),
        (_, "stash") => format!("{n} stashes"),
        (_, "file with unstaged changes") => format!("{n} files with unstaged changes"),
        _ => format!("{n} {what}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paths_with_spaces_and_renames() {
        let out = b"# branch.oid abc\0# branch.head feature/x\0# stash 3\0\
1 M. N... 100644 100644 100644 a b my file.txt\0\
2 R. N... 100644 100644 100644 a b R100 new name.txt\0old name.txt\0\
u UU N... 100644 100644 100644 100644 a b c both.txt\0\
? some dir/untracked.txt\0";
        let status = Status::parse(out);
        assert_eq!(status.branch.as_deref(), Some("feature/x"));
        assert_eq!(status.stashes, 3);
        assert_eq!(status.staged, vec!["my file.txt", "new name.txt"]);
        assert!(status.unstaged.is_empty());
        assert_eq!(status.conflicted, vec!["both.txt"]);
        assert_eq!(status.untracked, vec!["some dir/untracked.txt"]);
    }

    #[test]
    fn detached_head_has_no_branch() {
        let status = Status::parse(b"# branch.oid abc\0# branch.head (detached)\0");
        assert_eq!(status.branch, None);
    }

    #[test]
    fn changes_inside_a_submodule_belong_to_the_submodule() {
        let status = Status::parse(
            b"1 .M S.M. 160000 160000 160000 a a sub\0\
1 .M SC.. 160000 160000 160000 a b moved\0",
        );
        assert_eq!(status.unstaged, vec!["moved"]);
        assert_eq!(status.inside_submodules, vec!["sub"]);
    }
}
