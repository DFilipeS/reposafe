use std::fs;
use std::path::Path;

use reposafe_core::fixture::{Fixture, git, server, write};
use reposafe_core::{
    Finding, FindingKind, Git, GitVersion, Level, Network, NetworkOptions, RepoKind, RepoLocation,
    check_repo,
};

fn check(path: &Path, kind: RepoKind) -> reposafe_core::RepoReport {
    let git = Git::detect().unwrap();
    check_repo(
        &git,
        &Network::new(git.clone(), NetworkOptions::default()),
        RepoLocation {
            path: path.to_path_buf(),
            kind,
        },
    )
}

fn check_offline(path: &Path) -> reposafe_core::RepoReport {
    let git = Git::detect().unwrap();
    let options = NetworkOptions {
        offline: true,
        ..NetworkOptions::default()
    };
    check_repo(
        &git,
        &Network::new(git.clone(), options),
        RepoLocation {
            path: path.to_path_buf(),
            kind: RepoKind::WorkTree,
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

/// Commits and pushes a `.gitignore`, so only the ignored files themselves are left to report.
fn ignore(repo: &Path, patterns: &str) {
    write(repo, ".gitignore", patterns);
    git(repo, &["add", ".gitignore"]);
    git(repo, &["commit", "-q", "-m", "ignore"]);
    git(repo, &["push", "-q"]);
}

#[test]
fn ignored_env_file_is_reported_for_review() {
    let fx = Fixture::new();
    let repo = fx.repo("env");
    ignore(&repo, ".env\n");
    write(&repo, ".env", "SECRET=1\n");
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::IgnoredFiles);
    assert_eq!(f.level, Level::Review);
    assert_eq!(f.message, "1 ignored path that may not be rebuildable");
    assert_eq!(f.details, vec![".env"]);
    assert_eq!(f.evidence.as_deref(), Some("git status --ignored=matching"));
    assert_eq!(kinds(&report), vec![FindingKind::IgnoredFiles]);
    assert_eq!(report.verdict, Level::Review);
}

#[test]
fn ignored_folders_with_data_are_reported_as_one_path() {
    let fx = Fixture::new();
    let repo = fx.repo("data");
    ignore(&repo, "data/\n*.sqlite\n");
    write(&repo, "data/a/one.csv", "1");
    write(&repo, "data/two.csv", "2");
    write(&repo, "app/local.sqlite", "3");
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::IgnoredFiles);
    assert_eq!(f.message, "2 ignored paths that may not be rebuildable");
    assert_eq!(f.details, vec!["app/local.sqlite", "data/"]);
}

#[test]
fn rebuildable_artifacts_are_not_reported() {
    let fx = Fixture::new();
    let repo = fx.repo("artifacts");
    ignore(
        &repo,
        "node_modules/\ntarget/\n__pycache__/\n*.pyc\n.DS_Store\n.idea/\n*.o\n.venv/\n",
    );
    write(&repo, "node_modules/left-pad/index.js", "x");
    write(&repo, "web/node_modules/.bin/tool", "x");
    write(&repo, "target/debug/app", "x");
    write(&repo, "src/__pycache__/m.cpython-312.pyc", "x");
    write(&repo, "src/stale.pyc", "x");
    write(&repo, ".DS_Store", "x");
    write(&repo, "docs/.DS_Store", "x");
    write(&repo, ".idea/workspace.xml", "x");
    write(&repo, "lib/util.o", "x");
    write(&repo, ".venv/bin/python", "x");
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);
}

#[test]
fn ignored_editor_project_config_is_reported() {
    let fx = Fixture::new();
    let repo = fx.repo("editor-config");
    ignore(&repo, ".vscode/\n.settings/\n.project\n");
    write(&repo, ".vscode/launch.json", "{}");
    write(&repo, ".settings/org.eclipse.jdt.core.prefs", "x");
    write(&repo, ".project", "x");
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        finding(&report, FindingKind::IgnoredFiles).details,
        vec![".project", ".settings/", ".vscode/"]
    );
}

#[test]
fn rebuildable_names_only_hide_whole_path_components() {
    let fx = Fixture::new();
    let repo = fx.repo("lookalikes");
    ignore(&repo, "*\n!.gitignore\n");
    write(&repo, "targets/list.txt", "x");
    write(&repo, "my-build/notes.txt", "x");
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        finding(&report, FindingKind::IgnoredFiles).details,
        vec!["my-build/", "targets/"]
    );
}

#[test]
fn ignored_folder_holding_only_a_nested_repo_is_not_ignored_files() {
    let fx = Fixture::new();
    let repo = fx.repo("outer");
    ignore(&repo, "vendor/\n");
    fx.repo("outer/vendor/lib");
    write(&repo, "vendor/lib/build/out.bin", "x");
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);
}

#[test]
fn ignored_nested_repo_folder_is_not_ignored_files() {
    let fx = Fixture::new();
    let repo = fx.repo("outer");
    ignore(&repo, "vendor/lib/\n");
    fx.repo("outer/vendor/lib");
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);
}

#[test]
fn ignored_folder_with_a_nested_repo_and_other_files_is_still_reported() {
    let fx = Fixture::new();
    let repo = fx.repo("outer");
    ignore(&repo, "vendor/\n");
    fx.repo("outer/vendor/lib");
    write(&repo, "vendor/patches/mine.diff", "x");
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        finding(&report, FindingKind::IgnoredFiles).details,
        vec!["vendor/"]
    );
}

#[test]
fn ignored_folder_holding_only_rebuildable_folders_is_not_reported() {
    let fx = Fixture::new();
    let repo = fx.repo("only-artifacts");
    ignore(&repo, "tools/\n");
    write(&repo, "tools/node_modules/x/index.js", "x");
    write(&repo, "tools/target/debug/app", "x");
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);
}

#[test]
fn ignored_files_list_is_capped_with_the_total_in_the_message() {
    let fx = Fixture::new();
    let repo = fx.repo("many");
    ignore(&repo, "*.dat\n");
    for n in 0..60 {
        write(&repo, &format!("d{n:02}.dat"), "x");
    }
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::IgnoredFiles);
    assert_eq!(
        f.message,
        "60 ignored paths that may not be rebuildable (showing the first 50)"
    );
    assert_eq!(f.details.len(), 50);
    assert_eq!(f.details[0], "d00.dat");
    assert_eq!(f.details[49], "d49.dat");
}

#[test]
fn ignored_files_do_not_hide_at_risk_findings() {
    let fx = Fixture::new();
    let repo = fx.repo("both");
    ignore(&repo, ".env\n");
    write(&repo, ".env", "x");
    write(&repo, "notes.txt", "x");
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        kinds(&report),
        vec![FindingKind::Untracked, FindingKind::IgnoredFiles]
    );
    assert_eq!(report.verdict, Level::AtRisk);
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
        &Network::new(git.clone(), NetworkOptions::default()),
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

fn commit(repo: &Path, file: &str) {
    write(repo, file, file);
    git(repo, &["add", file]);
    git(repo, &["commit", "-q", "-m", file]);
}

fn findings_of(report: &reposafe_core::RepoReport, kind: FindingKind) -> Vec<&Finding> {
    report.findings.iter().filter(|f| f.kind == kind).collect()
}

#[test]
fn ignored_files_cost_no_extra_git_call() {
    let fx = Fixture::new();
    let repo = fx.repo("ignored-calls");
    ignore(&repo, ".env\nnode_modules/\n");
    write(&repo, ".env", "x");
    write(&repo, "node_modules/a/b.js", "x");
    let git = Git::detect().unwrap();
    let network = Network::new(git.clone(), NetworkOptions::default());
    network.status(&server().url(&fx.remotes.join("ignored-calls.git")));
    let before = git.calls();
    let report = check_repo(
        &git,
        &network,
        RepoLocation {
            path: repo,
            kind: RepoKind::WorkTree,
        },
    );
    assert_eq!(kinds(&report), vec![FindingKind::IgnoredFiles]);
    assert_eq!(git.calls() - before, 3);
}

#[test]
fn pushed_clean_repo_needs_three_git_calls_besides_one_ls_remote_per_url() {
    let fx = Fixture::new();
    let repo = fx.repo("calls");
    for file in ["a.txt", "dir/a much longer file name.txt", "dir/b.txt", "z"] {
        write(&repo, file, file);
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "files"]);
    git(&repo, &["push", "-q", "origin", "main"]);
    let runner = Git::detect().unwrap();
    let network = Network::new(runner.clone(), NetworkOptions::default());
    let before = runner.calls();
    network.status(&server().url(&fx.remotes.join("calls.git")));
    assert_eq!(
        runner.calls() - before,
        2,
        "one read of core.sshCommand per scan, and the ls-remote"
    );
    for version in ["2", "3", "4"] {
        git(&repo, &["update-index", "--index-version", version]);
        let before = runner.calls();
        let report = check_repo(
            &runner,
            &network,
            RepoLocation {
                path: repo.clone(),
                kind: RepoKind::WorkTree,
            },
        );
        assert_eq!(report.findings, vec![]);
        assert_eq!(runner.calls() - before, 3, "index version {version}");
    }
}

#[test]
fn unpushed_commits_are_reported_per_branch() {
    let fx = Fixture::new();
    let repo = fx.repo("branches");
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    commit(&repo, "f1.txt");
    commit(&repo, "f2.txt");
    git(&repo, &["checkout", "-q", "main"]);
    commit(&repo, "m1.txt");
    git(&repo, &["branch", "merged-elsewhere", "HEAD~1"]);

    let report = check(&repo, RepoKind::WorkTree);
    let found = findings_of(&report, FindingKind::UnpushedCommits);
    assert_eq!(found.len(), 2, "{:#?}", report.findings);
    assert_eq!(
        found[0].message,
        "2 commits on branch feature that no remote has"
    );
    assert_eq!(found[0].details, vec!["feature"]);
    assert_eq!(
        found[0].evidence.as_deref(),
        Some("git fetch --prune && git log --oneline feature --not --remotes")
    );
    assert_eq!(
        found[1].message,
        "1 commit on branch main that no remote has"
    );
    assert_eq!(found[0].level, Level::AtRisk);
    assert_eq!(report.verdict, Level::AtRisk);
}

#[test]
fn a_branch_counts_as_pushed_when_any_remote_ref_contains_it() {
    let fx = Fixture::new();
    let repo = fx.repo("renamed-push");
    git(&repo, &["checkout", "-q", "-b", "local-name"]);
    commit(&repo, "a.txt");
    git(&repo, &["push", "-q", "origin", "local-name:other-name"]);
    git(&repo, &["checkout", "-q", "-b", "behind", "HEAD~1"]);
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);
}

#[test]
fn tags_on_commits_no_remote_has_are_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("tags");
    git(&repo, &["tag", "pushed-commit"]);
    git(&repo, &["checkout", "-q", "-b", "gone"]);
    commit(&repo, "a.txt");
    git(&repo, &["tag", "-a", "-m", "release", "v2"]);
    commit(&repo, "b.txt");
    git(&repo, &["tag", "v3"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", "-q", "-D", "gone"]);

    let report = check_offline(&repo);
    let f = finding(&report, FindingKind::UnpushedTags);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.message, "2 tags on commits no remote has");
    assert_eq!(f.details, vec!["v2 (1 commit)", "v3 (2 commits)"]);
    assert_eq!(
        f.evidence.as_deref(),
        Some("git log --oneline --tags --not --remotes")
    );
    let rest = findings_of(&report, FindingKind::UnpushedTags);
    assert_eq!(rest.len(), 2, "{:#?}", report.findings);
    assert_eq!(rest[1].level, Level::NotVerified);
    assert_eq!(rest[1].details, vec!["pushed-commit"]);

    let online = check(&repo, RepoKind::WorkTree);
    assert_eq!(kinds(&online), vec![FindingKind::UnpushedTags]);
    let f = &online.findings[0];
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.message, "3 tags that no server has");
    assert_eq!(
        f.details,
        vec![
            "pushed-commit (not on the server)",
            "v2 (1 commit)",
            "v3 (2 commits)"
        ]
    );
    assert_eq!(f.evidence.as_deref(), Some("git push --dry-run --tags"));
}

#[test]
fn tags_are_not_verified_offline_and_need_the_same_object_on_the_server() {
    let fx = Fixture::new();
    let repo = fx.repo("tag-proof");
    git(&repo, &["tag", "-a", "-m", "private notes", "annotated"]);
    git(&repo, &["tag", "light"]);
    write(&fx.remotes, "blob.txt", "private\n");
    let blob_path = fx.remotes.join("blob.txt");
    let blob = git(&repo, &["hash-object", "-w", blob_path.to_str().unwrap()]);
    git(&repo, &["tag", "blob-tag", blob.trim()]);
    let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
    git(&repo, &["tag", "-a", "-m", "tree", "tree-tag", tree.trim()]);

    let report = check_offline(&repo);
    let f = finding(&report, FindingKind::UnpushedTags);
    assert_eq!(f.level, Level::NotVerified);
    assert_eq!(
        f.message,
        "4 tags reposafe can't confirm were pushed; tags are checked against the server in online mode"
    );
    assert_eq!(
        f.details,
        vec!["annotated", "blob-tag", "light", "tree-tag"]
    );
    assert_eq!(f.evidence.as_deref(), Some("git ls-remote --tags"));
    assert_eq!(
        kinds(&report),
        vec![FindingKind::UnpushedTags, FindingKind::Offline]
    );
    assert_eq!(report.verdict, Level::NotVerified);

    // Online, the same tags are at risk until the server has each one, then safe.
    let online = check(&repo, RepoKind::WorkTree);
    assert_eq!(kinds(&online), vec![FindingKind::UnpushedTags]);
    assert_eq!(online.findings[0].level, Level::AtRisk);
    assert_eq!(online.findings[0].details.len(), 4);
    git(&repo, &["push", "-q", "origin", "--tags"]);
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);
}

#[test]
fn detached_head_with_commits_on_no_branch_is_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("detached");
    git(&repo, &["checkout", "-q", "--detach"]);
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);

    commit(&repo, "a.txt");
    commit(&repo, "b.txt");
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::DetachedHead);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.message, "Detached HEAD has 2 commits on no branch");
    assert_eq!(
        f.evidence.as_deref(),
        Some("git fetch --prune && git log --oneline HEAD --not --remotes --branches")
    );
    assert_eq!(kinds(&report), vec![FindingKind::DetachedHead]);

    git(&repo, &["branch", "saved"]);
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(kinds(&report), vec![FindingKind::UnpushedCommits]);
}

#[test]
fn bare_repo_gets_commit_checks() {
    let fx = Fixture::new();
    let repo = fx.repo("source");
    commit(&repo, "a.txt");
    let bare = fx.scan_root.join("backup.git");
    git(
        &fx.scan_root,
        &[
            "clone",
            "-q",
            "--bare",
            repo.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let source = server().url(&fx.remotes.join("source.git"));
    git(&bare, &["remote", "set-url", "origin", &source]);
    git(&bare, &["update-ref", "refs/remotes/origin/main", "main~1"]);
    let report = check(&bare, RepoKind::Bare);
    assert_eq!(kinds(&report), vec![FindingKind::UnpushedCommits]);
    assert_eq!(
        report.findings[0].message,
        "1 commit on branch main that no remote has"
    );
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

/// Runs a git command that is expected to stop with a conflict.
fn git_fails(repo: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=f",
            "-c",
            "user.email=f@e",
            "-c",
            "core.editor=true",
        ])
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(!out.status.success(), "git {args:?} should stop");
}

/// A pushed repo where `main` and `other` change README.md differently.
fn diverged(fx: &Fixture, rel: &str) -> std::path::PathBuf {
    let repo = fx.repo(rel);
    git(&repo, &["checkout", "-q", "-b", "other"]);
    write(&repo, "README.md", "other\n");
    git(&repo, &["commit", "-q", "-am", "other"]);
    git(&repo, &["checkout", "-q", "main"]);
    write(&repo, "README.md", "main\n");
    git(&repo, &["commit", "-q", "-am", "main"]);
    git(&repo, &["push", "-q", "origin", "main", "other"]);
    repo
}

fn operation(report: &reposafe_core::RepoReport) -> &str {
    &finding(report, FindingKind::OperationInProgress).message
}

#[test]
fn operations_in_progress_are_at_risk() {
    let fx = Fixture::new();
    let cases: [(&str, &[&str], &str); 4] = [
        ("merge", &["merge", "other"], "Merge in progress"),
        ("rebase", &["rebase", "other"], "Rebase in progress"),
        ("pick", &["cherry-pick", "other"], "Cherry-pick in progress"),
        (
            "revert",
            &["revert", "--no-edit", "HEAD"],
            "Revert in progress",
        ),
    ];
    for (name, args, message) in cases {
        let repo = diverged(&fx, name);
        if name == "revert" {
            write(&repo, "README.md", "edited after\n");
            git(&repo, &["commit", "-q", "-am", "after"]);
            git(&repo, &["push", "-q"]);
            git_fails(&repo, &["revert", "--no-edit", "HEAD~1"]);
        } else {
            git_fails(&repo, args);
        }
        let report = check(&repo, RepoKind::WorkTree);
        assert_eq!(operation(&report), message, "{name}");
        let f = finding(&report, FindingKind::OperationInProgress);
        assert_eq!(f.level, Level::AtRisk);
        assert_eq!(f.evidence.as_deref(), Some("git status"));
    }
}

#[test]
fn bisect_in_progress_is_at_risk() {
    let fx = Fixture::new();
    let repo = diverged(&fx, "bisect");
    git(&repo, &["bisect", "start"]);
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(operation(&report), "Bisect in progress");
    assert_eq!(kinds(&report), vec![FindingKind::OperationInProgress]);
}

#[test]
fn operations_are_found_in_linked_worktrees_and_submodules() {
    let fx = Fixture::new();
    let repo = diverged(&fx, "app");
    let worktree = fx.scan_root.join("app-wt");
    git(&repo, &["checkout", "-q", "--detach"]);
    git(
        &repo,
        &["worktree", "add", "-q", worktree.to_str().unwrap(), "main"],
    );
    git_fails(&worktree, &["merge", "other"]);
    assert_eq!(
        operation(&check(&worktree, RepoKind::GitFile)),
        "Merge in progress"
    );
    assert!(!kinds(&check(&repo, RepoKind::WorkTree)).contains(&FindingKind::OperationInProgress));

    let lib = fx.repo("lib");
    let host = fx.repo("host");
    git(
        &host,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            lib.to_str().unwrap(),
            "vendor/lib",
        ],
    );
    let sub = host.join("vendor/lib");
    git(&sub, &["bisect", "start"]);
    assert_eq!(
        operation(&check(&sub, RepoKind::GitFile)),
        "Bisect in progress"
    );
}

#[test]
fn edits_hidden_by_skip_worktree_or_assume_unchanged_are_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("hidden");
    for file in ["skip.txt", "assume.txt", "same.txt", "sub dir/skip too.txt"] {
        write(&repo, file, "original\n");
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "files"]);
    git(&repo, &["push", "-q"]);
    git(
        &repo,
        &[
            "update-index",
            "--skip-worktree",
            "skip.txt",
            "same.txt",
            "sub dir/skip too.txt",
        ],
    );
    git(&repo, &["update-index", "--assume-unchanged", "assume.txt"]);
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);

    write(&repo, "skip.txt", "local secret config\n");
    write(&repo, "assume.txt", "edited\n");
    write(&repo, "sub dir/skip too.txt", "edited\n");
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::HiddenChanges);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(
        f.message,
        "3 files with changes Git is told to ignore (skip-worktree or assume-unchanged)"
    );
    assert_eq!(
        f.details,
        vec!["assume.txt", "skip.txt", "sub dir/skip too.txt"]
    );
    assert_eq!(f.evidence.as_deref(), Some("git ls-files -v"));
    assert_eq!(kinds(&report), vec![FindingKind::HiddenChanges]);

    for layout in [&["--index-version", "4"][..], &["--split-index"]] {
        git(&repo, &[&["update-index"], layout].concat());
        let again = check(&repo, RepoKind::WorkTree);
        assert_eq!(again.findings, report.findings, "{layout:?}");
    }
}

#[test]
fn sparse_checkout_files_missing_from_disk_are_not_hidden_changes() {
    let fx = Fixture::new();
    let repo = fx.repo("sparse");
    write(&repo, "keep/a.txt", "a\n");
    write(&repo, "away/b.txt", "b\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "dirs"]);
    git(&repo, &["push", "-q"]);
    git(&repo, &["sparse-checkout", "set", "keep"]);
    assert!(!repo.join("away/b.txt").exists());
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);
}

#[test]
fn remotes_on_the_same_disk_are_at_risk() {
    let fx = Fixture::new();
    let backup = fx.remotes.join("backup.git");
    git(
        &fx.remotes,
        &["init", "-q", "--bare", backup.to_str().unwrap()],
    );
    let backup_url = format!(
        "file:///{}",
        backup
            .to_str()
            .unwrap()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let cases = [
        ("plain", backup.to_str().unwrap().to_string()),
        ("file-url", backup_url),
        ("relative", "../../remotes/backup.git".to_string()),
    ];
    for (name, url) in cases {
        let repo = fx.local_repo(name);
        git(&repo, &["remote", "add", "backup", &url]);
        git(&repo, &["push", "-q", "backup", &format!("main:{name}")]);
        let report = check(&repo, RepoKind::WorkTree);
        let f = finding(&report, FindingKind::LocalRemote);
        assert_eq!(f.level, Level::AtRisk, "{name}");
        assert_eq!(
            f.message, "Remote backup is a folder on the same disk as this repo",
            "{name}"
        );
        assert_eq!(f.details, vec![url.clone()]);
        assert_eq!(f.evidence.as_deref(), Some("git remote -v"));
        assert_eq!(kinds(&report), vec![FindingKind::LocalRemote], "{name}");
    }
}

#[test]
fn remote_pointing_at_a_missing_folder_is_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("moved");
    let gone = fx.remotes.join("gone.git");
    git(&repo, &["remote", "add", "old", gone.to_str().unwrap()]);
    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::LocalRemote);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(
        f.message,
        "Remote old points to a folder that doesn't exist"
    );
    assert_eq!(
        kinds(&report),
        vec![FindingKind::LocalRemote, FindingKind::RemoteUnreachable]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn remote_on_another_filesystem_is_not_flagged() {
    use std::os::unix::fs::MetadataExt;
    let fx = Fixture::new();
    let other = std::path::Path::new("/dev/shm");
    let same_dev = |p: &Path| fs::metadata(p).map(|m| m.dev()).ok();
    if !other.is_dir() || same_dev(other) == same_dev(&fx.scan_root) {
        eprintln!("skipped: no second filesystem at /dev/shm");
        return;
    }
    let dir = tempfile::tempdir_in(other).unwrap();
    let remote = dir.path().join("elsewhere.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    let repo = fx.local_repo("elsewhere");
    git(&repo, &["remote", "add", "usb", remote.to_str().unwrap()]);
    git(&repo, &["push", "-q", "usb", "main"]);
    assert_eq!(check(&repo, RepoKind::WorkTree).findings, vec![]);
}

#[test]
fn repos_using_git_lfs_are_not_verified() {
    let fx = Fixture::new();
    let by_attributes = fx.repo("lfs-attributes");
    write(
        &by_attributes,
        ".gitattributes",
        "*.psd filter=lfs diff=lfs merge=lfs -text\n",
    );
    git(&by_attributes, &["add", ".gitattributes"]);
    git(&by_attributes, &["commit", "-q", "-m", "lfs"]);
    git(&by_attributes, &["push", "-q"]);
    let by_store = fx.repo("lfs-store");
    fs::create_dir_all(by_store.join(".git/lfs/objects")).unwrap();
    let bare = fx.scan_root.join("lfs-bare.git");
    git(
        &fx.scan_root,
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    let empty_server = fx.remotes.join("empty.git");
    git(
        &fx.remotes,
        &["init", "-q", "--bare", empty_server.to_str().unwrap()],
    );
    git(
        &bare,
        &["remote", "add", "origin", &server().url(&empty_server)],
    );
    fs::create_dir_all(bare.join("lfs/objects")).unwrap();

    for (repo, kind) in [
        (&by_attributes, RepoKind::WorkTree),
        (&by_store, RepoKind::WorkTree),
        (&bare, RepoKind::Bare),
    ] {
        let report = check(repo, kind);
        let f = finding(&report, FindingKind::Lfs);
        assert_eq!(f.level, Level::NotVerified);
        assert_eq!(
            f.message,
            "Uses Git LFS; reposafe v1 doesn't check that LFS files were pushed"
        );
        assert_eq!(f.evidence.as_deref(), Some("git lfs status"));
        assert_eq!(kinds(&report), vec![FindingKind::Lfs], "{}", repo.display());
        assert_eq!(report.verdict, Level::NotVerified);
    }
}

#[test]
fn pushes_rewritten_to_a_folder_on_the_same_disk_are_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("push-rewrite");
    let backup = fx.remotes.join("push-target.git");
    git(
        &fx.remotes,
        &["init", "-q", "--bare", backup.to_str().unwrap()],
    );
    let url = git(&repo, &["config", "remote.origin.url"])
        .trim()
        .to_string();
    let key = format!("url.{}.pushInsteadOf", backup.to_str().unwrap());
    git(&repo, &["config", &key, &url]);
    commit(&repo, "pushed-locally.txt");
    git(&repo, &["push", "-q", "origin", "main"]);
    assert!(git(&backup, &["branch", "--list", "main"]).contains("main"));

    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::LocalRemote);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(
        f.message,
        "Remote origin is a folder on the same disk as this repo"
    );
    assert_eq!(f.details, vec![backup.to_str().unwrap().to_string()]);
}

#[cfg(unix)]
#[test]
fn file_urls_with_a_host_are_still_folders_on_this_disk() {
    let fx = Fixture::new();
    let backup = fx.remotes.join("hosted.git");
    git(
        &fx.remotes,
        &["init", "-q", "--bare", backup.to_str().unwrap()],
    );
    let repo = fx.repo("hosted");
    let url = format!("file://127.0.0.1{}", backup.to_str().unwrap());
    git(&repo, &["remote", "set-url", "origin", &url]);
    git(&repo, &["push", "-q", "origin", "main"]);
    assert!(git(&backup, &["branch", "--list", "main"]).contains("main"));

    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::LocalRemote);
    assert_eq!(
        f.message,
        "Remote origin is a folder on the same disk as this repo"
    );
    assert_eq!(f.details, vec![url]);
}

#[test]
fn replace_refs_cant_hide_unpushed_commits() {
    let fx = Fixture::new();
    let repo = fx.repo("replaced");
    let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
    let private = git(&repo, &["commit-tree", tree.trim(), "-m", "private"]);
    git(&repo, &["branch", "local", private.trim()]);
    git(&repo, &["replace", "--graft", "main", "local"]);
    let main = git(&repo, &["rev-parse", "main"]);

    let report = check(&repo, RepoKind::WorkTree);
    let found = findings_of(&report, FindingKind::UnpushedCommits);
    assert_eq!(found.len(), 2, "{:#?}", report.findings);
    assert_eq!(
        found[0].message,
        "1 commit on branch local that no remote has"
    );
    assert_eq!(
        found[1].message,
        "1 replacement ref points at commits or objects no remote has"
    );
    assert_eq!(
        found[1].details,
        vec![format!("refs/replace/{}", main.trim())]
    );
    assert_eq!(
        found[1].evidence.as_deref(),
        Some("git replace --list --format=long")
    );
    assert_eq!(found[1].level, Level::AtRisk);
}

/// A bare clone of a pushed repo, with its origin and remote-tracking ref set up.
fn pushed_bare(fx: &Fixture, name: &str) -> std::path::PathBuf {
    let repo = fx.repo(&format!("{name}-src"));
    let bare = fx.scan_root.join(format!("{name}.git"));
    git(
        &fx.scan_root,
        &[
            "clone",
            "-q",
            "--bare",
            repo.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let source = server().url(&fx.remotes.join(format!("{name}-src.git")));
    git(&bare, &["remote", "set-url", "origin", &source]);
    git(&bare, &["update-ref", "refs/remotes/origin/main", "main"]);
    bare
}

#[test]
fn stashes_left_in_a_bare_repo_are_at_risk() {
    let fx = Fixture::new();
    let bare = pushed_bare(&fx, "stashed");
    let worktree = fx.remotes.join("stash-wt");
    git(
        &bare,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            worktree.to_str().unwrap(),
        ],
    );
    write(&worktree, "README.md", "one\n");
    git(&worktree, &["stash", "-q"]);
    write(&worktree, "README.md", "two\n");
    git(&worktree, &["stash", "-q"]);
    git(
        &bare,
        &["worktree", "remove", "--force", worktree.to_str().unwrap()],
    );

    let report = check(&bare, RepoKind::Bare);
    let f = finding(&report, FindingKind::Stash);
    assert_eq!(f.level, Level::AtRisk);
    assert_eq!(f.message, "2 stashes");
    assert_eq!(
        f.evidence.as_deref(),
        Some("git log -g --oneline refs/stash")
    );
    assert_eq!(kinds(&report), vec![FindingKind::Stash]);
}

#[test]
fn detached_head_of_a_reftable_bare_repo_is_found() {
    if Git::detect().unwrap().version() < GitVersion(2, 45, 0) {
        eprintln!("skipped: reftable needs Git 2.45");
        return;
    }
    let fx = Fixture::new();
    let repo = fx.repo("reftable-src");
    let bare = fx.scan_root.join("reftable.git");
    git(
        &fx.scan_root,
        &[
            "clone",
            "-q",
            "--bare",
            "--ref-format=reftable",
            repo.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let source = server().url(&fx.remotes.join("reftable-src.git"));
    git(&bare, &["remote", "set-url", "origin", &source]);
    git(&bare, &["update-ref", "refs/remotes/origin/main", "main"]);
    let tree = git(&bare, &["rev-parse", "main^{tree}"]);
    let private = git(
        &bare,
        &["commit-tree", tree.trim(), "-p", "main", "-m", "private"],
    );
    git(&bare, &["update-ref", "--no-deref", "HEAD", private.trim()]);

    let report = check(&bare, RepoKind::Bare);
    let f = finding(&report, FindingKind::DetachedHead);
    assert_eq!(f.message, "Detached HEAD has 1 commit on no branch");
    assert_eq!(kinds(&report), vec![FindingKind::DetachedHead]);
}

#[cfg(unix)]
#[test]
fn hidden_edits_to_files_with_unusual_names_are_found() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let fx = Fixture::new();
    let repo = fx.repo("odd-names");
    let mut names: Vec<&[u8]> = vec![b"a\nb", b"\"quoted\"", b"-dash"];
    // macOS file systems only take UTF-8 names.
    if cfg!(target_os = "linux") {
        names.push(b"a\xff");
    }
    for name in &names {
        fs::write(repo.join(OsStr::from_bytes(name)), "original\n").unwrap();
    }
    // Enough long names to need several hash-object batches; only the last one is edited.
    let long: Vec<String> = (0..300)
        .map(|i| format!("long/{i:03}-{}", "x".repeat(100)))
        .collect();
    for file in &long {
        write(&repo, file, "same\n");
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "odd names"]);
    git(&repo, &["push", "-q"]);
    for name in &names {
        let status = std::process::Command::new("git")
            .args(["update-index", "--assume-unchanged", "--"])
            .arg(OsStr::from_bytes(name))
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success());
        fs::write(repo.join(OsStr::from_bytes(name)), "edited\n").unwrap();
    }
    let args: Vec<&str> = ["update-index", "--assume-unchanged", "--"]
        .into_iter()
        .chain(long.iter().map(String::as_str))
        .collect();
    git(&repo, &args);
    write(&repo, &long[299], "edited\n");

    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::HiddenChanges);
    assert_eq!(f.details.len(), names.len() + 1, "{:#?}", f.details);
    assert!(f.details.contains(&long[299]), "{:#?}", f.details);
    assert_eq!(kinds(&report), vec![FindingKind::HiddenChanges]);
}

#[cfg(unix)]
#[test]
fn git_dir_whose_name_ends_in_a_space_is_found() {
    let fx = Fixture::new();
    let repo = fx.scan_root.join("separate");
    fs::create_dir_all(&repo).unwrap();
    let data = fx.remotes.join("data ");
    let flag = format!("--separate-git-dir={}", data.to_str().unwrap());
    git(&repo, &["init", "-q", &flag]);
    write(&repo, "x", "original\n");
    git(&repo, &["add", "x"]);
    git(&repo, &["commit", "-q", "-m", "x"]);
    let served = fx.remotes.join("separate.git");
    git(
        &fx.remotes,
        &["init", "-q", "--bare", served.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", &server().url(&served)]);
    git(&repo, &["push", "-q", "origin", "main"]);
    git(&repo, &["update-index", "--assume-unchanged", "x"]);
    write(&repo, "x", "edited\n");

    let report = check(&repo, RepoKind::GitFile);
    assert_eq!(kinds(&report), vec![FindingKind::HiddenChanges]);
}

#[cfg(unix)]
#[test]
fn hidden_mode_changes_deletions_and_symlink_retargets_are_found() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let fx = Fixture::new();
    let repo = fx.repo("hidden-kinds");
    write(&repo, "exec.txt", "script\n");
    write(&repo, "gone.txt", "gone\n");
    write(&repo, "skipped.txt", "skipped\n");
    // `x` holds the bytes `y`, the same bytes as the link target, so content alone can't tell.
    write(&repo, "x", "y");
    write(&repo, "y", "target\n");
    symlink("y", repo.join("s")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "kinds"]);
    git(&repo, &["push", "-q"]);
    git(
        &repo,
        &[
            "update-index",
            "--assume-unchanged",
            "exec.txt",
            "gone.txt",
            "s",
        ],
    );
    git(&repo, &["update-index", "--skip-worktree", "skipped.txt"]);

    fs::set_permissions(repo.join("exec.txt"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(repo.join("gone.txt")).unwrap();
    fs::remove_file(repo.join("skipped.txt")).unwrap();
    fs::remove_file(repo.join("s")).unwrap();
    symlink("x", repo.join("s")).unwrap();

    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::HiddenChanges);
    assert_eq!(f.details, vec!["exec.txt", "gone.txt", "s", "skipped.txt"]);
    assert_eq!(kinds(&report), vec![FindingKind::HiddenChanges]);
}

#[test]
fn lfs_rule_after_a_line_that_isnt_utf8_is_found() {
    let fx = Fixture::new();
    let repo = fx.repo("lfs-bytes");
    fs::write(repo.join(".gitattributes"), b"# \xff\n*.dat filter=lfs\n").unwrap();
    git(&repo, &["add", ".gitattributes"]);
    git(&repo, &["commit", "-q", "-m", "attributes"]);
    git(&repo, &["push", "-q"]);
    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(kinds(&report), vec![FindingKind::Lfs]);
}

#[test]
fn a_file_where_a_hidden_gitlink_was_is_a_change() {
    let fx = Fixture::new();
    let other = fx.repo("gitlink-target");
    let repo = fx.repo("gitlink");
    let oid = git(&other, &["rev-parse", "HEAD"]);
    let info = format!("160000,{},sub", oid.trim());
    git(&repo, &["update-index", "--add", "--cacheinfo", &info]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    git(&repo, &["push", "-q"]);
    git(&repo, &["update-index", "--assume-unchanged", "sub"]);
    write(&repo, "sub", "private\n");

    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        finding(&report, FindingKind::HiddenChanges).details,
        vec!["sub"]
    );
}

#[cfg(unix)]
#[test]
fn hidden_loss_of_the_owner_execute_bit_is_a_change() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();
    let repo = fx.repo("owner-exec");
    write(&repo, "x", "script\n");
    fs::set_permissions(repo.join("x"), fs::Permissions::from_mode(0o755)).unwrap();
    git(&repo, &["add", "x"]);
    git(&repo, &["commit", "-q", "-m", "x"]);
    git(&repo, &["push", "-q"]);
    git(&repo, &["update-index", "--assume-unchanged", "x"]);
    fs::set_permissions(repo.join("x"), fs::Permissions::from_mode(0o655)).unwrap();

    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        finding(&report, FindingKind::HiddenChanges).details,
        vec!["x"]
    );
}

#[cfg(unix)]
#[test]
fn hidden_symlink_retarget_is_found_when_core_symlinks_is_false() {
    let fx = Fixture::new();
    let repo = fx.repo("symlinks-off");
    write(&repo, "x", "y");
    write(&repo, "y", "target\n");
    std::os::unix::fs::symlink("y", repo.join("s")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "s"]);
    git(&repo, &["push", "-q"]);
    git(&repo, &["config", "core.symlinks", "false"]);
    git(&repo, &["update-index", "--assume-unchanged", "s"]);
    fs::remove_file(repo.join("s")).unwrap();
    std::os::unix::fs::symlink("x", repo.join("s")).unwrap();

    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        finding(&report, FindingKind::HiddenChanges).details,
        vec!["s"]
    );
}

#[test]
fn the_first_of_equally_long_push_rewrites_wins_as_in_git() {
    let fx = Fixture::new();
    let repo = fx.repo("tie");
    let backup = fx.remotes.join("tie-target.git");
    git(
        &fx.remotes,
        &["init", "-q", "--bare", backup.to_str().unwrap()],
    );
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/repo",
        ],
    );
    let local = format!("{}/", fx.remotes.to_str().unwrap());
    git(
        &repo,
        &[
            "config",
            &format!("url.{local}.pushInsteadOf"),
            "https://example.invalid/",
        ],
    );
    git(
        &repo,
        &[
            "config",
            "url.https://other.invalid/.pushInsteadOf",
            "https://example.invalid/",
        ],
    );
    let pushes = git(&repo, &["remote", "get-url", "--push", "--all", "origin"]);
    assert_eq!(pushes.trim(), format!("{local}repo"));

    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::LocalRemote);
    assert_eq!(f.details, vec![format!("{local}repo")]);
}

#[test]
fn legacy_grafts_cant_hide_unpushed_commits() {
    let fx = Fixture::new();
    let repo = fx.repo("grafted");
    let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
    let private = git(&repo, &["commit-tree", tree.trim(), "-m", "private"]);
    git(&repo, &["branch", "local", private.trim()]);
    let main = git(&repo, &["rev-parse", "main"]);
    write(
        &repo,
        ".git/info/grafts",
        &format!("{} {}\n", main.trim(), private.trim()),
    );

    let report = check(&repo, RepoKind::WorkTree);
    let found = findings_of(&report, FindingKind::UnpushedCommits);
    assert_eq!(found.len(), 2, "{:#?}", report.findings);
    assert_eq!(
        found[0].message,
        "1 commit on branch local that no remote has"
    );
    assert_eq!(
        found[1].message,
        "A legacy info/grafts file rewrites history here; git push doesn't send it"
    );
    assert_eq!(found[1].level, Level::AtRisk);
}

#[test]
fn work_left_by_a_deleted_worktree_is_at_risk() {
    let fx = Fixture::new();
    let repo = fx.repo("dropped");
    let committed = fx.remotes.join("drop");
    let staged = fx.remotes.join("drop-staged");
    for wt in [&committed, &staged] {
        git(
            &repo,
            &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
        );
    }
    write(&committed, "README.md", "private\n");
    git(&committed, &["commit", "-q", "-am", "private"]);
    write(&staged, "new.txt", "staged\n");
    git(&staged, &["add", "new.txt"]);
    fs::remove_dir_all(&committed).unwrap();
    fs::remove_dir_all(&staged).unwrap();

    let report = check(&repo, RepoKind::WorkTree);
    let head = finding(&report, FindingKind::DetachedHead);
    assert_eq!(head.level, Level::AtRisk);
    assert_eq!(
        head.message,
        "Unlinked worktree drop has 1 commit on no branch"
    );
    let index = finding(&report, FindingKind::Staged);
    assert_eq!(
        index.message,
        "Unlinked worktree drop-staged has staged changes in its index"
    );
    assert_eq!(
        kinds(&report),
        vec![FindingKind::Staged, FindingKind::DetachedHead]
    );
}

#[test]
fn push_rewrites_from_included_config_are_resolved_by_git() {
    let fx = Fixture::new();
    let repo = fx.repo("included-rules");
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/repo",
        ],
    );
    let target = fx.remotes.join("repo");
    git(
        &fx.remotes,
        &["init", "-q", "--bare", target.to_str().unwrap()],
    );
    let local = format!("{}/", fx.remotes.to_str().unwrap().replace('\\', "/"));
    let rule = format!("url.{local}.pushInsteadOf");
    git(&repo, &["config", &rule, "https://unrelated.invalid/"]);
    git(
        &repo,
        &[
            "config",
            "url.https://other.invalid/.pushInsteadOf",
            "https://example.invalid/",
        ],
    );
    let rules = fx.remotes.join("rules");
    git(
        &repo,
        &[
            "config",
            "--file",
            rules.to_str().unwrap(),
            &rule,
            "https://example.invalid/",
        ],
    );
    git(&repo, &["config", "include.path", rules.to_str().unwrap()]);
    let pushes = git(&repo, &["remote", "get-url", "--push", "--all", "origin"]);
    assert_eq!(pushes.trim(), format!("{local}repo"));

    let report = check(&repo, RepoKind::WorkTree);
    let f = finding(&report, FindingKind::LocalRemote);
    assert_eq!(
        f.message,
        "Remote origin is a folder on the same disk as this repo"
    );
    assert_eq!(f.details, vec![format!("{local}repo")]);
}

/// A pushed repo with a detached worktree at `remotes/<name>` that made one private commit,
/// whose folder was then deleted outside Git.
fn repo_with_deleted_worktree(
    fx: &Fixture,
    name: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let repo = fx.repo(name);
    let worktree = fx.remotes.join(format!("{name}-drop"));
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            worktree.to_str().unwrap(),
        ],
    );
    write(&worktree, "README.md", "private\n");
    git(&worktree, &["commit", "-q", "-am", "private"]);
    fs::remove_dir_all(&worktree).unwrap();
    (repo, worktree)
}

#[test]
fn a_new_repo_in_a_deleted_worktrees_folder_doesnt_hide_its_commits() {
    let fx = Fixture::new();
    let (repo, worktree) = repo_with_deleted_worktree(&fx, "recloned");
    git(
        &fx.remotes,
        &[
            "clone",
            "-q",
            repo.to_str().unwrap(),
            worktree.to_str().unwrap(),
        ],
    );

    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        finding(&report, FindingKind::DetachedHead).message,
        "Unlinked worktree recloned-drop has 1 commit on no branch"
    );
}

#[test]
fn a_worktree_entry_without_its_gitdir_file_is_still_checked() {
    let fx = Fixture::new();
    let (repo, _) = repo_with_deleted_worktree(&fx, "no-gitdir");
    fs::remove_file(repo.join(".git/worktrees/no-gitdir-drop/gitdir")).unwrap();

    let report = check(&repo, RepoKind::WorkTree);
    assert_eq!(
        finding(&report, FindingKind::DetachedHead).message,
        "Unlinked worktree no-gitdir-drop has 1 commit on no branch"
    );
}

#[test]
fn files_in_a_gitlink_folder_without_a_repo_are_at_risk() {
    let fx = Fixture::new();
    let other = fx.repo("gitlink-source");
    let oid = git(&other, &["rev-parse", "HEAD"]);
    let info = format!("160000,{},sub", oid.trim());
    for (name, hide) in [("gitlink-plain", false), ("gitlink-hidden", true)] {
        let repo = fx.repo(name);
        git(&repo, &["update-index", "--add", "--cacheinfo", &info]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        git(&repo, &["push", "-q"]);
        if hide {
            git(&repo, &["update-index", "--assume-unchanged", "sub"]);
        }
        write(&repo, "sub/draft", "private\n");

        let report = check(&repo, RepoKind::WorkTree);
        let f = finding(&report, FindingKind::Untracked);
        assert_eq!(f.level, Level::AtRisk, "{name}");
        assert_eq!(
            f.message, "1 submodule folder holds files outside any repo",
            "{name}"
        );
        assert_eq!(f.details, vec!["sub"], "{name}");
        assert_eq!(kinds(&report), vec![FindingKind::Untracked], "{name}");
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_worktrees_folder_is_at_risk() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();
    let (repo, _) = repo_with_deleted_worktree(&fx, "locked");
    let worktrees = repo.join(".git/worktrees");
    fs::set_permissions(&worktrees, fs::Permissions::from_mode(0o111)).unwrap();
    let readable = fs::read_dir(&worktrees).is_ok();
    let report = (!readable).then(|| check(&repo, RepoKind::WorkTree));
    fs::set_permissions(&worktrees, fs::Permissions::from_mode(0o755)).unwrap();
    let Some(report) = report else {
        eprintln!("skipped: running as a user who can read any folder");
        return;
    };
    let f = finding(&report, FindingKind::Unreadable);
    assert_eq!(f.level, Level::AtRisk);
    assert!(
        f.message.starts_with("Couldn't read linked worktree entry"),
        "{}",
        f.message
    );
}
