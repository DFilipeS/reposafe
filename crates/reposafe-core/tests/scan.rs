use std::path::{Path, PathBuf};

use reposafe_core::fixture::{Fixture, git, server, write};
use reposafe_core::{
    FindingKind, Git, RepoKind, RepoReport, ScanEvent, ScanOptions, WalkOptions, scan,
};

fn scan_all(roots: &[PathBuf]) -> Vec<RepoReport> {
    let options = ScanOptions {
        roots: roots.to_vec(),
        ..ScanOptions::default()
    };
    let mut reports: Vec<RepoReport> = scan(Git::detect().unwrap(), options)
        .into_iter()
        .filter_map(|event| match event {
            ScanEvent::Checked(report) => Some(report),
            _ => None,
        })
        .collect();
    reports.sort_by(|a, b| a.path.cmp(&b.path));
    reports
}

fn summary(reports: &[RepoReport]) -> Vec<(PathBuf, RepoKind, Vec<FindingKind>)> {
    reports
        .iter()
        .map(|r| {
            let kinds = r.findings.iter().map(|f| f.kind).collect();
            (r.path.clone(), r.kind, kinds)
        })
        .collect()
}

fn add_worktree(repo: &Path, worktree: &Path, branch: &str) {
    git(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            worktree.to_str().unwrap(),
        ],
    );
}

#[test]
fn linked_worktree_outside_the_roots_is_scanned_once() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let outside = fx.scan_root.parent().unwrap().join("elsewhere/app-feature");
    add_worktree(&repo, &outside, "feature");
    write(&outside, "draft.txt", "unsaved idea\n");
    let inside = fx.scan_root.join("app-fix");
    add_worktree(&repo, &inside, "fix");

    assert_eq!(
        summary(&scan_all(std::slice::from_ref(&fx.scan_root))),
        vec![
            (outside, RepoKind::GitFile, vec![FindingKind::Untracked]),
            (repo, RepoKind::WorkTree, vec![]),
            (inside, RepoKind::GitFile, vec![]),
        ]
    );
}

#[test]
fn main_repo_of_a_linked_worktree_is_scanned_and_reports_branches_once() {
    let fx = Fixture::new();
    let main = fx.remotes.join("main-checkout");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q"]);
    write(&main, "a.txt", "a");
    git(&main, &["add", "a.txt"]);
    git(&main, &["commit", "-q", "-m", "a"]);
    let empty_server = fx.remotes.join("m.git");
    git(
        &fx.remotes,
        &["init", "-q", "--bare", empty_server.to_str().unwrap()],
    );
    git(
        &main,
        &["remote", "add", "origin", &server().url(&empty_server)],
    );
    let worktree = fx.scan_root.join("wt");
    add_worktree(&main, &worktree, "feature");

    let reports = scan_all(std::slice::from_ref(&fx.scan_root));
    assert_eq!(
        summary(&reports),
        vec![
            (
                main,
                RepoKind::WorkTree,
                vec![FindingKind::UnpushedCommits, FindingKind::UnpushedCommits]
            ),
            (worktree, RepoKind::GitFile, vec![]),
        ]
    );
    let branches: Vec<&str> = reports[0]
        .findings
        .iter()
        .map(|f| f.details[0].as_str())
        .collect();
    assert_eq!(branches, vec!["feature", "main"]);
}

#[test]
fn repos_inside_a_linked_worktree_outside_the_roots_are_scanned() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let outside = fx.scan_root.parent().unwrap().join("elsewhere/wt");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            outside.to_str().unwrap(),
        ],
    );
    let sub = outside.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q"]);
    git(&sub, &["commit", "-q", "--allow-empty", "-m", "private"]);

    assert_eq!(
        summary(&scan_all(std::slice::from_ref(&fx.scan_root))),
        vec![
            (outside, RepoKind::GitFile, vec![]),
            (sub, RepoKind::WorkTree, vec![FindingKind::NoRemote]),
            (repo, RepoKind::WorkTree, vec![]),
        ]
    );
}

#[cfg(unix)]
#[test]
fn worktree_whose_path_has_a_newline_is_scanned() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let worktree = fx.scan_root.parent().unwrap().join("w\nt");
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
    write(&worktree, "README.md", "edit\n");
    assert_eq!(
        summary(&scan_all(std::slice::from_ref(&fx.scan_root))),
        vec![
            (repo, RepoKind::WorkTree, vec![]),
            (worktree, RepoKind::GitFile, vec![FindingKind::Unstaged]),
        ]
    );
}

#[cfg(unix)]
#[test]
fn worktrees_git_before_2_36_cant_list_safely_are_reported() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let worktree = fx.scan_root.parent().unwrap().join("w\nt");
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
    let git = Git::detect()
        .unwrap()
        .assume_version(reposafe_core::GitVersion(2, 35, 0));
    let options = ScanOptions {
        roots: vec![fx.scan_root.clone()],
        ..ScanOptions::default()
    };
    let reports: Vec<RepoReport> = scan(git, options)
        .into_iter()
        .filter_map(|event| match event {
            ScanEvent::Checked(report) => Some(report),
            _ => None,
        })
        .collect();
    assert_eq!(reports.len(), 1);
    let finding = &reports[0].findings[0];
    assert_eq!(finding.kind, FindingKind::Unreadable);
    assert!(
        finding
            .message
            .starts_with("Couldn't list this repo's linked worktrees"),
        "{}",
        finding.message
    );
    assert_eq!(reports[0].verdict, reposafe_core::Level::AtRisk);
}

#[test]
fn repos_inside_skip_listed_folders_are_scanned_whether_or_not_ignored() {
    let fx = Fixture::new();
    let open = fx.repo("open");
    let ignored = fx.repo("ignored");
    write(&ignored, ".gitignore", "target/\nnode_modules/\n");
    git(&ignored, &["add", ".gitignore"]);
    git(&ignored, &["commit", "-q", "-m", "ignore"]);
    git(&ignored, &["push", "-q"]);
    let mut private = Vec::new();
    for parent in [&open, &ignored] {
        for rel in ["target/sub", "node_modules/pkg/deep"] {
            let sub = rel.split('/').fold(parent.clone(), |p, c| p.join(c));
            std::fs::create_dir_all(&sub).unwrap();
            git(&sub, &["init", "-q"]);
            git(&sub, &["commit", "-q", "--allow-empty", "-m", "private"]);
            private.push(sub);
        }
    }

    let reports = scan_all(std::slice::from_ref(&fx.scan_root));
    let found = summary(&reports);
    for sub in &private {
        assert!(
            found.contains(&(sub.clone(), RepoKind::WorkTree, vec![FindingKind::NoRemote])),
            "{} missing from {found:#?}",
            sub.display()
        );
    }
    assert_eq!(found.len(), 6, "{found:#?}");
}

#[test]
fn a_skipped_folder_is_reported_and_a_repo_inside_one_counts_as_untracked_work() {
    let fx = Fixture::new();
    let app = fx.repo("app");
    fx.repo("app/Dropbox/notes");
    let options = ScanOptions {
        roots: vec![fx.scan_root.clone()],
        walk: WalkOptions {
            skip_names: vec!["Dropbox".into()],
            ..WalkOptions::default()
        },
        ..ScanOptions::default()
    };
    let mut reports = Vec::new();
    let mut skipped = Vec::new();
    for event in scan(Git::detect().unwrap(), options) {
        match event {
            ScanEvent::Checked(report) => reports.push(report),
            ScanEvent::Skipped(path) => skipped.push(path),
            _ => {}
        }
    }
    assert_eq!(skipped, [app.join("Dropbox")]);
    assert_eq!(
        summary(&reports),
        [(app, RepoKind::WorkTree, vec![FindingKind::Untracked])]
    );
    assert_eq!(reports[0].findings[0].details, ["Dropbox/notes/"]);
}

/// A filesystem mounted at a folder for the life of the value, so a test can put a repo on
/// another filesystem inside a working tree. Needs `sudo` without a password, as on CI's Linux
/// runners.
#[cfg(target_os = "linux")]
struct TmpfsMount(PathBuf);

#[cfg(target_os = "linux")]
impl TmpfsMount {
    fn new(dir: &Path) -> Option<Self> {
        Self::mount(&["-t", "tmpfs", "-o", "mode=1777", "tmpfs"], dir)
    }

    /// Mounts `source` at `dir` too, so `dir` is on `source`'s filesystem.
    fn bind(source: &Path, dir: &Path) -> Option<Self> {
        Self::mount(&["--bind", source.to_str().unwrap()], dir)
    }

    fn mount(args: &[&str], dir: &Path) -> Option<Self> {
        std::fs::create_dir_all(dir).unwrap();
        let mounted = std::process::Command::new("sudo")
            .args(["-n", "mount"])
            .args(args)
            .arg(dir)
            .status()
            .is_ok_and(|s| s.success());
        mounted.then(|| Self(dir.to_path_buf()))
    }
}

#[cfg(target_os = "linux")]
impl Drop for TmpfsMount {
    fn drop(&mut self) {
        let _ = std::process::Command::new("sudo")
            .args(["-n", "umount", "-l"])
            .arg(&self.0)
            .status();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn nested_repo_on_another_filesystem_stays_in_the_parents_untracked_files() {
    let fx = Fixture::new();
    let app = fx.repo("app");
    let Some(_mount) = TmpfsMount::new(&app.join("mnt")) else {
        eprintln!("skipped: can't mount a tmpfs without a password");
        return;
    };
    let sub = app.join("mnt/sub");
    std::fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q"]);
    git(&sub, &["commit", "-q", "--allow-empty", "-m", "private"]);

    let reports = scan_all(std::slice::from_ref(&fx.scan_root));
    assert_eq!(
        summary(&reports),
        vec![(
            app.clone(),
            RepoKind::WorkTree,
            vec![FindingKind::Untracked]
        )]
    );
    assert_eq!(reports[0].findings[0].details, vec!["mnt/sub/"]);

    let options = ScanOptions {
        roots: vec![fx.scan_root.clone()],
        walk: reposafe_core::WalkOptions {
            cross_filesystems: true,
            ..Default::default()
        },
        ..ScanOptions::default()
    };
    let mut crossing: Vec<RepoReport> = scan(Git::detect().unwrap(), options)
        .into_iter()
        .filter_map(|event| match event {
            ScanEvent::Checked(report) => Some(report),
            _ => None,
        })
        .collect();
    crossing.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(
        summary(&crossing),
        vec![
            (app, RepoKind::WorkTree, vec![]),
            (sub, RepoKind::WorkTree, vec![FindingKind::NoRemote]),
        ]
    );
}

#[test]
fn repos_inside_a_worktree_inside_a_bare_repo_are_scanned() {
    let fx = Fixture::new();
    let source = fx.repo("source");
    let bare = fx.scan_root.join("app.git");
    git(
        &fx.scan_root,
        &[
            "clone",
            "-q",
            "--bare",
            source.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    std::fs::remove_dir_all(&source).unwrap();
    let served = server().url(&fx.remotes.join("source.git"));
    git(&bare, &["remote", "set-url", "origin", &served]);
    git(&bare, &["update-ref", "refs/remotes/origin/main", "main"]);
    git(&bare, &["worktree", "add", "-q", "--detach", "./wt"]);
    let worktree = bare.join("wt");
    let sub = worktree.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q"]);
    git(&sub, &["commit", "-q", "--allow-empty", "-m", "private"]);

    assert_eq!(
        summary(&scan_all(std::slice::from_ref(&fx.scan_root))),
        vec![
            (bare, RepoKind::Bare, vec![]),
            (worktree, RepoKind::GitFile, vec![]),
            (sub, RepoKind::WorkTree, vec![FindingKind::NoRemote]),
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn nested_repo_reached_through_another_filesystem_stays_in_the_parents_untracked_files() {
    let fx = Fixture::new();
    let app = fx.repo("app");
    let Some(_tmpfs) = TmpfsMount::new(&app.join("mnt")) else {
        eprintln!("skipped: can't mount a tmpfs without a password");
        return;
    };
    // Back on the parent's filesystem, but only through the tmpfs.
    let back = fx.remotes.join("back");
    std::fs::create_dir_all(&back).unwrap();
    let returned = app.join("mnt/returned");
    let Some(_bind) = TmpfsMount::bind(&back, &returned) else {
        eprintln!("skipped: can't bind-mount without a password");
        return;
    };
    git(&returned, &["init", "-q"]);
    git(
        &returned,
        &["commit", "-q", "--allow-empty", "-m", "private"],
    );

    let reports = scan_all(std::slice::from_ref(&fx.scan_root));
    assert_eq!(
        summary(&reports),
        vec![(app, RepoKind::WorkTree, vec![FindingKind::Untracked])]
    );
    assert_eq!(reports[0].findings[0].details, vec!["mnt/returned/"]);
}

#[cfg(unix)]
/// An `app` repo with a pushed submodule at `sub`, checked out from the pushed repo `lib`.
fn app_with_submodule(fx: &Fixture) -> PathBuf {
    let lib = fx.repo("lib");
    let app = fx.repo("app");
    git(
        &app,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            lib.to_str().unwrap(),
            "sub",
        ],
    );
    git(&app, &["commit", "-q", "-m", "sub"]);
    git(&app, &["push", "-q"]);
    app
}

#[cfg(unix)]
fn scan_one(root: &Path) -> Vec<RepoReport> {
    scan_all(&[root.to_path_buf()])
}

#[cfg(target_os = "linux")]
#[test]
fn submodule_checkout_on_another_filesystem_keeps_its_changes_on_the_parent() {
    let fx = Fixture::new();
    let app = app_with_submodule(&fx);
    let sub = app.join("sub");
    let saved = fx.remotes.join("sub-saved");
    std::fs::rename(&sub, &saved).unwrap();
    let Some(_mount) = TmpfsMount::new(&sub) else {
        eprintln!("skipped: can't mount a tmpfs without a password");
        return;
    };
    let copied = std::process::Command::new("cp")
        .arg("-R")
        .arg(saved.join("."))
        .arg(&sub)
        .status()
        .unwrap();
    assert!(copied.success());
    write(&sub, "draft", "private\n");

    let reports = scan_one(&app);
    assert_eq!(
        summary(&reports),
        vec![(app, RepoKind::WorkTree, vec![FindingKind::Unstaged])]
    );
    assert_eq!(reports[0].findings[0].details, vec!["sub"]);
}

#[cfg(unix)]
#[test]
fn repos_whose_git_marker_is_a_symlink_keep_their_work_on_the_parent() {
    let fx = Fixture::new();
    let app = app_with_submodule(&fx);
    let sub = app.join("sub");
    std::fs::rename(sub.join(".git"), fx.remotes.join("metadata")).unwrap();
    std::os::unix::fs::symlink(fx.remotes.join("metadata"), sub.join(".git")).unwrap();
    write(&sub, "draft", "private\n");
    let inner = app.join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    git(&inner, &["init", "-q"]);
    git(&inner, &["commit", "-q", "--allow-empty", "-m", "private"]);
    std::fs::rename(inner.join(".git"), fx.remotes.join("inner-metadata")).unwrap();
    std::os::unix::fs::symlink(fx.remotes.join("inner-metadata"), inner.join(".git")).unwrap();

    let reports = scan_one(&app);
    assert_eq!(
        summary(&reports),
        vec![(
            app,
            RepoKind::WorkTree,
            vec![FindingKind::Unstaged, FindingKind::Untracked]
        )]
    );
    assert_eq!(reports[0].findings[0].details, vec!["sub"]);
    assert_eq!(reports[0].findings[1].details, vec!["inner/"]);
}

#[test]
fn nested_repo_in_an_ignored_folder_is_scanned_on_its_own() {
    let fx = Fixture::new();
    let outer = fx.repo("outer");
    write(&outer, ".gitignore", "vendor/\n");
    git(&outer, &["add", ".gitignore"]);
    git(&outer, &["commit", "-q", "-m", "ignore"]);
    git(&outer, &["push", "-q"]);
    let inner = fx.repo("outer/vendor/lib");
    write(&inner, "wip.txt", "unsaved\n");

    assert_eq!(
        summary(&scan_all(std::slice::from_ref(&fx.scan_root))),
        vec![
            (outer, RepoKind::WorkTree, vec![]),
            (inner, RepoKind::WorkTree, vec![FindingKind::Untracked]),
        ]
    );
}

#[test]
fn dropping_the_events_stops_the_scan() {
    let fx = Fixture::new();
    for i in 0..30 {
        fx.local_repo(&format!("r{i:02}"));
    }
    let git = Git::detect().unwrap();
    let full = {
        let git = git.clone();
        let before = git.calls();
        let options = ScanOptions {
            roots: vec![fx.scan_root.clone()],
            workers: 1,
            ..ScanOptions::default()
        };
        let checked = scan(git.clone(), options)
            .into_iter()
            .filter(|e| matches!(e, ScanEvent::Checked(_)))
            .count();
        assert_eq!(checked, 30);
        git.calls() - before
    };

    let before = git.calls();
    let options = ScanOptions {
        roots: vec![fx.scan_root.clone()],
        workers: 1,
        ..ScanOptions::default()
    };
    let events = scan(git.clone(), options);
    assert!(matches!(events.recv(), Ok(ScanEvent::Found(_))));
    drop(events);
    std::thread::sleep(std::time::Duration::from_secs(2));
    let after_cancel = git.calls() - before;
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(git.calls() - before, after_cancel, "the scan kept going");
    assert!(
        after_cancel * 4 < full,
        "a cancelled scan made {after_cancel} git calls, a full one {full}"
    );
}

#[test]
fn checking_one_repo_reports_a_worktree_list_it_cant_trust_like_a_scan() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    git(
        &repo,
        &["worktree", "add", "-q", "--lock", "--detach", "../linked"],
    );
    let moved = fx.remotes.join("moved");
    std::fs::rename(fx.scan_root.join("linked"), &moved).unwrap();

    let scanned = scan_all(std::slice::from_ref(&repo));
    let git_ = Git::detect().unwrap();
    let network = reposafe_core::Network::new(git_.clone(), Default::default());
    let location = reposafe_core::RepoLocation {
        path: repo.clone(),
        kind: RepoKind::WorkTree,
    };
    let checked = reposafe_core::check_repo_with(&git_, &network, location, &Default::default());
    assert_eq!(
        summary(std::slice::from_ref(&checked)),
        summary(&scanned),
        "checking the repo alone must judge it as the scan did"
    );
    assert!(
        checked
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::Unreadable),
        "{checked:?}"
    );
}

#[test]
fn checking_one_repo_returns_its_worktrees() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    add_worktree(&repo, &fx.scan_root.join("app-fix"), "fix");
    let git_ = Git::detect().unwrap();
    let network = reposafe_core::Network::new(git_.clone(), Default::default());
    let location = reposafe_core::RepoLocation {
        path: repo.clone(),
        kind: RepoKind::WorkTree,
    };
    let (report, related) =
        reposafe_core::check_repo_and_worktrees(&git_, &network, location, &Default::default());
    let fix = std::fs::canonicalize(fx.scan_root.join("app-fix")).unwrap();
    let fix = dunce::simplified(&fix).to_path_buf();
    assert_eq!(
        related.iter().map(|r| r.path.clone()).collect::<Vec<_>>(),
        std::slice::from_ref(&fix)
    );
    assert_eq!(report.worktrees, [fix]);
}

#[test]
fn a_cancelled_scan_ends_its_running_server_calls() {
    use reposafe_core::fixture::{Hang, within};
    let hang = Hang::new();
    let fx = Fixture::new();
    let repo = fx.repo("app");
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("{}app.git", hang.base),
        ],
    );
    let cancel = reposafe_core::Cancel::new();
    let git_ = Git::detect().unwrap().with_cancel(cancel.clone());
    let mut options = ScanOptions {
        roots: vec![fx.scan_root.clone()],
        ..ScanOptions::default()
    };
    options.network.timeout = std::time::Duration::from_secs(120);
    let events = scan(git_, options);
    within(std::time::Duration::from_secs(60), move || {
        while hang.open_now() == 0 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        cancel.cancel();
        let start = std::time::Instant::now();
        let left: Vec<_> = events.iter().collect();
        assert!(
            !left.iter().any(|e| matches!(e, ScanEvent::Checked(_))),
            "a cancelled check was reported as checked"
        );
        while hang.open_now() > 0 {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(10),
                "ls-remote kept running after the cancel"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
}

#[test]
fn cancel_ends_a_git_call_that_is_reading_its_input() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let cancel = reposafe_core::Cancel::new();
    let git_ = Git::detect().unwrap().with_cancel(cancel.clone());
    let input = "HEAD\n".repeat(500_000);
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        cancel.cancel();
    });
    let start = std::time::Instant::now();
    let result = git_.run_with_input(&repo, ["cat-file", "--batch-check"], input.as_bytes());
    canceller.join().unwrap();
    assert!(
        matches!(result, Err(reposafe_core::GitError::Cancelled { .. })),
        "{:?} after {:?}",
        result.map(|out| out.len()),
        start.elapsed()
    );
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}
