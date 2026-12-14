use std::fs;
use std::io;
use std::path::PathBuf;

use crate::model::{RepoKind, RepoLocation};

/// Where a repo keeps its Git data, read from disk without running git.
#[derive(Debug)]
pub(crate) struct GitDirs {
    /// This working tree's own folder: HEAD, index and in-progress operations.
    pub git_dir: PathBuf,
}

impl GitDirs {
    pub fn resolve(location: &RepoLocation) -> io::Result<Self> {
        let path = &location.path;
        let git_dir = match location.kind {
            RepoKind::Bare => path.clone(),
            RepoKind::WorkTree => path.join(".git"),
            // A linked worktree or a submodule: `.git` is a file saying `gitdir: <path>`.
            RepoKind::GitFile => {
                let text = fs::read_to_string(path.join(".git"))?;
                let target = text
                    .trim_end()
                    .strip_prefix("gitdir:")
                    .ok_or_else(|| io::Error::other("`.git` file has no `gitdir:` line"))?;
                path.join(target.trim())
            }
        };
        Ok(Self { git_dir })
    }

    /// Operations Git stopped in the middle of, from the marker files it leaves.
    pub fn operations_in_progress(&self) -> Vec<&'static str> {
        const MARKERS: [(&str, &str); 6] = [
            ("MERGE_HEAD", "Merge"),
            ("rebase-merge", "Rebase"),
            ("rebase-apply", "Rebase"),
            ("CHERRY_PICK_HEAD", "Cherry-pick"),
            ("REVERT_HEAD", "Revert"),
            ("BISECT_LOG", "Bisect"),
        ];
        let mut found: Vec<&str> = MARKERS
            .iter()
            .filter(|(file, _)| self.git_dir.join(file).exists())
            .map(|(_, name)| *name)
            .collect();
        found.dedup();
        found
    }
}
