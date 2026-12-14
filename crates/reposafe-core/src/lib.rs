//! Scanner and checks behind reposafe.

#[cfg(feature = "fixture")]
pub mod fixture;
pub mod git;
pub mod model;

pub use git::{Git, GitError, GitVersion};
pub use model::{
    Finding, FindingKind, Level, RepoKind, RepoLocation, RepoReport, ScanEvent, WalkError,
};
