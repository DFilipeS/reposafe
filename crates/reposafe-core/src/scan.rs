use std::path::PathBuf;
use std::thread;

use crossbeam_channel::{Receiver, unbounded};

use crate::check::check_repo;
use crate::git::Git;
use crate::model::ScanEvent;
use crate::walk::{WalkOptions, walk};

#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    pub roots: Vec<PathBuf>,
    pub walk: WalkOptions,
    /// Threads that run checks. 0 means one per CPU.
    pub workers: usize,
}

/// Starts a scan in the background and returns its events as they happen.
///
/// Each repo is checked as soon as the walk finds it. The channel closes when the walk and every
/// check have finished.
pub fn scan(git: Git, options: ScanOptions) -> Receiver<ScanEvent> {
    let workers = match options.workers {
        0 => thread::available_parallelism().map_or(4, |n| n.get()),
        n => n,
    };
    let (repo_tx, repo_rx) = unbounded();
    let (event_tx, event_rx) = unbounded();

    for _ in 0..workers {
        let repo_rx = repo_rx.clone();
        let event_tx = event_tx.clone();
        let git = git.clone();
        thread::spawn(move || {
            for location in repo_rx {
                let report = check_repo(&git, location);
                if event_tx.send(ScanEvent::Checked(report)).is_err() {
                    break;
                }
            }
        });
    }

    thread::spawn(move || {
        walk(
            &options.roots,
            &options.walk,
            |location| {
                let _ = event_tx.send(ScanEvent::Found(location.clone()));
                let _ = repo_tx.send(location);
            },
            |error| {
                let _ = event_tx.send(ScanEvent::WalkError(error));
            },
        );
    });

    event_rx
}
