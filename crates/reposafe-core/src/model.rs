use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// How bad a finding is. Declared from least to most severe, so `max` gives the worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Level {
    Safe,
    Acknowledged,
    Review,
    NotVerified,
    AtRisk,
}

impl Level {
    pub const ALL_WORST_FIRST: [Level; 5] = [
        Level::AtRisk,
        Level::NotVerified,
        Level::Review,
        Level::Acknowledged,
        Level::Safe,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Level::Safe => "safe",
            Level::Acknowledged => "acknowledged",
            Level::Review => "review",
            Level::NotVerified => "not verified",
            Level::AtRisk => "at risk",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// What a finding is about. Config files and the JSON report use the camelCase names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum FindingKind {
    Staged,
    Unstaged,
    Conflicted,
    Untracked,
    Stash,
    NoRemote,
    Unreadable,
    UnpushedCommits,
    UnpushedTags,
    DetachedHead,
    OperationInProgress,
    HiddenChanges,
    LocalRemote,
    RemoteUnreachable,
    ServerCommitsMissing,
    Offline,
    Lfs,
    IgnoredFiles,
}

impl FindingKind {
    pub const ALL: [FindingKind; 18] = [
        FindingKind::Staged,
        FindingKind::Unstaged,
        FindingKind::Conflicted,
        FindingKind::Untracked,
        FindingKind::Stash,
        FindingKind::NoRemote,
        FindingKind::Unreadable,
        FindingKind::UnpushedCommits,
        FindingKind::UnpushedTags,
        FindingKind::DetachedHead,
        FindingKind::OperationInProgress,
        FindingKind::HiddenChanges,
        FindingKind::LocalRemote,
        FindingKind::RemoteUnreachable,
        FindingKind::ServerCommitsMissing,
        FindingKind::Offline,
        FindingKind::Lfs,
        FindingKind::IgnoredFiles,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FindingKind::Staged => "staged",
            FindingKind::Unstaged => "unstaged",
            FindingKind::Conflicted => "conflicted",
            FindingKind::Untracked => "untracked",
            FindingKind::Stash => "stash",
            FindingKind::NoRemote => "noRemote",
            FindingKind::Unreadable => "unreadable",
            FindingKind::UnpushedCommits => "unpushedCommits",
            FindingKind::UnpushedTags => "unpushedTags",
            FindingKind::DetachedHead => "detachedHead",
            FindingKind::OperationInProgress => "operationInProgress",
            FindingKind::HiddenChanges => "hiddenChanges",
            FindingKind::LocalRemote => "localRemote",
            FindingKind::RemoteUnreachable => "remoteUnreachable",
            FindingKind::ServerCommitsMissing => "serverCommitsMissing",
            FindingKind::Offline => "offline",
            FindingKind::Lfs => "lfs",
            FindingKind::IgnoredFiles => "ignoredFiles",
        }
    }
}

impl fmt::Display for FindingKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FindingKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| format!("unknown finding kind `{s}`"))
    }
}

/// One reason a repo isn't safe to lose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub kind: FindingKind,
    pub level: Level,
    /// One line for people, or several when quoting Git in full.
    pub message: String,
    /// The affected paths, refs or commits.
    #[serde(default)]
    pub details: Vec<String>,
    /// A command to run inside the repo that shows the evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// The config reason that covers this finding, if any. It then counts as Acknowledged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged: Option<String>,
}

impl Finding {
    pub fn new(kind: FindingKind, level: Level, message: impl Into<String>) -> Self {
        Self {
            kind,
            level,
            message: message.into(),
            details: Vec::new(),
            evidence: None,
            acknowledged: None,
        }
    }

    pub fn details(mut self, details: Vec<String>) -> Self {
        self.details = details;
        self
    }

    pub fn evidence(mut self, command: impl Into<String>) -> Self {
        self.evidence = Some(command.into());
        self
    }

    /// The level this finding contributes to the repo's verdict.
    pub fn effective_level(&self) -> Level {
        if self.acknowledged.is_some() {
            Level::Acknowledged
        } else {
            self.level
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RepoKind {
    /// A working tree with a `.git` directory.
    WorkTree,
    /// A working tree whose `.git` is a file: a linked worktree or a submodule.
    GitFile,
    Bare,
}

/// A repository found by the walk.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoLocation {
    /// The working tree, or the repository folder for a bare repo.
    #[serde(serialize_with = "lossy_path")]
    pub path: PathBuf,
    pub kind: RepoKind,
}

/// Everything reposafe found about one repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoReport {
    #[serde(serialize_with = "lossy_path")]
    pub path: PathBuf,
    pub kind: RepoKind,
    /// The checked-out branch, or `None` when HEAD is detached, unborn without a name, or unknown.
    pub branch: Option<String>,
    pub verdict: Level,
    pub findings: Vec<Finding>,
    /// The repo's other working trees when it was checked: its linked worktrees, or its main
    /// working tree for a linked one. Empty for a repo without linked worktrees.
    #[serde(skip)]
    pub worktrees: Vec<PathBuf>,
}

impl RepoReport {
    pub fn new(location: RepoLocation, branch: Option<String>, findings: Vec<Finding>) -> Self {
        let mut report = Self {
            path: location.path,
            kind: location.kind,
            branch,
            verdict: Level::Safe,
            findings,
            worktrees: Vec::new(),
        };
        report.update_verdict();
        report
    }

    /// Recomputes the verdict after findings change, such as when acknowledgements apply.
    pub fn update_verdict(&mut self) {
        self.verdict = self
            .findings
            .iter()
            .map(Finding::effective_level)
            .max()
            .unwrap_or(Level::Safe);
    }
}

/// A folder the walk couldn't read. Repos inside it weren't checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkError {
    #[serde(serialize_with = "lossy_optional_path")]
    pub path: Option<PathBuf>,
    pub message: String,
}

/// Paths that aren't valid UTF-8 still serialize, with replacement characters.
fn lossy_path<S: serde::Serializer>(path: &Path, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&path.to_string_lossy())
}

fn lossy_optional_path<S: serde::Serializer>(
    path: &Option<PathBuf>,
    s: S,
) -> Result<S::Ok, S::Error> {
    match path {
        Some(path) => lossy_path(path, s),
        None => s.serialize_none(),
    }
}

/// What a running scan reports, in the order it happens.
#[derive(Debug, Clone)]
pub enum ScanEvent {
    Found(RepoLocation),
    Checked(RepoReport),
    WalkError(WalkError),
    /// A folder the walk didn't enter because `[walk] skip` names it. Repos inside weren't checked.
    Skipped(PathBuf),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc() -> RepoLocation {
        RepoLocation {
            path: PathBuf::from("r"),
            kind: RepoKind::WorkTree,
        }
    }

    #[test]
    fn verdict_is_worst_finding() {
        let report = RepoReport::new(
            loc(),
            None,
            vec![
                Finding::new(FindingKind::IgnoredFiles, Level::Review, "x"),
                Finding::new(FindingKind::Lfs, Level::NotVerified, "y"),
            ],
        );
        assert_eq!(report.verdict, Level::NotVerified);
        assert_eq!(RepoReport::new(loc(), None, vec![]).verdict, Level::Safe);
    }

    #[test]
    fn acknowledged_finding_counts_as_acknowledged_only() {
        let mut at_risk = Finding::new(FindingKind::Stash, Level::AtRisk, "x");
        at_risk.acknowledged = Some("old experiments".into());
        let review = Finding::new(FindingKind::IgnoredFiles, Level::Review, "y");
        let report = RepoReport::new(loc(), None, vec![at_risk.clone()]);
        assert_eq!(report.verdict, Level::Acknowledged);
        let report = RepoReport::new(loc(), None, vec![at_risk, review]);
        assert_eq!(report.verdict, Level::Review);
    }

    #[test]
    fn kind_names_round_trip() {
        for kind in FindingKind::ALL {
            assert_eq!(kind.as_str().parse::<FindingKind>(), Ok(kind));
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{kind}\""));
        }
    }
}
