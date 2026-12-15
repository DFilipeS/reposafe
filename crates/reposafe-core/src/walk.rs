use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ignore::{WalkBuilder, WalkState};

use crate::model::{RepoKind, RepoLocation, WalkError};

/// Folder names below a root that hold rebuildable artifacts. The walk searches them only for
/// `.git` entries, so a repo inside one is still found, and skips the bare-repo test there.
pub const SHALLOW_NAMES: &[&str] = &[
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
    /// Folder names searched only for `.git` entries.
    pub shallow_names: Vec<OsString>,
    /// Folder names the walk doesn't enter at all: the `[walk] skip` setting.
    pub skip_names: Vec<OsString>,
    pub skip_paths: Vec<PathBuf>,
    /// Walker threads. 0 lets the walker choose.
    pub threads: usize,
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self {
            cross_filesystems: false,
            shallow_names: SHALLOW_NAMES.iter().map(OsString::from).collect(),
            skip_names: Vec::new(),
            skip_paths: default_skip_paths(),
            threads: 0,
        }
    }
}

impl WalkOptions {
    /// System folders aren't walked at all, unless one is itself a repo.
    fn skips(&self, path: &Path) -> bool {
        self.skip_paths.iter().any(|skip| same_path(skip, path))
            && !path.join(".git").exists()
            && !is_bare_repo(path)
    }

    /// Whether a folder between the root and `path` is on the shallow list. `depth` counts the
    /// folders below the root, so the root's own name doesn't count.
    fn inside_shallow(&self, path: &Path, depth: usize) -> bool {
        path.ancestors()
            .skip(1)
            .take(depth.saturating_sub(1))
            .filter_map(Path::file_name)
            .any(|name| self.shallow_names.iter().any(|s| s == name))
    }

    fn skip_named(&self, folder: &Path) -> bool {
        folder
            .file_name()
            .is_some_and(|name| self.skip_names.iter().any(|s| s == name))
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
/// Doesn't follow symlinks, skips `.git` internals and system folders, and keeps descending into
/// working trees so nested repos are found too. Inside shallow folders it reads only folder
/// listings, to find `.git` entries. Folders named in `skip_names` below a root aren't entered.
pub fn walk(
    roots: &[PathBuf],
    options: &WalkOptions,
    on_repo: impl Fn(RepoLocation) + Sync,
    on_error: impl Fn(WalkError) + Sync,
) {
    walk_until(roots, options, || false, on_repo, |_| {}, on_error);
}

/// [`walk`] that ends early, on every walker thread, once `stop` returns true, and calls
/// `on_skipped` for each folder it doesn't enter because of `skip_names`.
pub fn walk_until(
    roots: &[PathBuf],
    options: &WalkOptions,
    stop: impl Fn() -> bool + Sync,
    on_repo: impl Fn(RepoLocation) + Sync,
    on_skipped: impl Fn(PathBuf) + Sync,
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
    let walk_options = options.clone();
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
        let on_skipped = &on_skipped;
        let options = &walk_options;
        let stop = &stop;
        Box::new(move |result| {
            if stop() {
                return WalkState::Quit;
            }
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
            if file_type.is_dir() && entry.depth() > 0 && options.skip_named(path) {
                tracing::debug!(path = %path.display(), "skipped by config");
                on_skipped(path.to_path_buf());
                return WalkState::Skip;
            }
            if file_type.is_dir()
                && !options.inside_shallow(path, entry.depth())
                && is_bare_repo(path)
            {
                report(path, RepoKind::Bare);
                return WalkState::Skip;
            }
            WalkState::Continue
        })
    });
}

/// Whether a walk of `roots` passes through `path`, judged from the folders above it rather than
/// by path prefix: the walk doesn't enter bare repos, `.git` folders, system folders, folders
/// named in `skip_names` or, without `cross_filesystems`, other filesystems. Costs a few stats, so use it only for repos found
/// another way, such as linked worktrees.
pub(crate) fn walk_reaches(roots: &[PathBuf], options: &WalkOptions, path: &Path) -> bool {
    roots.iter().any(|root| {
        if !path.starts_with(root) {
            return false;
        }
        let root_device = if options.cross_filesystems {
            None
        } else {
            match device_num(root) {
                Ok(device) => Some(device),
                Err(_) => return false,
            }
        };
        let below_root = path
            .ancestors()
            .take_while(|a| a.starts_with(root) && *a != root.as_path());
        for folder in below_root {
            if options
                .skip_paths
                .iter()
                .any(|skip| same_path(skip, folder))
                || options.skip_named(folder)
                || root_device.is_some_and(|d| device_num(folder).map_or(true, |n| n != d))
            {
                return false;
            }
        }
        // The walk reports a bare repo or `.git` folder and doesn't look inside, root included.
        !path
            .ancestors()
            .skip(1)
            .take_while(|a| a.starts_with(root))
            .any(|a| a.file_name().is_some_and(|n| n == ".git") || is_bare_repo(a))
    })
}

/// The filesystem `path` is on, compared the way the walk compares it to stay on one.
#[cfg(unix)]
pub(crate) fn device_num(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    path.metadata().map(|m| m.dev())
}

#[cfg(windows)]
pub(crate) fn device_num(path: &Path) -> std::io::Result<u64> {
    let handle = winapi_util::Handle::from_path_any(path)?;
    winapi_util::file::information(handle).map(|info| info.volume_serial_number())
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
