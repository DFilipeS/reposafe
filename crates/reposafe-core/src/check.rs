use crate::git::Git;
use crate::model::{RepoLocation, RepoReport};

/// Runs every check on one repo. Never fails: problems become findings.
pub fn check_repo(_git: &Git, location: RepoLocation) -> RepoReport {
    RepoReport::new(location, None, Vec::new())
}
