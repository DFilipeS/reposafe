//! Scanner and checks behind reposafe.

pub mod acknowledge;
pub mod check;
mod config;
#[cfg(feature = "fixture")]
pub mod fixture;
pub mod git;
mod gitdir;
mod index;
mod local_remote;
pub mod model;
mod refs;
pub mod scan;
pub mod settings;
pub mod walk;

pub use acknowledge::{Acknowledgement, append_acknowledgement, apply_acknowledgements};
pub use check::check_repo;
pub use git::{Git, GitError, GitVersion};
pub use model::{
    Finding, FindingKind, Level, RepoKind, RepoLocation, RepoReport, ScanEvent, WalkError,
};
pub use scan::{ScanOptions, scan};
pub use settings::{Settings, SettingsError};
pub use walk::WalkOptions;
