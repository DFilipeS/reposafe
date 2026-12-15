//! The scan results behind the window, kept apart from rendering so they can be tested alone.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use reposafe_core::{
    Acknowledgement, Finding, FindingKind, Level, RepoReport, ScanEvent, ScanTally, WalkError,
    append_acknowledgement, apply_acknowledgements,
};

/// What the table sorts by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Verdict,
    Path,
    Branch,
    Findings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sort {
    pub key: SortKey,
    pub descending: bool,
}

impl Default for Sort {
    /// At risk first.
    fn default() -> Self {
        Self {
            key: SortKey::Verdict,
            descending: true,
        }
    }
}

/// Where the current scan is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanState {
    Idle,
    Running,
    Finished,
    Cancelled,
}

/// The one-line answer the summary bar gives, worst first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overall {
    /// No scan has run.
    Idle,
    Scanning,
    /// The user stopped the scan, so repos may be missing.
    Cancelled,
    /// The scan ended without checking these repos it found.
    Incomplete(Vec<PathBuf>),
    /// Repos are being checked again, so the answer may still change.
    Rescanning(usize),
    AtRisk,
    /// Something couldn't be checked: a repo is not verified or a folder couldn't be read.
    NotVerified,
    /// Nothing is at risk or unverified, but some repos need a look or hold accepted findings.
    NeedsReview {
        review: usize,
        acknowledged: usize,
    },
    /// Every repo found was checked and each one is safe.
    Safe,
}

/// The repos of one scan, plus the filter and sort the table shows them with.
#[derive(Debug)]
pub struct RepoList {
    reports: Vec<RepoReport>,
    by_path: HashMap<PathBuf, usize>,
    walk_errors: Vec<WalkError>,
    /// Folders `[walk] skip` kept the scan out of.
    skipped: Vec<PathBuf>,
    tally: ScanTally,
    found: usize,
    state: ScanState,
    acknowledgements: Vec<Acknowledgement>,
    text: String,
    verdicts: BTreeSet<Level>,
    sort: Sort,
    rows: Vec<usize>,
    generation: u64,
    rescanning: BTreeSet<PathBuf>,
    /// Each repo's linked worktrees as the last full scan saw them.
    scanned_worktrees: HashMap<PathBuf, Vec<PathBuf>>,
}

impl RepoList {
    /// An empty list that marks findings covered by `acknowledgements` as each repo arrives.
    pub fn new(acknowledgements: Vec<Acknowledgement>) -> Self {
        Self {
            reports: Vec::new(),
            by_path: HashMap::new(),
            walk_errors: Vec::new(),
            skipped: Vec::new(),
            tally: ScanTally::default(),
            found: 0,
            state: ScanState::Idle,
            acknowledgements,
            text: String::new(),
            verdicts: BTreeSet::new(),
            sort: Sort::default(),
            rows: Vec::new(),
            generation: 0,
            rescanning: BTreeSet::new(),
            scanned_worktrees: HashMap::new(),
        }
    }

    pub fn set_acknowledgements(&mut self, acknowledgements: Vec<Acknowledgement>) {
        self.acknowledgements = acknowledgements;
    }

    /// Clears the results for a new scan.
    pub fn start_scan(&mut self) {
        self.reports.clear();
        self.by_path.clear();
        self.walk_errors.clear();
        self.skipped.clear();
        self.tally = ScanTally::default();
        self.found = 0;
        self.state = ScanState::Running;
        self.rows.clear();
        self.rescanning.clear();
        self.scanned_worktrees.clear();
        self.generation += 1;
    }

    pub fn apply(&mut self, event: ScanEvent) {
        self.tally.record(&event);
        match event {
            ScanEvent::Found(_) => self.found += 1,
            ScanEvent::Checked(report) => {
                self.scanned_worktrees
                    .insert(report.path.clone(), report.worktrees.clone());
                self.replace(report);
            }
            ScanEvent::WalkError(error) => {
                tracing::warn!(message = %error.message, "couldn't read a folder");
                self.walk_errors.push(error);
            }
            ScanEvent::Skipped(path) => {
                if !self.skipped.contains(&path) {
                    self.skipped.push(path);
                    self.skipped.sort();
                }
            }
        }
    }

    /// The scan's events ended.
    pub fn finish_scan(&mut self) {
        if self.state == ScanState::Running {
            self.state = ScanState::Finished;
            let unchecked = self.tally.unchecked();
            if !unchecked.is_empty() {
                tracing::error!(?unchecked, "scan ended without checking every repo");
            }
        }
    }

    pub fn cancel_scan(&mut self) {
        if self.state == ScanState::Running {
            self.state = ScanState::Cancelled;
        }
    }

    /// Marks `path` as being checked again; the overall answer waits until it ends.
    pub fn start_rescan(&mut self, path: &Path) {
        self.rescanning.insert(path.to_path_buf());
    }

    pub fn is_rescanning(&self, path: &Path) -> bool {
        self.rescanning.contains(path)
    }

    /// Puts a rescan's report in place. A repo whose linked worktrees differ from the last
    /// full scan has worktrees no one checked, so it needs a full scan before it counts as safe.
    pub fn finish_rescan(&mut self, mut report: RepoReport) {
        if !self.rescanning.remove(&report.path) {
            tracing::debug!(repo = %report.path.display(), "dropping a rescan from an old scan");
            return;
        }
        let scanned = self.scanned_worktrees.get(&report.path);
        if scanned.is_some_and(|before| *before != report.worktrees) {
            tracing::warn!(repo = %report.path.display(), "worktrees changed since the scan");
            report.findings.insert(
                0,
                Finding::new(
                    FindingKind::Unreadable,
                    Level::NotVerified,
                    "This repo's linked worktrees changed since the last full scan, so the new \
                     ones weren't checked. Run a full scan.",
                )
                .evidence("git worktree list --porcelain"),
            );
            report.verdict = report.verdict.max(Level::NotVerified);
        }
        self.replace(report);
    }

    /// Puts a fresh report for one repo in place of the old one, such as after a rescan.
    pub fn replace(&mut self, mut report: RepoReport) {
        apply_acknowledgements(std::slice::from_mut(&mut report), &self.acknowledgements);
        match self.by_path.get(&report.path) {
            Some(&i) => self.reports[i] = report,
            None => {
                self.by_path.insert(report.path.clone(), self.reports.len());
                self.reports.push(report);
            }
        }
        self.rebuild_rows();
    }

    pub fn state(&self) -> ScanState {
        self.state
    }

    pub fn found(&self) -> usize {
        self.found
    }

    pub fn checked(&self) -> usize {
        self.reports.len()
    }

    pub fn walk_errors(&self) -> &[WalkError] {
        &self.walk_errors
    }

    pub fn skipped(&self) -> &[PathBuf] {
        &self.skipped
    }

    /// How many rows the table shows, and of how many repos; never suggests a partial scan
    /// is complete.
    pub fn row_count_label(&self) -> String {
        let shown = self.rows.len();
        let checked = self.checked();
        if self.found > checked {
            format!("Showing {shown} of {checked} checked, {} found", self.found)
        } else {
            format!("Showing {shown} of {checked}")
        }
    }

    /// How many repos have each verdict, ignoring the filter.
    pub fn count(&self, verdict: Level) -> usize {
        self.reports.iter().filter(|r| r.verdict == verdict).count()
    }

    pub fn overall(&self) -> Overall {
        match self.state {
            ScanState::Idle => Overall::Idle,
            ScanState::Running => Overall::Scanning,
            ScanState::Cancelled => Overall::Cancelled,
            ScanState::Finished => {
                let unchecked = self.tally.unchecked();
                let (review, acknowledged) =
                    (self.count(Level::Review), self.count(Level::Acknowledged));
                if !unchecked.is_empty() {
                    Overall::Incomplete(unchecked)
                } else if !self.rescanning.is_empty() {
                    Overall::Rescanning(self.rescanning.len())
                } else if self.count(Level::AtRisk) > 0 {
                    Overall::AtRisk
                } else if self.count(Level::NotVerified) > 0 || !self.walk_errors.is_empty() {
                    Overall::NotVerified
                } else if review + acknowledged > 0 {
                    Overall::NeedsReview {
                        review,
                        acknowledged,
                    }
                } else {
                    Overall::Safe
                }
            }
        }
    }

    pub fn report(&self, path: &Path) -> Option<&RepoReport> {
        self.by_path.get(path).map(|&i| &self.reports[i])
    }

    /// The reports the table shows, filtered and sorted.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &RepoReport> {
        self.rows.iter().map(|&i| &self.reports[i])
    }

    pub fn row(&self, row: usize) -> Option<&RepoReport> {
        self.rows.get(row).map(|&i| &self.reports[i])
    }

    /// Changes whenever the rows may have moved, so a view can find its selected repo again.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn row_of(&self, path: &Path) -> Option<usize> {
        let index = *self.by_path.get(path)?;
        self.rows.iter().position(|&i| i == index)
    }

    pub fn sort(&self) -> Sort {
        self.sort
    }

    pub fn set_sort(&mut self, sort: Sort) {
        self.sort = sort;
        self.rebuild_rows();
    }

    pub fn text_filter(&self) -> &str {
        &self.text
    }

    /// Shows only repos whose path or branch contains `text`, ignoring case.
    pub fn set_text_filter(&mut self, text: &str) {
        self.text = text.trim().to_lowercase();
        self.rebuild_rows();
    }

    /// The verdicts shown. Empty means all.
    pub fn verdict_filter(&self) -> &BTreeSet<Level> {
        &self.verdicts
    }

    pub fn toggle_verdict(&mut self, verdict: Level) {
        if !self.verdicts.remove(&verdict) {
            self.verdicts.insert(verdict);
        }
        self.rebuild_rows();
    }

    pub fn clear_verdicts(&mut self) {
        self.verdicts.clear();
        self.rebuild_rows();
    }

    /// Records in `config` that the user accepts `kind` findings on `repo`, and marks them
    /// acknowledged at once. Later reports for the repo, such as a rescan, stay acknowledged.
    pub fn acknowledge(
        &mut self,
        config: &Path,
        repo: &Path,
        kind: FindingKind,
        reason: &str,
    ) -> Result<(), String> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err("an acknowledgement needs a reason".into());
        }
        let entry = Acknowledgement {
            path: repo.to_path_buf(),
            all: false,
            kinds: vec![kind],
            reason: reason.to_string(),
        };
        append_acknowledgement(config, &entry).map_err(|err| {
            tracing::warn!(%err, "couldn't save the acknowledgement");
            err.to_string()
        })?;
        tracing::info!(repo = %repo.display(), %kind, "acknowledged");
        self.acknowledgements.push(entry);
        if let Some(&i) = self.by_path.get(repo) {
            apply_acknowledgements(
                std::slice::from_mut(&mut self.reports[i]),
                &self.acknowledgements,
            );
            self.rebuild_rows();
        }
        Ok(())
    }

    fn shown(&self, report: &RepoReport) -> bool {
        if !self.verdicts.is_empty() && !self.verdicts.contains(&report.verdict) {
            return false;
        }
        self.text.is_empty()
            || report
                .path
                .to_string_lossy()
                .to_lowercase()
                .contains(&self.text)
            || report
                .branch
                .as_deref()
                .is_some_and(|b| b.to_lowercase().contains(&self.text))
    }

    fn rebuild_rows(&mut self) {
        let mut rows: Vec<usize> = (0..self.reports.len())
            .filter(|&i| self.shown(&self.reports[i]))
            .collect();
        let Sort { key, descending } = self.sort;
        rows.sort_by(|&a, &b| {
            let (a, b) = (&self.reports[a], &self.reports[b]);
            let by_key = match key {
                SortKey::Verdict => a.verdict.cmp(&b.verdict),
                SortKey::Path => a.path.cmp(&b.path),
                SortKey::Findings => a.findings.len().cmp(&b.findings.len()),
                SortKey::Branch => match (&a.branch, &b.branch) {
                    (Some(x), Some(y)) => x.cmp(y),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => Ordering::Equal,
                },
            };
            let by_key = if descending { by_key.reverse() } else { by_key };
            by_key.then_with(|| a.path.cmp(&b.path))
        });
        self.rows = rows;
        self.generation += 1;
    }
}

#[cfg(test)]
mod tests {
    use reposafe_core::{RepoKind, RepoLocation};

    use super::*;

    fn report(path: &str, branch: Option<&str>, findings: &[(FindingKind, Level)]) -> RepoReport {
        RepoReport::new(
            location(path),
            branch.map(String::from),
            findings
                .iter()
                .map(|&(kind, level)| Finding::new(kind, level, format!("{kind} here")))
                .collect(),
        )
    }

    fn location(path: &str) -> RepoLocation {
        RepoLocation {
            path: PathBuf::from(path),
            kind: RepoKind::WorkTree,
        }
    }

    fn scanned(reports: Vec<RepoReport>) -> RepoList {
        let mut list = RepoList::new(Vec::new());
        list.start_scan();
        for report in reports {
            list.apply(ScanEvent::Found(location(report.path.to_str().unwrap())));
            list.apply(ScanEvent::Checked(report));
        }
        list.finish_scan();
        list
    }

    fn paths(list: &RepoList) -> Vec<String> {
        list.rows()
            .map(|r| r.path.to_string_lossy().into_owned())
            .collect()
    }

    const AT_RISK: (FindingKind, Level) = (FindingKind::Stash, Level::AtRisk);
    const NOT_VERIFIED: (FindingKind, Level) = (FindingKind::Lfs, Level::NotVerified);
    const REVIEW: (FindingKind, Level) = (FindingKind::IgnoredFiles, Level::Review);

    #[test]
    fn rows_appear_as_reports_stream_in() {
        let mut list = RepoList::new(Vec::new());
        list.start_scan();
        list.apply(ScanEvent::Found(location("/a")));
        list.apply(ScanEvent::Found(location("/b")));
        assert_eq!((list.found(), list.checked(), list.rows().len()), (2, 0, 0));
        list.apply(ScanEvent::Checked(report("/b", Some("main"), &[AT_RISK])));
        assert_eq!((list.found(), list.checked()), (2, 1));
        assert_eq!(paths(&list), ["/b"]);
        assert_eq!(list.overall(), Overall::Scanning);
    }

    #[test]
    fn at_risk_comes_first_then_by_path() {
        let list = scanned(vec![
            report("/a-safe", None, &[]),
            report("/z-risk", None, &[AT_RISK]),
            report("/m-unverified", None, &[NOT_VERIFIED]),
            report("/b-risk", None, &[AT_RISK, REVIEW]),
            report("/c-review", None, &[REVIEW]),
        ]);
        assert_eq!(
            paths(&list),
            [
                "/b-risk",
                "/z-risk",
                "/m-unverified",
                "/c-review",
                "/a-safe"
            ]
        );
    }

    #[test]
    fn sorts_by_each_column_both_ways() {
        let mut list = scanned(vec![
            report("/b", Some("zeta"), &[AT_RISK]),
            report("/a", None, &[REVIEW, NOT_VERIFIED, AT_RISK]),
            report("/c", Some("alpha"), &[REVIEW, REVIEW]),
        ]);
        let mut sorted = |key, descending| {
            list.set_sort(Sort { key, descending });
            paths(&list)
        };
        assert_eq!(sorted(SortKey::Path, false), ["/a", "/b", "/c"]);
        assert_eq!(sorted(SortKey::Path, true), ["/c", "/b", "/a"]);
        assert_eq!(sorted(SortKey::Findings, true), ["/a", "/c", "/b"]);
        assert_eq!(sorted(SortKey::Findings, false), ["/b", "/c", "/a"]);
        // A detached HEAD has no branch and sorts after every name.
        assert_eq!(sorted(SortKey::Branch, false), ["/c", "/b", "/a"]);
        assert_eq!(sorted(SortKey::Verdict, false), ["/c", "/a", "/b"]);
    }

    #[test]
    fn filters_by_verdict_and_text_together() {
        let mut list = scanned(vec![
            report("/work/API", Some("main"), &[AT_RISK]),
            report("/work/web", Some("fix-api"), &[NOT_VERIFIED]),
            report("/work/docs", Some("main"), &[]),
            report("/home/api-old", None, &[REVIEW]),
        ]);
        list.set_text_filter("api");
        assert_eq!(paths(&list), ["/work/API", "/work/web", "/home/api-old"]);
        list.toggle_verdict(Level::AtRisk);
        list.toggle_verdict(Level::Review);
        assert_eq!(paths(&list), ["/work/API", "/home/api-old"]);
        list.set_text_filter("");
        list.toggle_verdict(Level::AtRisk);
        assert_eq!(paths(&list), ["/home/api-old"]);
        // Counts describe the whole scan, not the filtered rows.
        assert_eq!(list.count(Level::Safe), 1);
        list.clear_verdicts();
        assert_eq!(list.rows().len(), 4);
    }

    #[test]
    fn new_reports_respect_the_filter_and_sort() {
        let mut list = scanned(vec![report("/b", None, &[AT_RISK])]);
        list.toggle_verdict(Level::AtRisk);
        list.apply(ScanEvent::Checked(report("/c", None, &[])));
        list.apply(ScanEvent::Checked(report("/a", None, &[AT_RISK])));
        assert_eq!(paths(&list), ["/a", "/b"]);
        assert_eq!(list.row_of(Path::new("/b")), Some(1));
        assert_eq!(list.row_of(Path::new("/c")), None);
    }

    #[test]
    fn the_row_count_says_when_repos_were_found_but_not_checked() {
        let mut list = RepoList::new(Vec::new());
        list.start_scan();
        for path in ["/a", "/b", "/c"] {
            list.apply(ScanEvent::Found(location(path)));
        }
        list.apply(ScanEvent::Checked(report("/a", None, &[AT_RISK])));
        list.apply(ScanEvent::Checked(report("/b", None, &[])));
        list.cancel_scan();
        assert_eq!(list.row_count_label(), "Showing 2 of 2 checked, 3 found");
        list.toggle_verdict(Level::AtRisk);
        assert_eq!(list.row_count_label(), "Showing 1 of 2 checked, 3 found");

        let done = scanned(vec![report("/a", None, &[]), report("/b", None, &[])]);
        assert_eq!(done.row_count_label(), "Showing 2 of 2");
    }

    #[test]
    fn counts_each_verdict() {
        let list = scanned(vec![
            report("/1", None, &[AT_RISK]),
            report("/2", None, &[AT_RISK, NOT_VERIFIED]),
            report("/3", None, &[NOT_VERIFIED]),
            report("/4", None, &[]),
        ]);
        let counts: Vec<usize> = Level::ALL_WORST_FIRST
            .iter()
            .map(|&l| list.count(l))
            .collect();
        assert_eq!(counts, [2, 1, 0, 0, 1]);
    }

    #[test]
    fn a_scan_is_safe_only_when_finished_complete_and_readable() {
        let safe = || report("/ok", None, &[]);
        assert_eq!(RepoList::new(Vec::new()).overall(), Overall::Idle);
        assert_eq!(scanned(vec![safe()]).overall(), Overall::Safe);

        let mut unreadable = scanned(vec![safe()]);
        unreadable.start_scan();
        unreadable.apply(ScanEvent::Checked(safe()));
        unreadable.apply(ScanEvent::WalkError(WalkError {
            path: Some(PathBuf::from("/private")),
            message: "permission denied".into(),
        }));
        unreadable.finish_scan();
        assert_eq!(unreadable.overall(), Overall::NotVerified);
        assert_eq!(unreadable.walk_errors().len(), 1);

        let mut skipped = scanned(vec![safe()]);
        skipped.start_scan();
        skipped.apply(ScanEvent::Checked(safe()));
        skipped.apply(ScanEvent::Skipped(PathBuf::from("/Dropbox")));
        skipped.finish_scan();
        assert_eq!(skipped.overall(), Overall::Safe);
        assert_eq!(skipped.skipped(), [PathBuf::from("/Dropbox")]);
        skipped.start_scan();
        assert!(skipped.skipped().is_empty());

        let mut incomplete = scanned(vec![safe()]);
        incomplete.start_scan();
        incomplete.apply(ScanEvent::Found(location("/lost")));
        incomplete.apply(ScanEvent::Found(location("/ok")));
        incomplete.apply(ScanEvent::Checked(safe()));
        incomplete.finish_scan();
        assert_eq!(
            incomplete.overall(),
            Overall::Incomplete(vec![PathBuf::from("/lost")])
        );

        let mut cancelled = scanned(vec![]);
        cancelled.start_scan();
        cancelled.apply(ScanEvent::Checked(safe()));
        cancelled.cancel_scan();
        assert_eq!(cancelled.overall(), Overall::Cancelled);

        assert_eq!(
            scanned(vec![safe(), report("/x", None, &[NOT_VERIFIED])]).overall(),
            Overall::NotVerified
        );
        assert_eq!(
            scanned(vec![report("/x", None, &[NOT_VERIFIED, AT_RISK])]).overall(),
            Overall::AtRisk
        );
    }

    #[test]
    fn review_and_acknowledged_rows_are_never_all_safe() {
        let dir = tempfile::tempdir().unwrap();
        let accepted = dir.path().join("accepted");
        std::fs::create_dir(&accepted).unwrap();
        let mut list = RepoList::new(vec![Acknowledgement {
            path: accepted.clone(),
            all: true,
            kinds: vec![],
            reason: "scratch".into(),
        }]);
        list.start_scan();
        for report in [
            report("/safe", None, &[]),
            report("/review-1", None, &[REVIEW]),
            report("/review-2", None, &[REVIEW]),
            report(accepted.to_str().unwrap(), None, &[AT_RISK]),
        ] {
            list.apply(ScanEvent::Checked(report));
        }
        list.finish_scan();
        assert_eq!(
            list.overall(),
            Overall::NeedsReview {
                review: 2,
                acknowledged: 1
            }
        );
        assert_eq!(
            scanned(vec![report("/r", None, &[REVIEW])]).overall(),
            Overall::NeedsReview {
                review: 1,
                acknowledged: 0
            }
        );
    }

    #[test]
    fn a_rescan_keeps_the_answer_pending_until_it_ends() {
        let mut list = scanned(vec![
            report("/a", None, &[]),
            report("/b", None, &[AT_RISK]),
        ]);
        list.start_rescan(Path::new("/b"));
        assert_eq!(list.overall(), Overall::Rescanning(1));
        list.start_rescan(Path::new("/a"));
        assert_eq!(list.overall(), Overall::Rescanning(2));
        assert!(list.is_rescanning(Path::new("/a")));
        list.finish_rescan(report("/b", None, &[]));
        assert_eq!(
            list.overall(),
            Overall::Rescanning(1),
            "never all safe while a repo is still being checked"
        );
        list.finish_rescan(report("/a", None, &[]));
        assert_eq!(list.overall(), Overall::Safe);
        assert!(!list.is_rescanning(Path::new("/a")));

        list.start_rescan(Path::new("/a"));
        list.start_scan();
        list.finish_scan();
        assert_eq!(
            list.overall(),
            Overall::Safe,
            "a new scan drops old rescans"
        );
    }

    #[test]
    fn a_rescan_that_finds_other_worktrees_asks_for_a_full_scan() {
        let with_worktrees = |worktrees: &[&str]| {
            let mut r = report("/a", None, &[]);
            r.worktrees = worktrees.iter().map(PathBuf::from).collect();
            r
        };
        let mut list = RepoList::new(Vec::new());
        list.start_scan();
        list.apply(ScanEvent::Checked(with_worktrees(&["/a-fix"])));
        list.finish_scan();

        list.start_rescan(Path::new("/a"));
        list.finish_rescan(with_worktrees(&["/a-fix"]));
        assert_eq!(list.report(Path::new("/a")).unwrap().verdict, Level::Safe);

        list.start_rescan(Path::new("/a"));
        list.finish_rescan(with_worktrees(&["/a-fix", "/a-new"]));
        let row = list.report(Path::new("/a")).unwrap();
        assert_eq!(row.verdict, Level::NotVerified);
        assert!(row.findings[0].message.contains("full scan"), "{row:?}");
        assert_eq!(list.overall(), Overall::NotVerified);

        list.start_rescan(Path::new("/a"));
        list.finish_rescan(with_worktrees(&["/a-fix", "/a-new"]));
        assert_eq!(
            list.report(Path::new("/a")).unwrap().verdict,
            Level::NotVerified,
            "still compared with the last full scan"
        );
    }

    #[test]
    fn starting_a_scan_clears_the_last_one() {
        let mut list = scanned(vec![report("/a", None, &[AT_RISK])]);
        list.start_scan();
        assert_eq!(list.rows().len(), 0);
        assert_eq!((list.found(), list.count(Level::AtRisk)), (0, 0));
        assert_eq!(list.state(), ScanState::Running);
    }

    #[test]
    fn a_rescan_replaces_the_row_in_place() {
        let mut list = scanned(vec![
            report("/a", None, &[AT_RISK]),
            report("/b", None, &[AT_RISK]),
        ]);
        list.replace(report("/a", Some("main"), &[]));
        assert_eq!(paths(&list), ["/b", "/a"]);
        assert_eq!(list.count(Level::AtRisk), 1);
        assert_eq!(
            list.report(Path::new("/a")).unwrap().branch.as_deref(),
            Some("main")
        );
    }

    #[test]
    fn configured_acknowledgements_apply_as_reports_arrive() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let mut list = RepoList::new(vec![Acknowledgement {
            path: repo.clone(),
            all: false,
            kinds: vec![FindingKind::Stash],
            reason: "old experiments".into(),
        }]);
        list.start_scan();
        list.apply(ScanEvent::Checked(report(
            repo.to_str().unwrap(),
            None,
            &[AT_RISK],
        )));
        let report = list.report(&repo).unwrap();
        assert_eq!(report.verdict, Level::Acknowledged);
        assert_eq!(
            report.findings[0].acknowledged.as_deref(),
            Some("old experiments")
        );
    }

    #[test]
    fn acknowledging_writes_the_config_and_updates_the_row_at_once() {
        let dir = tempfile::tempdir().unwrap();
        // Windows doesn't allow `"` in file names.
        let name = if cfg!(windows) {
            "repo & 'co'"
        } else {
            "repo & \"co\""
        };
        let repo = dir.path().join(name);
        std::fs::create_dir(&repo).unwrap();
        let config = dir.path().join("reposafe").join("config.toml");
        let at_risk = || {
            report(
                repo.to_str().unwrap(),
                None,
                &[AT_RISK, (FindingKind::Untracked, Level::AtRisk), REVIEW],
            )
        };
        let mut list = scanned(vec![at_risk(), report("/z", None, &[AT_RISK])]);

        list.acknowledge(&config, &repo, FindingKind::Stash, "  scratch work  ")
            .unwrap();
        let row = list.report(&repo).unwrap();
        assert_eq!(row.verdict, Level::AtRisk, "untracked files still count");
        assert_eq!(
            row.findings[0].acknowledged.as_deref(),
            Some("scratch work")
        );
        list.acknowledge(&config, &repo, FindingKind::Untracked, "generated")
            .unwrap();
        assert_eq!(list.report(&repo).unwrap().verdict, Level::Review);
        assert_eq!(list.count(Level::AtRisk), 1);
        assert_eq!(paths(&list)[0], "/z");

        let saved = reposafe_core::Settings::load(Some(&config)).unwrap();
        let kinds: Vec<_> = saved
            .acknowledge
            .iter()
            .map(|a| (a.path.clone(), a.kinds.clone(), a.reason.clone()))
            .collect();
        assert_eq!(
            kinds,
            [
                (
                    repo.clone(),
                    vec![FindingKind::Stash],
                    "scratch work".into()
                ),
                (
                    repo.clone(),
                    vec![FindingKind::Untracked],
                    "generated".into()
                ),
            ]
        );

        list.replace(at_risk());
        assert_eq!(
            list.report(&repo).unwrap().verdict,
            Level::Review,
            "a rescan keeps the acknowledgement"
        );
    }

    #[test]
    fn acknowledging_needs_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let mut list = scanned(vec![report("/a", None, &[AT_RISK])]);
        let err = list
            .acknowledge(&config, Path::new("/a"), FindingKind::Stash, " \n ")
            .unwrap_err();
        assert!(err.contains("reason"), "{err}");
        assert!(!config.exists());
        assert_eq!(list.count(Level::AtRisk), 1);
    }

    #[test]
    fn a_failed_write_leaves_the_row_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "roots = 3\n").unwrap();
        let mut list = scanned(vec![report("/a", None, &[AT_RISK])]);
        let err = list
            .acknowledge(&config, Path::new("/a"), FindingKind::Stash, "fine")
            .unwrap_err();
        assert!(err.contains("config.toml"), "{err}");
        assert_eq!(list.count(Level::AtRisk), 1);
        list.replace(report("/a", None, &[AT_RISK]));
        assert_eq!(list.count(Level::AtRisk), 1);
    }
}
