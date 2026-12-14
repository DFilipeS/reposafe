use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::git::path_from_bytes;
use crate::model::{RepoKind, RepoLocation};

/// The path in a `.git` file, read as Git reads it: after `gitdir: `, up to the line ending.
/// Spaces are part of the path.
fn gitfile_target(text: &[u8]) -> Option<&[u8]> {
    let mut end = text.len();
    while end > 0 && matches!(text[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    text[..end].strip_prefix(b"gitdir: ")
}

/// Where a repo keeps its Git data, read from disk without running git.
#[derive(Debug)]
pub(crate) struct GitDirs {
    /// This working tree's own folder: HEAD, index and in-progress operations.
    pub git_dir: PathBuf,
    /// The folder shared by all linked worktrees: objects, refs, config and LFS files.
    pub common_dir: PathBuf,
}

impl GitDirs {
    pub fn resolve(location: &RepoLocation) -> io::Result<Self> {
        let path = &location.path;
        let git_dir = match location.kind {
            RepoKind::Bare => path.clone(),
            RepoKind::WorkTree => path.join(".git"),
            // A linked worktree or a submodule: `.git` is a file saying `gitdir: <path>`.
            RepoKind::GitFile => {
                let text = fs::read(path.join(".git"))?;
                let target = gitfile_target(&text)
                    .ok_or_else(|| io::Error::other("`.git` file has no `gitdir: ` line"))?;
                path.join(path_from_bytes(target))
            }
        };
        if !git_dir.is_dir() {
            return Err(io::Error::other(format!(
                "{} is not a folder",
                git_dir.display()
            )));
        }
        let common_dir = match fs::read_to_string(git_dir.join("commondir")) {
            Ok(rel) => git_dir.join(rel.trim_end()),
            Err(_) => git_dir.clone(),
        };
        Ok(Self {
            git_dir,
            common_dir,
        })
    }

    /// A linked worktree shares branches and tags with its main repo.
    pub fn is_linked_worktree(&self) -> bool {
        self.git_dir != self.common_dir
    }

    pub fn has_linked_worktrees(&self) -> bool {
        self.common_dir.join("worktrees").is_dir()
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

    /// Git LFS keeps its files in `lfs` in the git dir, and `.gitattributes` routes paths to it.
    pub fn uses_lfs(&self, worktree: Option<&Path>) -> bool {
        self.common_dir.join("lfs").is_dir()
            || worktree.is_some_and(|w| {
                fs::read_to_string(w.join(".gitattributes"))
                    .is_ok_and(|text| text.contains("filter=lfs"))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitfile_target_keeps_spaces_and_drops_the_line_ending() {
        assert_eq!(
            gitfile_target(b"gitdir: ../data \n"),
            Some(&b"../data "[..])
        );
        assert_eq!(gitfile_target(b"gitdir: C:/x\r\n"), Some(&b"C:/x"[..]));
        assert_eq!(gitfile_target(b"gitdir:/x\n"), None);
    }
}
