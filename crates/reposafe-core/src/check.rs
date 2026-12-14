use std::path::Path;

use crate::config::RepoConfig;
use crate::git::{Git, GitError};
use crate::gitdir::GitDirs;
use crate::model::{Finding, FindingKind, Level, RepoKind, RepoLocation, RepoReport};
use crate::refs::{RefCheck, Refs, unpushed_findings};

/// Runs every check on one repo. Never fails: problems become findings.
pub fn check_repo(git: &Git, location: RepoLocation) -> RepoReport {
    match run_checks(git, &location) {
        Ok((branch, findings)) => RepoReport::new(location, branch, findings),
        Err(err) => RepoReport::new(location, None, vec![unreadable(&err)]),
    }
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
    } else {
        detached_head = bare_detached_head(path);
    }

    let dirs = GitDirs::resolve(location).ok();
    if let Some(dirs) = &dirs {
        findings.extend(operation_findings(dirs));
    }

    if !config.remotes().is_empty() {
        let refs = Refs::read(git, path)?;
        let check = RefCheck {
            detached_head: detached_head.as_deref(),
            shared_refs: true,
        };
        findings.extend(unpushed_findings(git, path, &refs, check)?);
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

/// A bare repo's HEAD names a branch, unless it was detached on purpose.
fn bare_detached_head(path: &Path) -> Option<String> {
    let head = std::fs::read_to_string(path.join("HEAD")).ok()?;
    let head = head.trim();
    (!head.starts_with("ref:") && !head.is_empty()).then(|| head.to_string())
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
