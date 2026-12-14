use std::ffi::OsStr;
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::cancel::Cancel;

pub const MIN_VERSION: GitVersion = GitVersion(2, 30, 0);

/// Environment variables that would point Git at another repository than the one we ask about.
const REPO_OVERRIDE_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GitVersion(pub u32, pub u32, pub u32);

impl GitVersion {
    /// Parses `git version` output, such as `git version 2.45.1.windows.1`.
    pub fn parse(output: &str) -> Option<Self> {
        let token = output
            .split_whitespace()
            .find(|t| t.starts_with(|c: char| c.is_ascii_digit()))?;
        let mut parts = token.split('.').map(|p| {
            let digits: String = p.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u32>().ok()
        });
        let major = parts.next()??;
        let minor = parts.next()??;
        let patch = parts.next().flatten().unwrap_or(0);
        Some(Self(major, minor, patch))
    }

    /// `git status --porcelain=v2 --show-stash` prints `# stash` from Git 2.35 on.
    pub fn status_shows_stash(self) -> bool {
        self >= GitVersion(2, 35, 0)
    }
}

impl GitVersion {
    /// `git worktree list --porcelain -z` exists from Git 2.36 on.
    pub fn worktree_list_nul(self) -> bool {
        self >= GitVersion(2, 36, 0)
    }

    /// Upstream Git honors `GIT_NO_LAZY_FETCH` from 2.45 on; older Git may fetch missing objects.
    pub fn stops_lazy_fetch(self) -> bool {
        self >= GitVersion(2, 45, 0)
    }
}

/// Git output as text, with each byte that isn't UTF-8 written as `\xNN`. Ref names can't hold
/// a backslash, so two different ref names never read the same, as they can with `�`.
pub(crate) fn escape_non_utf8(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        for b in chunk.invalid() {
            text.push_str(&format!("\\x{b:02x}"));
        }
    }
    text
}

/// A path Git printed, as raw bytes. Git for Windows prints UTF-8.
pub(crate) fn path_from_bytes(bytes: &[u8]) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::path::PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        std::path::PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

impl fmt::Display for GitVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("couldn't run git: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("`git {args}` failed ({status}): {stderr}")]
    Failed {
        args: String,
        status: String,
        stderr: String,
    },
    #[error("`git {args}` timed out after {}s", after.as_secs_f64())]
    TimedOut { args: String, after: Duration },
    #[error("`git {args}` was cancelled")]
    Cancelled { args: String },
    #[error("couldn't read the Git version from {0:?}")]
    UnknownVersion(String),
    #[error("Git {0} is too old; reposafe needs Git {MIN_VERSION} or newer")]
    TooOld(GitVersion),
}

impl GitError {
    /// Git's own message, for showing to the user in full.
    pub fn git_message(&self) -> String {
        match self {
            GitError::Failed { stderr, .. } => stderr.trim().to_string(),
            other => other.to_string(),
        }
    }
}

/// Runs read-only `git` commands. Every call reposafe makes goes through [`Git::run`].
#[derive(Debug, Clone)]
pub struct Git {
    version: GitVersion,
    calls: Arc<AtomicU64>,
    /// Sets `GIT_NO_LAZY_FETCH` on every call. Only fixtures turn it off.
    no_lazy_fetch: bool,
    /// Kills running calls and refuses new ones once fired.
    cancel: Cancel,
}

impl Git {
    /// Finds `git` on `PATH` and checks that it is at least [`MIN_VERSION`].
    pub fn detect() -> Result<Self, GitError> {
        let mut git = Self {
            version: GitVersion(0, 0, 0),
            calls: Arc::default(),
            no_lazy_fetch: true,
            cancel: Cancel::default(),
        };
        let out = git.exec(None, ["version"], Call::default())?;
        let text = String::from_utf8_lossy(&out).trim().to_string();
        let version = GitVersion::parse(&text).ok_or(GitError::UnknownVersion(text))?;
        if version < MIN_VERSION {
            return Err(GitError::TooOld(version));
        }
        git.version = version;
        Ok(git)
    }

    /// Treats the installed Git as `version`, so tests can exercise fallbacks for older Git.
    pub fn assume_version(mut self, version: GitVersion) -> Self {
        self.version = version;
        self
    }

    /// Leaves out `GIT_NO_LAZY_FETCH`, which upstream Git before 2.45 ignores, so tests can
    /// reproduce such Git with a newer one.
    #[cfg(feature = "fixture")]
    pub fn without_no_lazy_fetch(mut self) -> Self {
        self.no_lazy_fetch = false;
        self
    }

    /// This Git, sharing the call count, with its calls stopped when `cancel` fires: running
    /// ones are killed and new ones fail with [`GitError::Cancelled`].
    pub fn with_cancel(&self, cancel: Cancel) -> Self {
        Self {
            cancel,
            ..self.clone()
        }
    }

    pub fn cancel_signal(&self) -> &Cancel {
        &self.cancel
    }

    pub fn version(&self) -> GitVersion {
        self.version
    }

    /// Number of git processes started so far, including the version check.
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }

    /// Runs `git <args>` in `repo` and returns stdout. A non-zero exit is an error carrying stderr.
    pub fn run<I, S>(&self, repo: &Path, args: I) -> Result<Vec<u8>, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.exec(Some(repo), args, Call::default())
    }

    /// Like [`Git::run`], with `input` written to the command's stdin.
    pub fn run_with_input<I, S>(
        &self,
        repo: &Path,
        args: I,
        input: &[u8],
    ) -> Result<Vec<u8>, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.exec(
            Some(repo),
            args,
            Call {
                input: Some(input),
                ..Call::default()
            },
        )
    }

    /// Like [`Git::run`] with extra environment variables, killing the call after `timeout`.
    ///
    /// On Unix the call gets its own process group, so helpers such as `ssh` die with it.
    pub(crate) fn run_with_timeout<I, S>(
        &self,
        dir: &Path,
        args: I,
        env: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Vec<u8>, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.exec(
            Some(dir),
            args,
            Call {
                env,
                timeout: Some(timeout),
                ..Call::default()
            },
        )
    }

    fn exec<I, S>(&self, repo: Option<&Path>, args: I, call: Call) -> Result<Vec<u8>, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<_> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let mut cmd = Command::new("git");
        cmd.arg("-c")
            .arg("core.fsmonitor=false")
            .args(&args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            // `git replace` can make a commit's history look pushed; read the real objects.
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            // So can a legacy `info/grafts` file. Git for Windows opens `/dev/null` as `nul`.
            .env("GIT_GRAFT_FILE", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .envs(call.env.iter().copied())
            .stdin(if call.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // A partial clone would otherwise fetch the objects reposafe looks up. Set it whatever
        // the version: some distributions backport it, such as Debian's Git 2.39.
        if self.no_lazy_fetch {
            cmd.env("GIT_NO_LAZY_FETCH", "1");
        }
        for var in REPO_OVERRIDE_VARS {
            cmd.env_remove(var);
        }
        if let Some(repo) = repo {
            cmd.current_dir(repo);
            // Stop Git from walking up into an enclosing repo when this one is broken.
            if let Some(parent) = repo.parent().filter(|p| !p.as_os_str().is_empty()) {
                cmd.env("GIT_CEILING_DIRECTORIES", parent);
            }
        }

        let shown = args
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        if self.cancel.is_cancelled() {
            return Err(GitError::Cancelled { args: shown });
        }
        self.calls.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(repo = ?repo, args = %shown, "git");
        let watched = call.timeout.is_some() || self.cancel.can_fire();
        let waited = if watched {
            spawn_watched(&mut cmd, call.input, call.timeout, &self.cancel)
        } else {
            spawn_and_wait(&mut cmd, call.input).map(Waited::Done)
        }
        .inspect_err(|err| {
            tracing::error!(repo = ?repo, args = %shown, %err, "couldn't run git");
        })?;
        let output = match waited {
            Waited::Done(output) => output,
            Waited::TimedOut => {
                let after = call.timeout.unwrap_or_default();
                tracing::warn!(repo = ?repo, args = %shown, ?after, "git call timed out");
                return Err(GitError::TimedOut { args: shown, after });
            }
            Waited::Cancelled => {
                tracing::debug!(repo = ?repo, args = %shown, "git call cancelled");
                return Err(GitError::Cancelled { args: shown });
            }
        };
        if output.status.success() {
            return Ok(output.stdout);
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        tracing::warn!(repo = ?repo, args = %shown, status = %output.status, %stderr, "git call failed");
        Err(GitError::Failed {
            args: shown,
            status: output.status.to_string(),
            stderr,
        })
    }
}

#[derive(Default)]
struct Call<'a> {
    input: Option<&'a [u8]>,
    env: &'a [(&'a str, &'a str)],
    timeout: Option<Duration>,
}

enum Waited {
    Done(Output),
    TimedOut,
    Cancelled,
}

/// Runs `cmd` and returns its output, or `None` after killing it when `timeout` passes first.
#[cfg(all(test, unix))]
fn spawn_with_timeout(cmd: &mut Command, timeout: Duration) -> std::io::Result<Option<Output>> {
    spawn_watched(cmd, None, Some(timeout), &Cancel::default()).map(|w| match w {
        Waited::Done(output) => Some(output),
        _ => None,
    })
}

/// Runs `cmd` with `input` on its stdin and returns its output, killing it when `timeout`
/// passes or `cancel` fires first.
///
/// Waits for stdout and stderr to close rather than for the process, because only reader
/// threads can wait with a deadline. The kill reaches every process the call started, such as
/// `git-remote-https` or `ssh`: on Unix the call's process group, on Windows its job object.
/// Otherwise a helper waiting on a silent server would live on and keep the pipes open.
fn spawn_watched(
    cmd: &mut Command,
    input: Option<&[u8]>,
    timeout: Option<Duration>,
    cancel: &Cancel,
) -> std::io::Result<Waited> {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        cmd,
        windows_sys::Win32::System::Threading::CREATE_SUSPENDED,
    );
    let deadline = match timeout {
        Some(timeout) => Some(Instant::now().checked_add(timeout).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("a timeout of {timeout:?} is too long for this system's clock"),
            )
        })?),
        None => None,
    };
    // How often a cancel is noticed.
    const TICK: Duration = Duration::from_millis(50);
    // Why the call must stop now, if it must.
    let stop = || {
        if cancel.is_cancelled() {
            Some(Waited::Cancelled)
        } else if deadline.is_some_and(|d| Instant::now() >= d) {
            Some(Waited::TimedOut)
        } else {
            None
        }
    };
    let next_wake = || {
        let tick = Instant::now() + TICK;
        deadline.map_or(tick, |d| d.min(tick))
    };
    let mut child = cmd.spawn()?;
    // Dropped on return, which ends anything the call left running.
    #[cfg(windows)]
    let _job = match job::Job::start(&child) {
        Ok(job) => job,
        Err(err) => {
            kill_tree(&mut child);
            return Err(err);
        }
    };
    let (tx, rx) = crossbeam_channel::bounded(2);
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>, is_stdout: bool| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let result = pipe.map_or(Ok(0), |mut p| p.read_to_end(&mut buf));
            let _ = tx.send((is_stdout, result.map(|_| buf)));
        });
    };
    // Its own thread, so a large output can't deadlock against a large input. Killing the
    // process breaks the pipe, which ends the thread.
    let writer = match (input, child.stdin.take()) {
        (Some(input), Some(mut stdin)) => {
            let input = input.to_vec();
            Some(std::thread::spawn(move || stdin.write_all(&input)))
        }
        _ => None,
    };
    read(child.stdout.take().map(|p| Box::new(p) as _), true);
    read(child.stderr.take().map(|p| Box::new(p) as _), false);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut open = 2;
    while open > 0 {
        match rx.recv_deadline(next_wake()) {
            Ok((true, out)) => (stdout, open) = (out?, open - 1),
            Ok((false, out)) => (stderr, open) = (out?, open - 1),
            Err(_) => {
                if let Some(why) = stop() {
                    kill_tree(&mut child);
                    return Ok(why);
                }
            }
        }
    }
    // Closing its output doesn't end a process, so the wait has the same deadline.
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if let Some(why) = stop() {
            kill_tree(&mut child);
            return Ok(why);
        }
        std::thread::sleep(pause.min(next_wake().saturating_duration_since(Instant::now())));
        pause = (pause * 2).min(Duration::from_millis(20));
    };
    if let Some(Ok(Err(err))) = writer.map(std::thread::JoinHandle::join) {
        // Git may exit before reading everything, such as on an error it reports itself.
        if err.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(err);
        }
    }
    Ok(Waited::Done(Output {
        status,
        stdout,
        stderr,
    }))
}

/// Kills `git`. On Unix, also its process group; on Windows the job ends the rest when dropped.
fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: plain syscall; the group is the one `process_group(0)` created for this child.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
mod job {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    /// A job object holding a call and every process it starts. Closing it, on drop, ends them.
    pub(super) struct Job(HANDLE);

    impl Job {
        /// Puts `child`, started with `CREATE_SUSPENDED`, in a new job and then lets it run, so
        /// nothing it starts can escape the job. Without a job the child still runs, and a
        /// helper may then outlive a timeout.
        pub(super) fn start(child: &Child) -> io::Result<Option<Job>> {
            let job = Job::assign(child)
                .inspect_err(|err| {
                    tracing::warn!(%err, "couldn't put git in a job; a helper may outlive a timeout")
                })
                .ok();
            resume(child.id())?;
            Ok(job)
        }

        fn assign(child: &Child) -> io::Result<Job> {
            // SAFETY: plain Win32 calls on a handle this function owns and the child's handle,
            // which outlives them.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let job = Job(handle);
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if set == 0 || AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(job)
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateJobObjectW and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Resumes the threads of the suspended process `pid`: its main thread, the only one.
    fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: plain Win32 calls; every handle opened here is closed here.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut entry = THREADENTRY32 {
                dwSize: size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            let mut resumed = false;
            let mut more = Thread32First(snapshot, &mut entry);
            while more != 0 {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        resumed |= ResumeThread(thread) != u32::MAX;
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
            if resumed {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "couldn't resume git (process {pid})"
                )))
            }
        }
    }
}

/// Writes stdin on its own thread so a large output can't deadlock against a large input.
fn spawn_and_wait(cmd: &mut Command, input: Option<&[u8]>) -> std::io::Result<Output> {
    let mut child = cmd.spawn()?;
    let Some(input) = input else {
        return child.wait_with_output();
    };
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output()?;
    match writer.join() {
        // Git may exit before reading everything, such as on an error it reports itself.
        Ok(Err(err)) if err.kind() != std::io::ErrorKind::BrokenPipe => Err(err),
        _ => Ok(output),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_timeout_covers_a_process_that_closes_its_output_and_keeps_running() {
        let start = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec >&- 2>&-; sleep 30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = spawn_with_timeout(&mut cmd, Duration::from_millis(500)).unwrap();
        assert!(out.is_none(), "{out:?}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn parses_version_strings() {
        assert_eq!(
            GitVersion::parse("git version 2.55.0\n"),
            Some(GitVersion(2, 55, 0))
        );
        assert_eq!(
            GitVersion::parse("git version 2.45.1.windows.1"),
            Some(GitVersion(2, 45, 1))
        );
        assert_eq!(
            GitVersion::parse("git version 2.39.3 (Apple Git-146)"),
            Some(GitVersion(2, 39, 3))
        );
        assert_eq!(
            GitVersion::parse("git version 2.30"),
            Some(GitVersion(2, 30, 0))
        );
        assert_eq!(GitVersion::parse("nonsense"), None);
    }

    #[test]
    fn timed_call_is_killed_when_the_server_never_answers() {
        crate::fixture::within(crate::fixture::TEST_LIMIT, || {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/x.git", listener.local_addr().unwrap());
            let git = Git::detect().unwrap();
            let start = std::time::Instant::now();
            let err = git
                .run_with_timeout(
                    &std::env::temp_dir(),
                    ["ls-remote", "--", &url],
                    &[],
                    Duration::from_millis(500),
                )
                .unwrap_err();
            assert!(matches!(err, GitError::TimedOut { .. }), "{err}");
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "{:?}",
                start.elapsed()
            );
        });
    }

    #[test]
    fn timed_call_returns_output_and_failures_like_run() {
        crate::fixture::within(crate::fixture::TEST_LIMIT, || {
            let git = Git::detect().unwrap();
            let dir = std::env::temp_dir();
            let out = git
                .run_with_timeout(&dir, ["version"], &[], Duration::from_secs(10))
                .unwrap();
            assert!(String::from_utf8_lossy(&out).starts_with("git version"));
            let err = git
                .run_with_timeout(
                    &dir,
                    ["ls-remote", "--", "/nonexistent/reposafe.git"],
                    &[("GIT_TERMINAL_PROMPT", "0")],
                    Duration::from_secs(10),
                )
                .unwrap_err();
            assert!(matches!(err, GitError::Failed { .. }), "{err}");
        });
    }

    #[test]
    fn minimum_version_boundary() {
        assert!(GitVersion(2, 29, 9) < MIN_VERSION);
        assert!(GitVersion(2, 30, 0) >= MIN_VERSION);
        assert!(GitVersion(10, 0, 0) >= MIN_VERSION);
    }
}
