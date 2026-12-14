//! Acknowledgements: findings the user has seen and accepts, from `[[acknowledge]]` entries.

use std::path::PathBuf;

use crate::model::FindingKind;

/// An `[[acknowledge]]` entry: the user has seen these findings on this repo and accepts them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acknowledgement {
    pub path: PathBuf,
    /// `"all"` was listed: covers every kind except `unreadable`.
    pub all: bool,
    /// Kinds named one by one.
    pub kinds: Vec<FindingKind>,
    pub reason: String,
}

impl Acknowledgement {
    /// Whether this entry covers findings of `kind`. `unreadable` means reposafe couldn't check
    /// the repo at all, so only naming it explicitly covers it.
    pub fn covers(&self, kind: FindingKind) -> bool {
        self.kinds.contains(&kind) || (self.all && kind != FindingKind::Unreadable)
    }
}
