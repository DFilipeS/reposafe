use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::cancel::Cancel;
use crate::check::{CheckOptions, PendingCheck, start_repo_check};
use crate::git::Git;
use crate::ignored::IgnoredFilesOptions;
use crate::model::{RepoLocation, ScanEvent};
use crate::network::{Network, NetworkOptions, RemoteStatus};
use crate::walk::{WalkOptions, walk_reaches, walk_until};

#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    pub roots: Vec<PathBuf>,
    pub walk: WalkOptions,
    /// Threads that run checks. 0 means one per CPU.
    pub workers: usize,
    pub ignored_files: IgnoredFilesOptions,
    pub network: NetworkOptions,
}

/// Work for a check thread.
enum Job {
    /// Run a repo's local checks, then ask its servers.
    Check(RepoLocation),
    /// Finish a repo whose servers have all answered.
    Finish(Box<PendingCheck>, HashMap<String, Arc<RemoteStatus>>),
}

/// Repos waiting for a worker. Both the walk and the workers add to it, so it closes once the
/// walk has finished and every repo it holds has been checked. The walk counts as one pending
/// job, so the count reaches zero only once, after both. It also closes, and stops the scan, once
/// nobody receives its events any more, or when the scan's [`Cancel`] fires.
struct Queue {
    repos: Mutex<Option<Sender<Job>>>,
    events: Sender<ScanEvent>,
    seen: Mutex<HashSet<PathBuf>>,
    pending: AtomicUsize,
    stopped: AtomicBool,
    cancel: Cancel,
    /// Runs inside `checked_one` right after the count drops, to replay a race in tests.
    #[cfg(test)]
    after_decrement: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Queue {
    fn new(repos: Sender<Job>, events: Sender<ScanEvent>, cancel: Cancel) -> Self {
        Self {
            repos: Mutex::new(Some(repos)),
            events,
            seen: Mutex::default(),
            pending: AtomicUsize::new(1),
            stopped: AtomicBool::new(false),
            cancel,
            #[cfg(test)]
            after_decrement: Mutex::default(),
        }
    }

    /// Queues a repo unless it was queued before, such as a worktree inside the scanned folders.
    /// Returns whether it was new.
    fn push(&self, location: RepoLocation) -> bool {
        if !self.seen.lock().unwrap().insert(location.path.clone()) {
            return false;
        }
        if !self.emit(ScanEvent::Found(location.clone())) {
            return false;
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        self.send(Job::Check(location));
        true
    }

    /// Sends an event, and stops the scan when its receiver is gone. Returns whether it was sent.
    fn emit(&self, event: ScanEvent) -> bool {
        if self.events.send(event).is_ok() {
            return true;
        }
        if !self.stopped.swap(true, Ordering::SeqCst) {
            tracing::debug!("scan events dropped, stopping the scan");
        }
        self.close();
        false
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst) || self.cancel.is_cancelled()
    }

    fn send(&self, job: Job) {
        if let Some(repos) = self.repos.lock().unwrap().as_ref() {
            let _ = repos.send(job);
        }
    }

    fn checked_one(&self) {
        let before = self.pending.fetch_sub(1, Ordering::SeqCst);
        #[cfg(test)]
        {
            let hook = self.after_decrement.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        if before == 1 {
            self.close();
        }
    }

    fn walk_finished(&self) {
        self.checked_one();
    }

    fn close(&self) {
        self.repos.lock().unwrap().take();
    }
}

/// Which repos a scan found and which it checked, from its events. A scan that ends with repos
/// found but never checked didn't finish, whatever the reports say.
#[derive(Debug, Default)]
pub struct ScanTally {
    found: Vec<PathBuf>,
    checked: HashSet<PathBuf>,
}

impl ScanTally {
    pub fn record(&mut self, event: &ScanEvent) {
        match event {
            ScanEvent::Found(location) => self.found.push(location.path.clone()),
            ScanEvent::Checked(report) => {
                self.checked.insert(report.path.clone());
            }
            ScanEvent::WalkError(_) | ScanEvent::Skipped(_) => {}
        }
    }

    /// Repos found but never checked, sorted.
    pub fn unchecked(&self) -> Vec<PathBuf> {
        let mut missing: Vec<PathBuf> = self
            .found
            .iter()
            .filter(|p| !self.checked.contains(*p))
            .cloned()
            .collect();
        missing.sort();
        missing.dedup();
        missing
    }
}

/// Starts a scan in the background and returns its events as they happen.
///
/// Each repo is checked as soon as the walk finds it. Linked worktrees and main repos of
/// worktrees found this way are checked too. One the walk doesn't pass through, such as one
/// outside the roots or inside a bare repo, is walked like a root, so repos nested in it are
/// found. The channel closes when the walk and every check have finished.
///
/// A repo's local checks run at once; its remote checks run when its servers have answered, so
/// `Checked` for a repo waiting on a slow server comes later while other repos keep going.
///
/// Dropping the receiver stops the scan: checks that haven't started are skipped. Firing the
/// [`Cancel`] that `git` carries ([`Git::with_cancel`]) also ends the walk, skips queued server
/// calls and kills running git calls; the channel then closes without reporting unfinished
/// repos as checked.
pub fn scan(git: Git, options: ScanOptions) -> Receiver<ScanEvent> {
    let network = Network::new(git.clone(), options.network.clone());
    let workers = match options.workers {
        0 => thread::available_parallelism().map_or(4, |n| n.get()),
        n => n,
    };
    let (repo_tx, repo_rx) = unbounded();
    let (event_tx, event_rx) = unbounded();
    let queue = Arc::new(Queue::new(repo_tx, event_tx, git.cancel_signal().clone()));

    let options = Arc::new(options);
    for _ in 0..workers {
        let repo_rx = repo_rx.clone();
        let queue = Arc::clone(&queue);
        let options = Arc::clone(&options);
        let git = git.clone();
        let network = network.clone();
        thread::spawn(move || {
            for job in repo_rx {
                if queue.stopped() {
                    queue.checked_one();
                    continue;
                }
                let (pending, servers) = match job {
                    Job::Check(location) => {
                        let check = CheckOptions {
                            walk: options.walk.clone(),
                            ignored_files: options.ignored_files.clone(),
                        };
                        let offline = network.options().offline;
                        let (pending, related) = start_repo_check(&git, location, &check, offline);
                        for related in related {
                            let root = related.path.clone();
                            // Walked before this repo counts as checked, so the queue can't
                            // close early.
                            if queue.push(related)
                                && !walk_reaches(&options.roots, &options.walk, &root)
                            {
                                walk_into(&queue, std::slice::from_ref(&root), &options.walk);
                            }
                        }
                        let urls = pending.urls();
                        if !urls.is_empty() {
                            wait_for_servers(&network, &queue, pending, urls);
                            continue;
                        }
                        (pending, HashMap::new())
                    }
                    Job::Finish(pending, servers) => (*pending, servers),
                };
                let report = pending.finish(&git, &servers);
                // A cancelled check may have had calls killed; don't report it as checked.
                if !queue.stopped() {
                    queue.emit(ScanEvent::Checked(report));
                }
                queue.checked_one();
            }
        });
    }

    thread::spawn(move || {
        walk_into(&queue, &options.roots, &options.walk);
        queue.walk_finished();
    });

    event_rx
}

fn walk_into(queue: &Queue, roots: &[PathBuf], options: &WalkOptions) {
    walk_until(
        roots,
        options,
        || queue.stopped(),
        |location| {
            queue.push(location);
        },
        |path| {
            queue.emit(ScanEvent::Skipped(path));
        },
        |error| {
            queue.emit(ScanEvent::WalkError(error));
        },
    );
}

/// Asks for each URL and queues the repo to be finished when the last one answers.
fn wait_for_servers(
    network: &Network,
    queue: &Arc<Queue>,
    pending: PendingCheck,
    urls: Vec<String>,
) {
    struct Waiting {
        pending: Option<PendingCheck>,
        servers: HashMap<String, Arc<RemoteStatus>>,
        left: usize,
    }
    let waiting = Arc::new(Mutex::new(Waiting {
        pending: Some(pending),
        servers: HashMap::new(),
        left: urls.len(),
    }));
    for url in urls {
        let waiting = Arc::clone(&waiting);
        let queue = Arc::clone(queue);
        network.request(&url.clone(), move |status| {
            let mut w = waiting.lock().unwrap();
            w.servers.insert(url, status);
            w.left -= 1;
            if w.left == 0 {
                let pending = w.pending.take().expect("finished once");
                let servers = std::mem::take(&mut w.servers);
                drop(w);
                queue.send(Job::Finish(Box::new(pending), servers));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RepoKind;

    fn location(name: &str) -> RepoLocation {
        RepoLocation {
            path: PathBuf::from(name),
            kind: RepoKind::WorkTree,
        }
    }

    #[test]
    fn a_repo_found_while_another_finishes_keeps_the_queue_open() {
        let (repo_tx, repo_rx) = unbounded();
        let (event_tx, _events) = unbounded();
        let queue = Arc::new(Queue::new(repo_tx, event_tx, Cancel::default()));
        queue.push(location("a"));
        // While A's check finishes, the walk finds B and ends.
        let walker = Arc::clone(&queue);
        *queue.after_decrement.lock().unwrap() = Some(Box::new(move || {
            walker.push(location("b"));
            walker.walk_finished();
        }));
        queue.checked_one();
        // B's servers answer; its finish goes through the same queue.
        queue.send(Job::Check(location("b-finish")));
        let jobs: Vec<_> = repo_rx.try_iter().collect();
        assert_eq!(
            jobs.len(),
            3,
            "B's finish was dropped: the queue closed early"
        );
        queue.checked_one();
        assert!(
            queue.repos.lock().unwrap().is_none(),
            "closes after the last repo"
        );
    }
}
