use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::check::{CheckOptions, PendingCheck, related_repos, start_check};
use crate::git::Git;
use crate::ignored::IgnoredFilesOptions;
use crate::model::{RepoLocation, ScanEvent};
use crate::network::{Network, NetworkOptions, RemoteStatus};
use crate::walk::{WalkOptions, walk, walk_reaches};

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
/// walk has finished and every repo it holds has been checked.
struct Queue {
    repos: Mutex<Option<Sender<Job>>>,
    events: Sender<ScanEvent>,
    seen: Mutex<HashSet<PathBuf>>,
    pending: AtomicUsize,
    walking: AtomicBool,
}

impl Queue {
    /// Queues a repo unless it was queued before, such as a worktree inside the scanned folders.
    /// Returns whether it was new.
    fn push(&self, location: RepoLocation) -> bool {
        if !self.seen.lock().unwrap().insert(location.path.clone()) {
            return false;
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        let _ = self.events.send(ScanEvent::Found(location.clone()));
        self.send(Job::Check(location));
        true
    }

    fn send(&self, job: Job) {
        if let Some(repos) = self.repos.lock().unwrap().as_ref() {
            let _ = repos.send(job);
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
/// worktrees found this way are checked too. One the walk doesn't pass through, such as one
/// outside the roots or inside a bare repo, is walked like a root, so repos nested in it are
/// found. The channel closes when the walk and every check have finished.
///
/// A repo's local checks run at once; its remote checks run when its servers have answered, so
/// `Checked` for a repo waiting on a slow server comes later while other repos keep going.
pub fn scan(git: Git, options: ScanOptions) -> Receiver<ScanEvent> {
    let network = Network::new(git.clone(), options.network.clone());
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

    let options = Arc::new(options);
    for _ in 0..workers {
        let repo_rx = repo_rx.clone();
        let queue = Arc::clone(&queue);
        let options = Arc::clone(&options);
        let git = git.clone();
        let network = network.clone();
        thread::spawn(move || {
            for job in repo_rx {
                let (pending, servers) = match job {
                    Job::Check(location) => {
                        let (related, problem) = related_repos(&git, &location);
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
                        let check = CheckOptions {
                            walk: options.walk.clone(),
                            ignored_files: options.ignored_files.clone(),
                        };
                        let offline = network.options().offline;
                        let mut pending = start_check(&git, location, &check, offline);
                        if let Some(finding) = problem {
                            pending.push_finding(finding);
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
                let _ = queue.events.send(ScanEvent::Checked(report));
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
    walk(
        roots,
        options,
        |location| {
            queue.push(location);
        },
        |error| {
            let _ = queue.events.send(ScanEvent::WalkError(error));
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
