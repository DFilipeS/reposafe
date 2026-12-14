//! Asks servers which refs they have, once per URL, with `git ls-remote`.
//!
//! Calls run from an empty folder outside every repo, so a repo's own config can't choose the
//! program Git runs to reach the server (`core.sshCommand`, credential helpers,
//! `protocol.*.allow` and the like). Your global config still applies. Calls never prompt.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::git::{Git, GitError};

/// How reposafe talks to servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkOptions {
    /// Skip the network; everything that depends on a server is then not verified.
    pub offline: bool,
    /// How long one `git ls-remote` may take.
    pub timeout: Duration,
    /// Calls to one host at the same time.
    pub per_host_limit: usize,
}

impl NetworkOptions {
    /// The longest `timeout` allowed: a day. Clocks differ in how far ahead they can count.
    pub const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
}

impl Default for NetworkOptions {
    fn default() -> Self {
        Self {
            offline: false,
            timeout: Duration::from_secs(15),
            per_host_limit: 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteState {
    Reachable,
    /// DNS or connection failure, or no answer before the timeout.
    Unreachable,
    /// The server asked for credentials reposafe doesn't have, or rejected them.
    AuthRefused,
    /// The server answered that no repository exists at this URL.
    NotFound,
}

/// A branch or tag on a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRef {
    /// Such as `refs/heads/main`.
    pub name: String,
    pub oid: String,
    /// For an annotated tag, the object it points at in the end.
    pub peeled: Option<String>,
}

/// What `git ls-remote` found at one URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteStatus {
    pub url: String,
    pub state: RemoteState,
    /// Sorted by name. Empty unless reachable.
    pub refs: Vec<ServerRef>,
    /// Git's error, for anything but reachable.
    pub message: Option<String>,
    /// The server is a shallow repo, or reposafe couldn't tell: it lacks history before some
    /// commits, so its tips don't prove their history was pushed.
    pub shallow: bool,
}

type Waiter = Box<dyn FnOnce(Arc<RemoteStatus>) + Send>;

enum Entry {
    Pending(Vec<Waiter>),
    Done(Arc<RemoteStatus>),
}

#[derive(Default)]
struct State {
    urls: HashMap<String, Entry>,
    /// Per host: URLs waiting for a call, and calls running.
    hosts: HashMap<String, (VecDeque<String>, usize)>,
}

/// Runs `ls-remote` for each URL once, at most `per_host_limit` at a time per host.
#[derive(Clone)]
pub struct Network {
    inner: Arc<Inner>,
}

struct Inner {
    git: Git,
    options: NetworkOptions,
    setup: OnceLock<Result<Setup, String>>,
    state: Mutex<State>,
}

/// The empty folder calls run in, and their environment. Made on the first call.
struct Setup {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
    /// The `insteadOf` values in the user's config, which apply again to a URL already
    /// rewritten in the repo; `None` when the config couldn't be read.
    rewrites: Option<Vec<String>>,
}

impl Setup {
    fn new(git: &Git) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new().prefix("reposafe-").tempdir()?;
        // The user's own config, without any repo's: system, global and `GIT_CONFIG_*`.
        let config = git
            .run(dir.path(), ["config", "-z", "--list"])
            .inspect_err(|err| {
                tracing::warn!(%err, "couldn't read your Git config; checking every URL for rewrites");
            })
            .ok();
        let entries: Vec<(String, String)> = config
            .as_deref()
            .unwrap_or_default()
            .split(|b| *b == 0)
            .map(String::from_utf8_lossy)
            .filter_map(|kv| {
                let (key, value) = kv.split_once('\n')?;
                Some((key.to_string(), value.to_string()))
            })
            .collect();
        let user_ssh = match std::env::var("GIT_SSH_COMMAND") {
            Ok(cmd) if !cmd.is_empty() => Some(cmd),
            _ => entries
                .iter()
                .rev()
                .find(|(key, _)| key == "core.sshcommand")
                .map(|(_, cmd)| cmd.trim().to_string())
                .filter(|cmd| !cmd.is_empty()),
        };
        let ssh = batch_ssh_command(
            user_ssh.as_deref(),
            std::env::var("GIT_SSH").ok().as_deref(),
        );
        let env = vec![
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GCM_INTERACTIVE".into(), "never".into()),
            ("GIT_ASKPASS".into(), String::new()),
            ("SSH_ASKPASS".into(), String::new()),
            ("GIT_SSH_COMMAND".into(), ssh),
        ];
        let rewrites = config.map(|_| {
            entries
                .into_iter()
                .filter(|(key, _)| key.starts_with("url.") && key.ends_with(".insteadof"))
                .map(|(_, prefix)| prefix)
                .collect()
        });
        Ok(Self { dir, env, rewrites })
    }

    /// Whether Git could rewrite `url` here: only a URL that starts with an `insteadOf` value can be.
    fn may_rewrite(&self, url: &str) -> bool {
        self.rewrites
            .as_ref()
            .is_none_or(|prefixes| prefixes.iter().any(|p| url.starts_with(p.as_str())))
    }
}

impl Network {
    pub fn new(git: Git, options: NetworkOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                git,
                options,
                setup: OnceLock::new(),
                state: Mutex::default(),
            }),
        }
    }

    pub fn options(&self) -> &NetworkOptions {
        &self.inner.options
    }

    /// Calls `done` with the status of `url`: at once if known, otherwise when its call ends.
    pub fn request(&self, url: &str, done: impl FnOnce(Arc<RemoteStatus>) + Send + 'static) {
        let mut state = self.inner.state.lock().unwrap();
        match state.urls.get_mut(url) {
            Some(Entry::Done(status)) => {
                let status = Arc::clone(status);
                drop(state);
                done(status);
                return;
            }
            Some(Entry::Pending(waiters)) => {
                waiters.push(Box::new(done));
                return;
            }
            None => {}
        }
        state
            .urls
            .insert(url.to_string(), Entry::Pending(vec![Box::new(done)]));
        let host = host(url);
        let (queue, running) = state.hosts.entry(host.clone()).or_default();
        queue.push_back(url.to_string());
        if *running < self.inner.options.per_host_limit.max(1) {
            *running += 1;
            let inner = Arc::clone(&self.inner);
            std::thread::spawn(move || inner.drain(&host));
        }
    }

    /// The status of `url`, waiting for its call if needed.
    pub fn status(&self, url: &str) -> Arc<RemoteStatus> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.request(url, move |status| {
            let _ = tx.send(status);
        });
        rx.recv().expect("every request is answered")
    }
}

impl Inner {
    /// Runs calls for `host` until its queue is empty.
    fn drain(&self, host: &str) {
        loop {
            let url = {
                let mut state = self.state.lock().unwrap();
                let (queue, running) = state.hosts.get_mut(host).expect("host is queued");
                match queue.pop_front() {
                    Some(url) => url,
                    None => {
                        *running -= 1;
                        return;
                    }
                }
            };
            let status = Arc::new(if self.git.cancel_signal().is_cancelled() {
                tracing::debug!(url, "skipping ls-remote: cancelled");
                RemoteStatus {
                    url: url.clone(),
                    state: RemoteState::Unreachable,
                    refs: Vec::new(),
                    message: Some("cancelled".into()),
                    shallow: false,
                }
            } else {
                self.ls_remote(&url)
            });
            let waiters = {
                let mut state = self.state.lock().unwrap();
                match state.urls.insert(url, Entry::Done(Arc::clone(&status))) {
                    Some(Entry::Pending(waiters)) => waiters,
                    _ => Vec::new(),
                }
            };
            for done in waiters {
                done(Arc::clone(&status));
            }
        }
    }

    fn ls_remote(&self, url: &str) -> RemoteStatus {
        let setup = self.setup.get_or_init(|| {
            Setup::new(&self.git).map_err(|err| {
                tracing::error!(%err, "couldn't create a folder for network calls");
                format!("couldn't create a folder for network calls: {err}")
            })
        });
        let setup = match setup {
            Ok(setup) => setup,
            Err(message) => {
                return RemoteStatus {
                    url: url.to_string(),
                    state: RemoteState::Unreachable,
                    refs: Vec::new(),
                    message: Some(message.clone()),
                    shallow: false,
                };
            }
        };
        let env: Vec<(&str, &str)> = setup
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        if setup.may_rewrite(url)
            && let Some(message) = self.rewritten(setup, url, &env)
        {
            tracing::warn!(url, %message, "can't ask the server git push uses");
            return RemoteStatus {
                url: url.to_string(),
                state: RemoteState::Unreachable,
                refs: Vec::new(),
                message: Some(message),
                shallow: false,
            };
        }
        // Only protocol v0 tells whether the server is shallow, in `shallow` lines after the
        // refs that ls-remote reads but doesn't print; the packet trace shows them.
        let trace = tempfile::Builder::new()
            .prefix("trace-")
            .tempfile_in(setup.dir.path())
            .inspect_err(|err| tracing::warn!(url, %err, "couldn't create a packet trace file"))
            .ok();
        let trace_path = trace
            .as_ref()
            .map(|t| t.path().to_string_lossy().into_owned());
        let mut env = env;
        if let Some(path) = &trace_path {
            env.push(("GIT_TRACE_PACKET", path));
        }
        let result = self.git.run_with_timeout(
            setup.dir.path(),
            ["-c", "protocol.version=0", "ls-remote", "--", url],
            &env,
            self.options.timeout,
        );
        let shallow = result.is_ok()
            && match trace.as_ref().map(|t| std::fs::read(t.path())) {
                Some(Ok(trace)) => history_unproven(&trace),
                Some(Err(err)) => {
                    tracing::warn!(url, %err, "couldn't read the packet trace");
                    true
                }
                None => true,
            };
        let (state, refs, message) = match result {
            Ok(out) => (
                RemoteState::Reachable,
                parse_refs(&crate::git::escape_non_utf8(&out)),
                None,
            ),
            Err(err @ GitError::TimedOut { .. }) => {
                (RemoteState::Unreachable, Vec::new(), Some(err.to_string()))
            }
            Err(err) => {
                let message = err.git_message();
                (classify(&message), Vec::new(), Some(message))
            }
        };
        tracing::debug!(url, ?state, refs = refs.len(), shallow, "ls-remote");
        RemoteStatus {
            url: url.to_string(),
            state,
            refs,
            message,
            shallow,
        }
    }
}

impl Inner {
    /// Why `ls-remote` here wouldn't ask the server at `url`, already rewritten in the repo:
    /// Git rewrites a URL once, but outside the repo it would rewrite this one again.
    fn rewritten(&self, setup: &Setup, url: &str, env: &[(&str, &str)]) -> Option<String> {
        let out = self.git.run_with_timeout(
            setup.dir.path(),
            ["ls-remote", "--get-url", "--", url],
            env,
            self.options.timeout,
        );
        match out {
            Ok(out) => {
                let asked = String::from_utf8_lossy(&out).trim().to_string();
                (asked != url).then(|| {
                    format!(
                        "your Git config rewrites {url} again to {asked} outside the repo, so \
                         reposafe can't ask the server git push uses"
                    )
                })
            }
            Err(err) => Some(format!("couldn't resolve {url}: {}", err.git_message())),
        }
    }
}

/// Whether a server's history past its tips is unproven, from the packet trace of a protocol v0
/// `ls-remote`: true unless the trace holds the whole advertisement, a first ref line with
/// capabilities and then a flush, with no `shallow <oid>` line between. A dumb-HTTP server sends
/// no advertisement at all, so it never proves its history.
fn history_unproven(trace: &[u8]) -> bool {
    let is_oid = |s: &str| s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let received = String::from_utf8_lossy(trace)
        .lines()
        .filter_map(|line| {
            let (_, packet) = line.split_once("packet:")?;
            let (_, payload) = packet.split_once("< ")?;
            Some(payload.trim_end().to_string())
        })
        .collect::<Vec<_>>();
    let Some(start) = received.iter().position(|p| {
        p.split_once(' ')
            .is_some_and(|(oid, rest)| is_oid(oid) && rest.contains("\\0"))
    }) else {
        return true;
    };
    for payload in &received[start..] {
        if payload == "0000" {
            return false;
        }
        if payload
            .strip_prefix("shallow ")
            .is_some_and(|oid| is_oid(oid.trim()))
        {
            return true;
        }
    }
    true
}

/// Parses `<oid> TAB <ref>` lines, folding `<tag>^{}` lines into their tag as the peeled object.
fn parse_refs(out: &str) -> Vec<ServerRef> {
    let mut refs: Vec<ServerRef> = Vec::new();
    let mut peeled = HashMap::new();
    for line in out.lines() {
        let Some((oid, name)) = line.split_once('\t') else {
            continue;
        };
        match name.strip_suffix("^{}") {
            Some(tag) => {
                peeled.insert(tag.to_string(), oid.to_string());
            }
            None => refs.push(ServerRef {
                name: name.to_string(),
                oid: oid.to_string(),
                peeled: None,
            }),
        }
    }
    for r in &mut refs {
        r.peeled = peeled.remove(&r.name);
    }
    refs.sort_by(|a, b| a.name.cmp(&b.name));
    refs
}

/// Sorts a failed `ls-remote` by Git's message.
fn classify(message: &str) -> RemoteState {
    let m = message.to_ascii_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|n| m.contains(n));
    if any(&[
        "authentication failed",
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "interactivity has been disabled",
        "permission denied",
        "returned error: 401",
        "returned error: 403",
        "access denied",
        "invalid credentials",
    ]) {
        RemoteState::AuthRefused
    } else if any(&[
        "not found",
        "does not appear to be a git repository",
        "does not exist",
        "returned error: 404",
        "no such file or directory",
    ]) && !any(&["could not resolve", "connection"])
    {
        RemoteState::NotFound
    } else {
        RemoteState::Unreachable
    }
}

/// The host a URL names, without its port, for the per-host limit. Local paths share one key.
fn host(url: &str) -> String {
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest,
        None => match url.split_once(':') {
            // `user@host:path`, which Git reads as SSH when the colon comes before any slash.
            Some((before, _)) if !before.contains(['/', '\\']) && before.len() > 1 => before,
            _ => return String::new(),
        },
    };
    let authority = rest.split(['/', '\\']).next().unwrap_or(rest);
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    // The port doesn't make another host. An IPv6 literal keeps its brackets and colons.
    let host = match host_port.find(']') {
        Some(end) if host_port.starts_with('[') => &host_port[..=end],
        _ => host_port.split(':').next().unwrap_or(host_port),
    };
    host.to_ascii_lowercase()
}

/// Your SSH command with batch mode added, so SSH fails instead of asking for a password or
/// passphrase. Follows Git's order: `GIT_SSH_COMMAND`, then `core.sshCommand`, then `GIT_SSH`.
fn batch_ssh_command(user_command: Option<&str>, git_ssh: Option<&str>) -> String {
    let base = match (user_command, git_ssh.filter(|p| !p.is_empty())) {
        (Some(cmd), _) => cmd.to_string(),
        (None, Some(program)) => format!("'{}'", program.replace('\'', r"'\''")),
        (None, None) => "ssh".to_string(),
    };
    let program = match base.strip_prefix(['\'', '"']) {
        Some(quoted) => quoted.split(['\'', '"']).next(),
        None => base.split(' ').next(),
    }
    .unwrap_or_default()
    .rsplit(['/', '\\'])
    .next()
    .unwrap_or_default()
    .to_ascii_lowercase();
    if program.contains("plink") {
        format!("{base} -batch")
    } else {
        format!("{base} -o BatchMode=yes")
    }
}

/// The URL to give `ls-remote` from outside the repo: a relative folder path becomes absolute.
pub(crate) fn absolute_url(url: &str, repo: &Path) -> String {
    match crate::local_remote::local_path(url, repo) {
        Some(path) if !url.contains("://") => {
            let path: PathBuf = dunce::simplified(&path).to_path_buf();
            path.to_string_lossy().into_owned()
        }
        _ => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_refs_and_peels_tags() {
        let refs = parse_refs("b\trefs/tags/v1\nc\trefs/tags/v1^{}\na\trefs/heads/main\n");
        assert_eq!(
            refs,
            vec![
                ServerRef {
                    name: "refs/heads/main".into(),
                    oid: "a".into(),
                    peeled: None
                },
                ServerRef {
                    name: "refs/tags/v1".into(),
                    oid: "b".into(),
                    peeled: Some("c".into())
                },
            ]
        );
    }

    #[test]
    fn hosts_of_urls() {
        for (url, host) in [
            ("https://GitHub.com/me/app.git", "github.com"),
            ("https://user:pw@example.com:8443/x", "example.com"),
            ("http://127.0.0.1:9001/a.git", "127.0.0.1"),
            ("http://[::1]:8080/a.git", "[::1]"),
            ("ssh://git@[fe80::1%25eth0]:2222/a.git", "[fe80::1%25eth0]"),
            ("ssh://git@host.example:2222/a.git", "host.example"),
            ("ssh://git@host.example/srv/app.git", "host.example"),
            ("git@github.com:me/app.git", "github.com"),
            ("/srv/app.git", ""),
            ("../backup.git", ""),
            ("file:///srv/app.git", ""),
        ] {
            assert_eq!(super::host(url), host, "{url}");
        }
    }

    #[test]
    fn classifies_git_errors() {
        for (message, state) in [
            (
                "fatal: unable to access 'https://x.invalid/a/': Could not resolve host: x.invalid",
                RemoteState::Unreachable,
            ),
            (
                "fatal: unable to access 'http://127.0.0.1:9/a/': Failed to connect to 127.0.0.1 port 9: Connection refused",
                RemoteState::Unreachable,
            ),
            (
                "ssh: connect to host h port 22: Connection timed out\nfatal: Could not read from remote repository.",
                RemoteState::Unreachable,
            ),
            (
                "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
                RemoteState::AuthRefused,
            ),
            (
                "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.",
                RemoteState::AuthRefused,
            ),
            (
                "remote: Repository not found.\nfatal: repository 'https://github.com/me/gone.git/' not found",
                RemoteState::NotFound,
            ),
            (
                "fatal: '/srv/gone.git' does not appear to be a git repository",
                RemoteState::NotFound,
            ),
        ] {
            assert_eq!(classify(message), state, "{message}");
        }
    }

    #[test]
    fn ssh_command_keeps_yours_and_adds_batch_mode() {
        assert_eq!(batch_ssh_command(None, None), "ssh -o BatchMode=yes");
        assert_eq!(
            batch_ssh_command(Some("ssh -i ~/.ssh/work -F /etc/ssh/alt"), Some("plink")),
            "ssh -i ~/.ssh/work -F /etc/ssh/alt -o BatchMode=yes"
        );
        assert_eq!(
            batch_ssh_command(None, Some(r"C:\Program Files\PuTTY\plink.exe")),
            r"'C:\Program Files\PuTTY\plink.exe' -batch"
        );
        assert_eq!(
            batch_ssh_command(None, Some("/opt/my ssh")),
            "'/opt/my ssh' -o BatchMode=yes"
        );
    }
}
