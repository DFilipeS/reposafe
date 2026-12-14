use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ignore::{WalkBuilder, WalkState};

use crate::model::{RepoKind, RepoLocation, WalkError};

/// Folder names skipped anywhere below a root: rebuildable artifacts that may hold thousands of files.
pub const DEFAULT_SKIP_NAMES: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    ".tox",
    ".gradle",
    "$Recycle.Bin",
    "System Volume Information",
];

/// Absolute folders skipped because they hold system or virtual files, not user work.
pub fn default_skip_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if cfg!(unix) {
        paths.extend(["/proc", "/sys", "/dev"].map(PathBuf::from));
    }
    if cfg!(target_os = "macos") {
        paths.extend(["/System/Volumes", "/private/var/vm"].map(PathBuf::from));
    }
    if cfg!(windows) {
        let windir =
            std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from(r"C:\Windows"));
        paths.push(PathBuf::from(windir));
    }
    paths
}

#[derive(Debug, Clone)]
pub struct WalkOptions {
    /// Descend into other mounted filesystems below a root.
    pub cross_filesystems: bool,
    pub skip_names: Vec<OsString>,
    pub skip_paths: Vec<PathBuf>,
    /// Walker threads. 0 lets the walker choose.
    pub threads: usize,
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self {
            cross_filesystems: false,
            skip_names: DEFAULT_SKIP_NAMES.iter().map(OsString::from).collect(),
            skip_paths: default_skip_paths(),
            threads: 0,
        }
    }
}

impl WalkOptions {
    /// A skip-listed folder that is itself a repo is still scanned.
    fn skips(&self, path: &Path) -> bool {
        let listed = path
            .file_name()
            .is_some_and(|name| self.skip_names.iter().any(|s| s == name))
            || self.skip_paths.iter().any(|skip| same_path(skip, path));
        listed && !path.join(".git").exists() && !is_bare_repo(path)
    }
}

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
    } else {
        a == b
    }
}

/// Git's own test for a repository folder: a `HEAD` file next to `objects` and `refs` folders.
fn is_bare_repo(dir: &Path) -> bool {
    dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir()
}

/// Walks `roots` in parallel and calls `on_repo` once per repository as soon as it is found.
///
/// Doesn't follow symlinks, skips `.git` internals and the skip lists, and keeps descending into
/// working trees so nested repos are found too.
pub fn walk(
    roots: &[PathBuf],
    options: &WalkOptions,
    on_repo: impl Fn(RepoLocation) + Sync,
    on_error: impl Fn(WalkError) + Sync,
) {
    let Some((first, rest)) = roots.split_first() else {
        return;
    };
    let mut builder = WalkBuilder::new(first);
    for root in rest {
        builder.add(root);
    }
    let filter_options = options.clone();
    builder
        .standard_filters(false)
        .follow_links(false)
        .same_file_system(!options.cross_filesystems)
        .threads(options.threads)
        .filter_entry(move |entry| {
            entry.depth() == 0
                || !entry.file_type().is_some_and(|t| t.is_dir())
                || !filter_options.skips(entry.path())
        });

    let seen = Mutex::new(HashSet::new());
    let report = |path: &Path, kind: RepoKind| {
        if seen.lock().unwrap().insert(path.to_path_buf()) {
            on_repo(RepoLocation {
                path: path.to_path_buf(),
                kind,
            });
        }
    };

    builder.build_parallel().run(|| {
        let report = &report;
        let on_error = &on_error;
        Box::new(move |result| {
            let entry = match result {
                Ok(entry) => entry,
                Err(err) => {
                    tracing::warn!(%err, "couldn't read folder");
                    on_error(WalkError {
                        path: error_path(&err).map(Path::to_path_buf),
                        message: err.to_string(),
                    });
                    return WalkState::Continue;
                }
            };
            let Some(file_type) = entry.file_type() else {
                return WalkState::Continue;
            };
            let path = entry.path();
            if path.file_name().is_some_and(|n| n == ".git") {
                if let Some(parent) = path.parent() {
                    if file_type.is_dir() {
                        report(parent, RepoKind::WorkTree);
                    } else if file_type.is_file() {
                        report(parent, RepoKind::GitFile);
                    }
                }
                return WalkState::Skip;
            }
            if file_type.is_dir() && is_bare_repo(path) {
                report(path, RepoKind::Bare);
                return WalkState::Skip;
            }
            WalkState::Continue
        })
    });
}

fn error_path(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            error_path(err)
        }
        ignore::Error::Loop { child, .. } => Some(child),
        _ => None,
    }
}
