use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::check::{check_repo_with, related_repos};
use crate::git::Git;
use crate::ignored::IgnoredFilesOptions;
use crate::model::{RepoLocation, ScanEvent};
use crate::walk::{WalkOptions, walk};

#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    pub roots: Vec<PathBuf>,
    pub walk: WalkOptions,
    /// Threads that run checks. 0 means one per CPU.
    pub workers: usize,
    pub ignored_files: IgnoredFilesOptions,
}

/// Repos waiting for a worker. Both the walk and the workers add to it, so it closes once the
/// walk has finished and every repo it holds has been checked.
struct Queue {
    repos: Mutex<Option<Sender<RepoLocation>>>,
    events: Sender<ScanEvent>,
    seen: Mutex<HashSet<PathBuf>>,
    pending: AtomicUsize,
    walking: AtomicBool,
}

impl Queue {
    /// Queues a repo unless it was queued before, such as a worktree inside the scanned folders.
    fn push(&self, location: RepoLocation) {
        if !self.seen.lock().unwrap().insert(location.path.clone()) {
            return;
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        let _ = self.events.send(ScanEvent::Found(location.clone()));
        if let Some(repos) = self.repos.lock().unwrap().as_ref() {
            let _ = repos.send(location);
        }
    }

    fn checked_one(&self) {
        if self.pending.fetch_sub(1, Ordering::SeqCst) == 1 && !self.walking.load(Ordering::SeqCst)
        {
            self.close();
        }
    }

    fn walk_finished(&self) {
        self.walking.store(false, Ordering::SeqCst);
        if self.pending.load(Ordering::SeqCst) == 0 {
            self.close();
        }
    }

    fn close(&self) {
        self.repos.lock().unwrap().take();
    }
}

/// Starts a scan in the background and returns its events as they happen.
///
/// Each repo is checked as soon as the walk finds it. Linked worktrees and main repos of
/// worktrees found this way are checked too, even outside the roots. The channel closes when
/// the walk and every check have finished.
pub fn scan(git: Git, options: ScanOptions) -> Receiver<ScanEvent> {
    let workers = match options.workers {
        0 => thread::available_parallelism().map_or(4, |n| n.get()),
        n => n,
    };
    let (repo_tx, repo_rx) = unbounded();
    let (event_tx, event_rx) = unbounded();
    let queue = Arc::new(Queue {
        repos: Mutex::new(Some(repo_tx)),
        events: event_tx,
        seen: Mutex::default(),
        pending: AtomicUsize::new(0),
        walking: AtomicBool::new(true),
    });

    let ignored_files = Arc::new(options.ignored_files.clone());
    for _ in 0..workers {
        let ignored_files = Arc::clone(&ignored_files);
        let repo_rx = repo_rx.clone();
        let queue = Arc::clone(&queue);
        let git = git.clone();
        thread::spawn(move || {
            for location in repo_rx {
                for related in related_repos(&git, &location) {
                    queue.push(related);
                }
                let report = check_repo_with(&git, location, &ignored_files);
                let _ = queue.events.send(ScanEvent::Checked(report));
                queue.checked_one();
            }
        });
    }

    thread::spawn(move || {
        walk(
            &options.roots,
            &options.walk,
            |location| queue.push(location),
            |error| {
                let _ = queue.events.send(ScanEvent::WalkError(error));
            },
        );
        queue.walk_finished();
    });

    event_rx
}
