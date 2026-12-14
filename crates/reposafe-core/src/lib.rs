//! Scanner and checks behind reposafe.

pub mod acknowledge;
mod cancel;
pub mod check;
mod config;
#[cfg(feature = "fixture")]
pub mod fixture;
pub mod git;
mod gitdir;
mod ignored;
mod index;
mod local_remote;
pub mod model;
pub mod network;
mod refs;
pub mod scan;
pub mod settings;
pub mod walk;

pub use acknowledge::{Acknowledgement, append_acknowledgement, apply_acknowledgements};
pub use cancel::Cancel;
pub use check::{
    CheckOptions, PendingCheck, check_repo, check_repo_and_worktrees, check_repo_with, start_check,
    start_repo_check,
};
pub use git::{Git, GitError, GitVersion};
pub use ignored::{DEFAULT_REBUILDABLE, IgnoredFilesOptions};
pub use model::{
    Finding, FindingKind, Level, RepoKind, RepoLocation, RepoReport, ScanEvent, WalkError,
};
pub use network::{Network, NetworkOptions, RemoteState, RemoteStatus, ServerRef};
pub use scan::{ScanOptions, ScanTally, scan};
pub use settings::{Settings, SettingsError};
pub use walk::WalkOptions;
