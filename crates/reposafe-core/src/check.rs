use std::path::Path;

use crate::config::RepoConfig;
use crate::git::{Git, GitError, path_from_bytes};
use crate::gitdir::GitDirs;
use crate::index;
use crate::local_remote;
use crate::model::{Finding, FindingKind, Level, RepoKind, RepoLocation, RepoReport};
use crate::refs::{Pushed, RefCheck, Refs, unpushed_findings};

/// Runs every check on one repo. Never fails: problems become findings.
pub fn check_repo(git: &Git, location: RepoLocation) -> RepoReport {
    match run_checks(git, &location) {
        Ok((branch, findings)) => RepoReport::new(location, branch, findings),
        Err(err) => RepoReport::new(location, None, vec![unreadable(&err)]),
    }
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

fn run_checks(
    git: &Git,
    location: &RepoLocation,
) -> Result<(Option<String>, Vec<Finding>), GitError> {
    let path = &location.path;
    let mut findings = Vec::new();
    let mut branch = None;
    let config = RepoConfig::read(git, path)?;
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
                "-z",
            ]),
        )?;
        let mut status = Status::parse(&out);
        if !git.version().status_shows_stash() {
            status.stashes = String::from_utf8_lossy(&git.run(path, ["stash", "list"])?)
                .lines()
                .count();
        }
        status.untracked.retain(|p| !is_nested_repo(path, p));
        branch = status.branch.clone();
        detached_head = status.detached_head();
        findings.extend(status.findings());
        if let Some(dirs) = &dirs {
            findings.extend(hidden_changes(git, path, dirs, &config, &no_repo_filters)?);
        }
    } else {
        detached_head = None;
    }

    if let Some(dirs) = &dirs {
        findings.extend(operation_findings(dirs));
        let worktree = (location.kind != RepoKind::Bare).then_some(path.as_path());
        if dirs.uses_lfs(worktree) {
            findings.push(
                Finding::new(
                    FindingKind::Lfs,
                    Level::NotVerified,
                    "Uses Git LFS; reposafe v1 doesn't check that LFS files were pushed",
                )
                .evidence("git lfs status"),
            );
        }
    }

    let remotes = config.remotes();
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
    if let Some(refs) = refs.filter(|_| !remotes.is_empty()) {
        let detached_head = match is_bare {
            true => bare_detached_head(git, path)?,
            false => detached_head,
        };
        let check = RefCheck {
            detached_head: detached_head.as_deref(),
            shared_refs: !dirs.as_ref().is_some_and(GitDirs::is_linked_worktree),
        };
        let pushed = Pushed::offline(&refs);
        findings.extend(unpushed_findings(git, path, &refs, &pushed, check)?);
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

    Ok((branch, findings))
}

/// Files marked skip-worktree or assume-unchanged whose content differs from the index.
///
/// Git hides these edits from `status`. Staged differences from HEAD still show there, so
/// comparing with the index is enough. Costs no git call unless the index has such marks.
fn hidden_changes(
    git: &Git,
    path: &Path,
    dirs: &GitDirs,
    config: &RepoConfig,
    no_repo_filters: &[String],
) -> Result<Option<Finding>, GitError> {
    if !index::may_hide_changes(&dirs.git_dir.join("index"), config.hash_len()) {
        return Ok(None);
    }
    let out = git.run(path, ["ls-files", "-v", "-s", "-z"])?;
    // `<tag> <mode> <object> <stage>\t<path>`, where `S` or a lowercase tag marks a hidden file.
    // Paths stay raw bytes: they may hold newlines or bytes that aren't UTF-8.
    let flagged: Vec<(&[u8], &[u8])> = out
        .split(|b| *b == 0)
        .filter_map(|record| {
            let tab = record.iter().position(|b| *b == b'\t')?;
            let (meta, file) = (&record[..tab], &record[tab + 1..]);
            let mut fields = meta.split(|b| *b == b' ');
            let tag = fields.next()?;
            let (_, oid, stage) = (fields.next()?, fields.next()?, fields.next()?);
            let hidden = tag == b"S" || tag.iter().all(u8::is_ascii_lowercase);
            // Sparse checkouts leave skip-worktree files off the disk; nothing was edited.
            let on_disk = path
                .join(path_from_bytes(file))
                .symlink_metadata()
                .is_ok_and(|m| !m.is_dir());
            (hidden && stage == b"0" && on_disk).then_some((file, oid))
        })
        .collect();
    if flagged.is_empty() {
        return Ok(None);
    }
    // Paths go on the command line after `--`, in batches that fit Windows' 32 KB limit.
    let mut hashes = Vec::new();
    let mut batch: Vec<std::ffi::OsString> = Vec::new();
    let mut batch_len = 0;
    for (i, (file, _)) in flagged.iter().enumerate() {
        batch.push(path_from_bytes(file).into_os_string());
        batch_len += file.len() + 3;
        if batch_len > 24_000 || i + 1 == flagged.len() {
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
    let mut changed: Vec<String> = hashes
        .iter()
        .zip(&flagged)
        .filter(|(hash, (_, oid))| hash.as_slice() != *oid)
        .map(|(_, (file, _))| String::from_utf8_lossy(file).into_owned())
        .collect();
    if changed.is_empty() {
        return Ok(None);
    }
    changed.sort();
    let message = format!(
        "{} with changes Git is told to ignore (skip-worktree or assume-unchanged)",
        match changed.len() {
            1 => "1 file".to_string(),
            n => format!("{n} files"),
        }
    );
    Ok(Some(
        Finding::new(FindingKind::HiddenChanges, Level::AtRisk, message)
            .details(changed)
            .evidence("git ls-files -v"),
    ))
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
/// The walk reports that repo on its own, so it isn't untracked work of this one.
fn is_nested_repo(repo: &Path, untracked: &str) -> bool {
    untracked
        .strip_suffix('/')
        .is_some_and(|dir| repo.join(dir).join(".git").exists())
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
    stashes: usize,
}

impl Status {
    /// Parses `git status --porcelain=v2 --branch --show-stash -z`.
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
                    // A submodule whose only changes are inside it reports them in its own scan.
                    let changes_only_inside_submodule =
                        sub.starts_with('S') && sub.as_bytes().get(1) == Some(&b'.');
                    if xy.get(1).is_some_and(|y| *y != b'.') && !changes_only_inside_submodule {
                        status.unstaged.push(path.to_string());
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
    }
}
