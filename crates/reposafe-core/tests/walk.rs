use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use reposafe_core::fixture::{Fixture, git};
use reposafe_core::walk::walk;
use reposafe_core::{RepoKind, WalkOptions};

fn found(roots: &[PathBuf]) -> Vec<(PathBuf, RepoKind)> {
    let repos = Mutex::new(Vec::new());
    walk(
        roots,
        &WalkOptions::default(),
        |loc| repos.lock().unwrap().push((loc.path, loc.kind)),
        |err| panic!("walk error: {err:?}"),
    );
    let mut repos = repos.into_inner().unwrap();
    repos.sort();
    repos
}

#[test]
fn finds_nested_repos_inside_working_trees() {
    let fx = Fixture::new();
    let outer = fx.repo("outer");
    let inner = fx.repo("outer/libs/inner");
    let deeper = fx.repo("outer/libs/inner/vendor/deeper");
    let sibling = fx.repo("sibling");
    assert_eq!(
        found(std::slice::from_ref(&fx.scan_root)),
        vec![
            (outer, RepoKind::WorkTree),
            (inner, RepoKind::WorkTree),
            (deeper, RepoKind::WorkTree),
            (sibling, RepoKind::WorkTree),
        ]
    );
}

#[test]
fn finds_bare_repos_but_not_git_internals() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let bare = fx.scan_root.join("mirror.git");
    git(
        &fx.scan_root,
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    assert_eq!(
        found(std::slice::from_ref(&fx.scan_root)),
        vec![(repo, RepoKind::WorkTree), (bare, RepoKind::Bare)]
    );
}

#[test]
fn finds_linked_worktrees_by_their_git_file() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let worktree = fx.scan_root.join("app-feature");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            worktree.to_str().unwrap(),
        ],
    );
    assert!(worktree.join(".git").is_file());
    assert_eq!(
        found(std::slice::from_ref(&fx.scan_root)),
        vec![(repo, RepoKind::WorkTree), (worktree, RepoKind::GitFile)]
    );
}

#[test]
fn finds_submodules_but_not_the_repos_inside_git_modules() {
    let fx = Fixture::new();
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
            "vendor/lib",
        ],
    );
    assert!(app.join(".git/modules/vendor/lib/HEAD").is_file());
    assert_eq!(
        found(std::slice::from_ref(&fx.scan_root)),
        vec![
            (app.clone(), RepoKind::WorkTree),
            (app.join("vendor/lib"), RepoKind::GitFile),
            (lib, RepoKind::WorkTree),
        ]
    );
}

#[test]
fn skip_listed_folders_are_searched_only_for_git_entries() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    let dep = fx.repo("app/node_modules/dep");
    let thing = fx.repo("app/target/debug/build/thing");
    let pkg = fx.repo("app/.venv/src/pkg");
    // Something shaped like a bare repo inside an artifact folder isn't tested for.
    let lookalike = repo.join("target/cache");
    for dir in ["objects", "refs"] {
        fs::create_dir_all(lookalike.join(dir)).unwrap();
    }
    fs::write(lookalike.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    assert_eq!(
        found(std::slice::from_ref(&fx.scan_root)),
        vec![
            (repo, RepoKind::WorkTree),
            (pkg, RepoKind::WorkTree),
            (dep, RepoKind::WorkTree),
            (thing, RepoKind::WorkTree),
        ]
    );
}

#[test]
fn repos_named_like_skipped_folders_are_still_scanned() {
    let fx = Fixture::new();
    let target = fx.repo("target");
    let node_modules = fx.repo("node_modules");
    let myproj = fx.repo("myproj");
    let bare = fx.scan_root.join(".venv");
    git(
        &fx.scan_root,
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    let thing = fx.repo("myproj/target/debug/build/thing");
    assert_eq!(
        found(std::slice::from_ref(&fx.scan_root)),
        vec![
            (bare, RepoKind::Bare),
            (myproj, RepoKind::WorkTree),
            (thing, RepoKind::WorkTree),
            (node_modules, RepoKind::WorkTree),
            (target, RepoKind::WorkTree),
        ]
    );
}

#[test]
fn a_root_named_like_a_skipped_folder_is_still_scanned() {
    let fx = Fixture::new();
    let repo = fx.repo("target");
    assert_eq!(
        found(std::slice::from_ref(&repo)),
        vec![(repo, RepoKind::WorkTree)]
    );
}

#[test]
fn skip_entries_ignore_the_folder_and_everything_in_it() {
    let fx = Fixture::new();
    let plain = fx.repo("plain");
    fx.repo("Dropbox/notes");
    fx.repo("work/Dropbox");
    fx.repo("node_modules/dep");
    let bare = fx.scan_root.join("Dropbox/mirror.git");
    git(
        &fx.scan_root,
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    let options = WalkOptions {
        skip_names: ["Dropbox", "node_modules"].map(Into::into).to_vec(),
        ..WalkOptions::default()
    };
    let repos = Mutex::new(Vec::new());
    let skipped = Mutex::new(Vec::new());
    reposafe_core::walk::walk_until(
        std::slice::from_ref(&fx.scan_root),
        &options,
        || false,
        |loc| repos.lock().unwrap().push(loc.path),
        |path| skipped.lock().unwrap().push(path),
        |err| panic!("walk error: {err:?}"),
    );
    assert_eq!(repos.into_inner().unwrap(), [plain]);
    let mut skipped = skipped.into_inner().unwrap();
    skipped.sort();
    assert_eq!(
        skipped,
        ["Dropbox", "node_modules", "work/Dropbox"].map(|p| fx.scan_root.join(p))
    );

    // A root is scanned even when its own name is on the list.
    let root = fx.scan_root.join("Dropbox");
    let repos = Mutex::new(Vec::new());
    walk(
        std::slice::from_ref(&root),
        &options,
        |loc| repos.lock().unwrap().push(loc.path),
        |err| panic!("walk error: {err:?}"),
    );
    let mut repos = repos.into_inner().unwrap();
    repos.sort();
    assert_eq!(repos, [bare, root.join("notes")]);
}

#[test]
fn overlapping_roots_report_each_repo_once() {
    let fx = Fixture::new();
    let repo = fx.repo("app");
    assert_eq!(
        found(&[fx.scan_root.clone(), repo.clone()]),
        vec![(repo, RepoKind::WorkTree)]
    );
}

#[cfg(unix)]
#[test]
fn does_not_follow_symlinks() {
    let fx = Fixture::new();
    let outside = fx.remotes.join("outside");
    fs::create_dir_all(&outside).unwrap();
    git(&outside, &["init", "-q"]);
    std::os::unix::fs::symlink(&outside, fx.scan_root.join("link")).unwrap();
    let repo = fx.repo("app");
    assert_eq!(
        found(std::slice::from_ref(&fx.scan_root)),
        vec![(repo, RepoKind::WorkTree)]
    );
}

#[test]
fn unreadable_folder_is_reported() {
    let fx = Fixture::new();
    let missing = fx.scan_root.join("missing");
    let errors = Mutex::new(Vec::new());
    walk(
        std::slice::from_ref(&missing),
        &WalkOptions::default(),
        |_| {},
        |err| errors.lock().unwrap().push(err),
    );
    let errors = errors.into_inner().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].path.as_deref(), Some(missing.as_path()));
    let _ = fs::remove_dir_all(&missing);
}

#[test]
fn a_walk_told_to_stop_quits() {
    let fx = Fixture::new();
    for i in 0..50 {
        fs::create_dir_all(fx.scan_root.join(format!("d{i}/a/b/c"))).unwrap();
    }
    fx.repo("d49/a/b/c/repo");
    let visited = std::sync::atomic::AtomicUsize::new(0);
    let found = Mutex::new(Vec::new());
    reposafe_core::walk::walk_until(
        std::slice::from_ref(&fx.scan_root),
        &WalkOptions::default(),
        || visited.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3,
        |loc| found.lock().unwrap().push(loc.path),
        |_| {},
        |err| panic!("walk error: {err:?}"),
    );
    assert!(found.into_inner().unwrap().is_empty());
    assert!(visited.into_inner() < 20, "the walk kept going");
}
