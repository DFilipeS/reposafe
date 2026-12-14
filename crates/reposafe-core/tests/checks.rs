use std::fs;
use std::path::Path;

use reposafe_core::fixture::{Fixture, git, write};
use reposafe_core::{
    Finding, FindingKind, Git, GitVersion, Level, RepoKind, RepoLocation, check_repo,
};

fn check(path: &Path, kind: RepoKind) -> reposafe_core::RepoReport {
    let git = Git::detect().unwrap();
    check_repo(
        &git,
        RepoLocation {
            path: path.to_path_buf(),
            kind,
        },
    )
}

fn finding(report: &reposafe_core::RepoReport, kind: FindingKind) -> &Finding {
    report
        .findings
        .iter()
        .find(|f| f.kind == kind)
        .unwrap_or_else(|| panic!("no {kind} finding in {:#?}", report.findings))
}

fn kinds(report: &reposafe_core::RepoReport) -> Vec<FindingKind> {
    report.findings.iter().map(|f| f.kind).collect()
}

#[test]
fn pushed_clean_repo_is_safe() {
    let fx = Fixture::new();
    let repo = fx.repo("clean");
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(report.findings, vec![]);
    assert_eq!(report.verdict, Level::Safe);
    assert_eq!(report.branch.as_deref(), Some("main"));
}

#[test]
fn staged_changes_are_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("staged");
    write(&repo, "new.txt", "x");
    write(&repo, "README.md", "changed\n");
    git(&repo, &["add", "new.txt", "README.md"]);
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::Staged);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.details, vec!["README.md", "new.txt"]);
    assert_eq!(f.evidence.as_deref(), Some("git diff --cached --stat"));
    assert_eq!(kinds(&report), vec![FindingKind::Staged]);
    assert_eq!(report.verdict, Level::AtRisk);
}

#[test]
fn unstaged_changes_are_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("unstaged");
    write(&repo, "README.md", "changed\n");
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::Unstaged);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.details, vec!["README.md"]);
    assert_eq!(kinds(&report), vec![FindingKind::Unstaged]);
}

#[test]
fn renamed_file_is_one_staged_change() {
    let fx = Fixture::new();
    let repo = fx.repo("renamed");
    git(&repo, &["mv", "README.md", "READ ME.md"]);
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        finding(&report, FindingKind::Staged).details,
        vec!["READ ME.md"]
    );
    assert_eq!(kinds(&report), vec![FindingKind::Staged]);
}

#[test]
fn conflicted_files_are_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("conflicted");
    git(&repo, &["checkout", "-q", "-b", "other"]);
    write(&repo, "README.md", "other\n");
    git(&repo, &["commit", "-q", "-am", "other"]);
    git(&repo, &["checkout", "-q", "main"]);
    write(&repo, "README.md", "main\n");
    git(&repo, &["commit", "-q", "-am", "main"]);
    let merge = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=f",
            "-c",
            "user.email=f@e",
            "merge",
            "-q",
            "other",
        ])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(!merge.status.success(), "merge should conflict");
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::Conflicted);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.details, vec!["README.md"]);
    assert!(!kinds(&report).contains(&FindingKind::Unstaged));
}

#[test]
fn untracked_files_are_at_risk_but_nested_repos_are_left_to_their_own_report() {
    let fx = Fixture::new();
    let repo = fx.repo("untracked");
    write(&repo, "notes/todo.txt", "x");
    fx.repo("untracked/libs/inner");
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::Untracked);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.details, vec!["notes/todo.txt"]);
}

#[test]
fn ignored_files_are_not_untracked() {
    let fx = Fixture::new();
    let repo = fx.repo("ignored");
    write(&repo, ".gitignore", "*.log\n");
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "ignore"]);
    git(&repo, &["push", "-q"]);
    write(&repo, "debug.log", "x");
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);
}

#[test]
fn stashes_are_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("stash");
    write(&repo, "README.md", "one\n");
    git(&repo, &["stash", "-q"]);
    write(&repo, "README.md", "two\n");
    git(&repo, &["stash", "-q"]);
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::Stash);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.message, "2 stashes");
    assert_eq!(f.evidence.as_deref(), Some("git stash list"));
    assert_eq!(kinds(&report), vec![FindingKind::Stash]);
}

#[test]
fn stashes_are_found_with_git_older_than_2_35() {
    let fx = Fixture::new();
    let repo = fx.repo("old-git-stash");
    write(&repo, "README.md", "one\n");
    git(&repo, &["stash", "-q"]);
    let git = Git::detect().unwrap().assume_version(GitVersion(2, 34, 1));
    let report = check_repo(
        &git,
        RepoLocation {
            path: repo,
            kind: RepoKind::WorkTree,
        },
    );
    assert_eq!(finding(&report, FindingKind::Stash).message, "1 stash");
}

#[test]
fn repo_without_remote_is_at_risk() {
    let fx = Fixture::new();
    let repo = fx.local_repo("lonely");
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::NoRemote);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.evidence.as_deref(), Some("git remote -v"));
    assert_eq!(kinds(&report), vec![FindingKind::NoRemote]);
}

#[test]
fn bare_repo_without_remote_is_at_risk_and_skips_working_tree_checks() {
    let fx = Fixture::new();
    let bare = fx.scan_root.join("backup.git");
    git(
        &fx.scan_root,
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    let report = check(&bare, RepoKind::Bare);
    assert_eq!(kinds(&report), vec![FindingKind::NoRemote]);
}

#[test]
fn corrupt_repo_is_unreadable_with_gits_message() {
    let fx = Fixture::new();
    let repo = fx.repo("corrupt");
    fs::write(repo.join(".git/index"), "garbage").unwrap();
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::Unreadable);
    assert_eq!(f.level, Level::AtRisk);
    assert!(f.message.contains("index file"), "{}", f.message);
    assert_eq!(kinds(&report), vec![FindingKind::Unreadable]);
}

#[test]
fn folder_with_empty_git_dir_is_unreadable_and_not_its_parent() {
    let fx = Fixture::new();
    let outer = fx.repo("outer");
    let broken = outer.join("broken");
    fs::create_dir_all(broken.join(".git")).unwrap();
    let report = check(&broken, RepoKind::WorkTree);
    assert_eq!(kinds(&report), vec![FindingKind::Unreadable]);
}

/// Makes Git's cached stat data for `rel` stale, as copying or restoring a repo does.
fn make_stat_stale(repo: &Path, rel: &str) {
    let file = fs::File::options()
        .write(true)
        .open(repo.join(rel))
        .unwrap();
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
    file.set_modified(past).unwrap();
}

#[test]
fn filter_drivers_from_the_repos_own_config_never_run() {
    let fx = Fixture::new();
    let repo = fx.repo("filtered");
    let marker = fx.remotes.join("ran.txt");
    let marker_sh = marker.to_str().unwrap().replace('\\', "/");
    write(
        &repo,
        ".gitattributes",
        "a.txt filter=evil\nb.txt filter=proc\n",
    );
    write(&repo, "a.txt", "a\n");
    write(&repo, "b.txt", "b\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "filtered"]);
    git(&repo, &["push", "-q"]);
    let clean = format!("echo clean >> '{marker_sh}'; cat");
    let process = format!("sh -c \"echo process >> '{marker_sh}'; exit 1\"");
    git(&repo, &["config", "filter.evil.clean", &clean]);
    git(&repo, &["config", "filter.evil.required", "true"]);
    git(&repo, &["config", "filter.proc.process", &process]);
    make_stat_stale(&repo, "a.txt");
    make_stat_stale(&repo, "b.txt");

    let report = check(&repo, RepoKind::WorkTree);
    assert!(
        !marker.exists(),
        "a filter ran: {}",
        fs::read_to_string(&marker).unwrap()
    );
    assert_eq!(report.findings, vec![]);
}

#[test]
fn every_change_kind_together() {
    let fx = Fixture::new();
    let repo = fx.local_repo("everything");
    write(&repo, "a.txt", "a");
    git(&repo, &["add", "a.txt"]);
    write(&repo, "README.md", "edit\n");
    write(&repo, "b.txt", "b");
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        kinds(&report),
        vec![
            FindingKind::Staged,
            FindingKind::Unstaged,
            FindingKind::Untracked,
            FindingKind::NoRemote
        ]
    );
}
