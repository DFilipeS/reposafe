//! Builds real Git repositories in temp folders for tests and benchmarks. Needs no network:
//! remotes are local bare repos kept outside the scanned folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

/// Remotes in fixture repos use this URL so reposafe sees a server, not a folder on the same disk.
/// [`git`] rewrites it to the local bare repo, so pushes still work offline.
pub const FIXTURE_URL: &str = "https://fixture.invalid/";

/// The URL a fixture repo uses for the bare repo at `path`.
pub fn fixture_url(path: &Path) -> String {
    let path = path.to_str().unwrap().replace('\\', "/");
    format!("{FIXTURE_URL}{}", path.trim_start_matches('/'))
}

/// Runs `git` for building fixtures and panics if it fails. Not for scanning: this one writes.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let rewrite = format!("url.file:///.insteadOf={FIXTURE_URL}");
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "core.autocrlf=false",
            "-c",
            &rewrite,
        ])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Writes `contents` to `rel` inside `dir`, creating folders.
pub fn write(dir: &Path, rel: &str, contents: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// A temp folder with a `scan` folder to point reposafe at and a `remotes` folder outside it.
pub struct Fixture {
    _dir: TempDir,
    pub scan_root: PathBuf,
    pub remotes: PathBuf,
}

impl Default for Fixture {
    fn default() -> Self {
        Self::new()
    }
}

impl Fixture {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let scan_root = base.join("scan");
        let remotes = base.join("remotes");
        fs::create_dir_all(&scan_root).unwrap();
        fs::create_dir_all(&remotes).unwrap();
        Self {
            _dir: dir,
            scan_root,
            remotes,
        }
    }

    /// A repo at `rel` (`/`-separated) with one commit and no remote.
    pub fn local_repo(&self, rel: &str) -> PathBuf {
        let path = rel
            .split('/')
            .fold(self.scan_root.clone(), |p, c| p.join(c));
        fs::create_dir_all(&path).unwrap();
        git(&path, &["init", "-q"]);
        write(&path, "README.md", "hello\n");
        git(&path, &["add", "README.md"]);
        git(&path, &["commit", "-q", "-m", "initial"]);
        path
    }

    /// A repo at `rel` with one commit, pushed to its own bare `origin` outside the scanned folder.
    pub fn repo(&self, rel: &str) -> PathBuf {
        let path = self.local_repo(rel);
        let remote = self
            .remotes
            .join(format!("{}.git", rel.replace(['/', '\\'], "_")));
        git(
            &self.remotes,
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        git(&path, &["remote", "add", "origin", &fixture_url(&remote)]);
        git(&path, &["push", "-q", "-u", "origin", "main"]);
        path
    }
}
