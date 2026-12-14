use std::ffi::OsStr;
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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
}

impl Git {
    /// Finds `git` on `PATH` and checks that it is at least [`MIN_VERSION`].
    pub fn detect() -> Result<Self, GitError> {
        let mut git = Self {
            version: GitVersion(0, 0, 0),
            calls: Arc::default(),
        };
        let out = git.exec(None, ["version"], None)?;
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
        self.exec(Some(repo), args, None)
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
        self.exec(Some(repo), args, Some(input))
    }

    fn exec<I, S>(
        &self,
        repo: Option<&Path>,
        args: I,
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>, GitError>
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
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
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
        self.calls.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(repo = ?repo, args = %shown, "git");
        let output = spawn_and_wait(&mut cmd, input).inspect_err(|err| {
            tracing::error!(repo = ?repo, args = %shown, %err, "couldn't run git");
        })?;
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
    fn minimum_version_boundary() {
        assert!(GitVersion(2, 29, 9) < MIN_VERSION);
        assert!(GitVersion(2, 30, 0) >= MIN_VERSION);
        assert!(GitVersion(10, 0, 0) >= MIN_VERSION);
    }
}
