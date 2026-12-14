use std::fs;
use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::model::{Finding, FindingKind, Level};

/// Ignored files that a build, install or editor recreates, so losing them costs nothing.
///
/// Patterns use `.gitignore` syntax, so `*.pyc` matches at any depth and `vendor/bundle` matches
/// that exact folder. Collected from the common `github/gitignore` templates (Node, Python, Rust,
/// Java, Gradle, C and C++, CMake, Go, Ruby, Dart, Swift, Xcode, Terraform, macOS, Windows, Linux,
/// JetBrains, VS Code and others). Files like `.env`, local config, databases and notes are
/// deliberately absent.
pub const DEFAULT_REBUILDABLE: &[&str] = &[
    // Installed dependencies
    "node_modules",
    "bower_components",
    "jspm_packages",
    ".pnpm-store",
    ".yarn",
    ".pnp.*",
    "vendor/bundle",
    ".bundle",
    "__pypackages__",
    ".venv",
    "venv",
    "Pods",
    ".pub-cache",
    // Build output
    "target",
    "dist",
    "build",
    "out",
    "_build",
    ".build",
    "dist-newstyle",
    ".stack-work",
    "zig-out",
    ".zig-cache",
    "zig-cache",
    "cmake-build-*",
    "CMakeFiles",
    "CMakeCache.txt",
    ".gradle",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".parcel-cache",
    ".angular",
    ".dart_tool",
    ".terraform",
    ".serverless",
    "DerivedData",
    "xcuserdata",
    "*.tsbuildinfo",
    "*.egg-info",
    ".eggs",
    // Caches and test output
    ".cache",
    ".sass-cache",
    ".eslintcache",
    "__pycache__",
    "*.pyc",
    "*.pyo",
    ".tox",
    ".nox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".hypothesis",
    ".ipynb_checkpoints",
    "coverage",
    ".nyc_output",
    "htmlcov",
    ".coverage",
    // Compiled code
    "*.o",
    "*.obj",
    "*.a",
    "*.lib",
    "*.so",
    "*.dylib",
    "*.dll",
    "*.class",
    "*.pdb",
    "*.ilk",
    "*.pch",
    // Logs and temporary files
    "*.log",
    "npm-debug.log*",
    "yarn-debug.log*",
    "yarn-error.log*",
    "hs_err_pid*",
    "replay_pid*",
    "tmp",
    ".tmp",
    "*.tmp",
    "*~",
    "*.swp",
    "*.swo",
    // Operating system files
    ".DS_Store",
    ".AppleDouble",
    ".Spotlight-V100",
    ".Trashes",
    "Thumbs.db",
    "ehthumbs.db",
    "desktop.ini",
    ".directory",
    ".fuse_hidden*",
    ".Trash-*",
    // Editors and IDEs
    ".idea",
    ".vscode",
    ".vs",
    ".fleet",
    ".history",
    ".settings",
    ".project",
    ".classpath",
    "*.iml",
    "*.suo",
    "*.user",
    "*.sublime-workspace",
];

/// What the ignored-files check treats as rebuildable, and how much it lists.
///
/// The defaults hold [`DEFAULT_REBUILDABLE`]. Callers add to them with
/// [`extend_rebuildable`](Self::extend_rebuildable) or swap them out with
/// [`replace_rebuildable`](Self::replace_rebuildable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredFilesOptions {
    /// `.gitignore`-style patterns for ignored files that are safe to lose.
    pub rebuildable: Vec<String>,
    /// The most paths a finding lists. The finding's message still gives the total.
    pub max_details: usize,
}

impl Default for IgnoredFilesOptions {
    fn default() -> Self {
        Self {
            rebuildable: DEFAULT_REBUILDABLE.iter().map(|p| p.to_string()).collect(),
            max_details: 50,
        }
    }
}

impl IgnoredFilesOptions {
    /// Keeps the current patterns and adds `patterns`.
    pub fn extend_rebuildable<I, S>(mut self, patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rebuildable
            .extend(patterns.into_iter().map(Into::into));
        self
    }

    /// Drops the current patterns and uses only `patterns`.
    pub fn replace_rebuildable<I, S>(mut self, patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.rebuildable = patterns.into_iter().map(Into::into).collect();
        self
    }

    fn matcher(&self) -> Gitignore {
        let mut builder = GitignoreBuilder::new("");
        for pattern in &self.rebuildable {
            if let Err(err) = builder.add_line(None, pattern) {
                tracing::warn!(%pattern, %err, "skipping invalid rebuildable pattern");
            }
        }
        builder.build().unwrap_or_else(|err| {
            tracing::warn!(%err, "no rebuildable patterns apply");
            Gitignore::empty()
        })
    }
}

/// The Review finding for the paths `git status --ignored=matching` lists as ignored, or `None`
/// when everything in them is rebuildable or a nested repo (which gets its own report).
///
/// Git lists an ignored folder as one path with a trailing slash, so such folders are searched
/// for files that are neither rebuildable nor inside a nested repo.
pub(crate) fn finding(
    repo: &Path,
    ignored: &[String],
    options: &IgnoredFilesOptions,
) -> Option<Finding> {
    if ignored.is_empty() {
        return None;
    }
    let matcher = options.matcher();
    let mut paths: Vec<String> = ignored
        .iter()
        .filter(|path| holds_user_files(&matcher, repo, path))
        .cloned()
        .collect();
    if paths.is_empty() {
        return None;
    }
    paths.sort();
    let total = paths.len();
    let mut message = match total {
        1 => "1 ignored path that may not be rebuildable".to_string(),
        n => format!("{n} ignored paths that may not be rebuildable"),
    };
    if total > options.max_details {
        paths.truncate(options.max_details);
        message.push_str(&format!(" (showing the first {})", options.max_details));
    }
    Some(
        Finding::new(FindingKind::IgnoredFiles, Level::Review, message)
            .details(paths)
            .evidence("git status --ignored=matching"),
    )
}

fn holds_user_files(matcher: &Gitignore, repo: &Path, path: &str) -> bool {
    let is_dir = path.ends_with('/');
    let rel = path.trim_end_matches('/');
    if matcher.matched_path_or_any_parents(rel, is_dir).is_ignore() {
        return false;
    }
    !is_dir || dir_holds_user_files(matcher, repo, rel)
}

fn dir_holds_user_files(matcher: &Gitignore, repo: &Path, rel: &str) -> bool {
    let dir = repo.join(rel);
    if dir.join(".git").exists() {
        return false;
    }
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(dir = %dir.display(), %err, "can't read an ignored folder; reporting it");
            return true;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else { return true };
        let Ok(kind) = entry.file_type() else {
            return true;
        };
        let child = format!("{rel}/{}", entry.file_name().to_string_lossy());
        if matcher.matched(&child, kind.is_dir()).is_ignore() {
            continue;
        }
        if !kind.is_dir() || dir_holds_user_files(matcher, repo, &child) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extend_keeps_defaults_and_replace_drops_them() {
        let extended = IgnoredFilesOptions::default().extend_rebuildable(["*.egg"]);
        assert!(extended.rebuildable.contains(&"node_modules".to_string()));
        assert!(extended.rebuildable.contains(&"*.egg".to_string()));
        let replaced = IgnoredFilesOptions::default().replace_rebuildable(["*.egg"]);
        assert_eq!(replaced.rebuildable, vec!["*.egg"]);
    }

    #[test]
    fn default_patterns_are_all_valid() {
        let mut builder = GitignoreBuilder::new("");
        for pattern in DEFAULT_REBUILDABLE {
            builder.add_line(None, pattern).unwrap();
        }
    }
}
