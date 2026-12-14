//! Builds real Git repositories in temp folders for tests and benchmarks. Needs no internet:
//! remotes are local bare repos kept outside the scanned folder, served over HTTP on 127.0.0.1.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tempfile::TempDir;

/// The URL a fixture repo uses for the bare repo at `path`: the test [`server`], so reposafe
/// sees a server rather than a folder on the same disk. [`git`] rewrites it to the folder, so
/// pushes don't need the server.
pub fn fixture_url(path: &Path) -> String {
    server().url(path)
}

/// Runs `git` for building fixtures and panics if it fails. Not for scanning: this one writes.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let rewrite = format!("url.file:///.insteadOf={}", server().base);
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "core.autocrlf=false",
            "-c",
            &rewrite,
        ])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Writes `contents` to `rel` inside `dir`, creating folders.
pub fn write(dir: &Path, rel: &str, contents: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// A temp folder with a `scan` folder to point reposafe at and a `remotes` folder outside it.
pub struct Fixture {
    _dir: TempDir,
    pub scan_root: PathBuf,
    pub remotes: PathBuf,
}

impl Default for Fixture {
    fn default() -> Self {
        Self::new()
    }
}

impl Fixture {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let scan_root = base.join("scan");
        let remotes = base.join("remotes");
        fs::create_dir_all(&scan_root).unwrap();
        fs::create_dir_all(&remotes).unwrap();
        Self {
            _dir: dir,
            scan_root,
            remotes,
        }
    }

    /// A repo at `rel` (`/`-separated) with one commit and no remote.
    pub fn local_repo(&self, rel: &str) -> PathBuf {
        let path = rel
            .split('/')
            .fold(self.scan_root.clone(), |p, c| p.join(c));
        fs::create_dir_all(&path).unwrap();
        git(&path, &["init", "-q"]);
        write(&path, "README.md", "hello\n");
        git(&path, &["add", "README.md"]);
        git(&path, &["commit", "-q", "-m", "initial"]);
        path
    }

    /// A repo at `rel` with one commit, pushed to its own bare `origin` outside the scanned folder.
    pub fn repo(&self, rel: &str) -> PathBuf {
        let path = self.local_repo(rel);
        let remote = self
            .remotes
            .join(format!("{}.git", rel.replace(['/', '\\'], "_")));
        git(
            &self.remotes,
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        git(&path, &["remote", "add", "origin", &fixture_url(&remote)]);
        git(&path, &["push", "-q", "-u", "origin", "main"]);
        path
    }
}

/// A Git smart-HTTP server on 127.0.0.1 for this process, serving bare repos by absolute path
/// through `git http-backend`. URLs under `/needs-password/` answer 401, like a server that wants a
/// password. URLs under `/dumb/` serve the repo's files as they are, like a static web server
/// that only speaks Git's dumb HTTP protocol.
pub struct Server {
    base: String,
    advertisements: Mutex<HashMap<String, usize>>,
}

/// The process-wide test server, started on first use.
pub fn server() -> &'static Server {
    static SERVER: OnceLock<&'static Server> = OnceLock::new();
    SERVER.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server: &'static Server = Box::leak(Box::new(Server {
            base: format!("http://{}/", listener.local_addr().unwrap()),
            advertisements: Mutex::default(),
        }));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    if let Err(err) = server.serve(stream) {
                        eprintln!("fixture server: {err}");
                    }
                });
            }
        });
        server
    })
}

impl Server {
    /// The URL for the bare repo at `path`.
    pub fn url(&self, path: &Path) -> String {
        format!("{}{}", self.base, url_path(path))
    }

    /// A dumb-HTTP URL for the bare repo at `path`; run `git update-server-info` in it first.
    pub fn dumb_url(&self, path: &Path) -> String {
        format!("{}dumb/{}", self.base, url_path(path))
    }

    /// A URL for the bare repo at `path` that refuses every request with 401.
    pub fn private_url(&self, path: &Path) -> String {
        format!("{}needs-password/{}", self.base, url_path(path))
    }

    /// How many times a client asked for the refs of the repo at `path`, as `ls-remote` does once.
    pub fn ref_requests(&self, path: &Path) -> usize {
        let key = url_path(path);
        self.advertisements
            .lock()
            .unwrap()
            .get(&key)
            .copied()
            .unwrap_or(0)
    }

    fn serve(&self, stream: TcpStream) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let mut parts = line.split_whitespace();
        let (method, target) = (
            parts.next().unwrap_or("").to_string(),
            parts.next().unwrap_or("").to_string(),
        );
        let mut headers = HashMap::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((k, v)) = header.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let length: usize = headers
            .get("content-length")
            .and_then(|l| l.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;

        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let path = percent_decode(path);
        let mut stream = stream;
        if path.starts_with("/needs-password/") {
            return stream.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"fixture\"\r\n\
                  Content-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        if let Some(file) = path.strip_prefix("/dumb/") {
            let file = if cfg!(windows) {
                PathBuf::from(file)
            } else {
                PathBuf::from(format!("/{file}"))
            };
            return match std::fs::read(&file) {
                Ok(body) => {
                    stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )?;
                    stream.write_all(&body)
                }
                Err(_) => stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
            };
        }
        let Some((repo, service)) = ["/info/refs", "/git-upload-pack"]
            .iter()
            .find_map(|s| path.strip_suffix(s).map(|r| (r.to_string(), *s)))
        else {
            return stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        };
        let repo_key = repo.trim_start_matches('/').to_string();
        if service == "/info/refs" {
            *self
                .advertisements
                .lock()
                .unwrap()
                .entry(repo_key.clone())
                .or_default() += 1;
        }
        let repo_path = if cfg!(windows) {
            PathBuf::from(&repo_key)
        } else {
            PathBuf::from(format!("/{repo_key}"))
        };
        let name = repo_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let root = repo_path.parent().unwrap_or(Path::new("/"));
        let mut cmd = Command::new("git");
        cmd.arg("http-backend")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("PATH_INFO", format!("/{name}{service}"))
            .env("QUERY_STRING", query)
            .env("REQUEST_METHOD", &method)
            .env("CONTENT_LENGTH", length.to_string())
            .env(
                "CONTENT_TYPE",
                headers.get("content-type").map_or("", String::as_str),
            )
            .env_remove("GIT_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (header, var) in [
            ("git-protocol", "HTTP_GIT_PROTOCOL"),
            ("content-encoding", "HTTP_CONTENT_ENCODING"),
        ] {
            if let Some(value) = headers.get(header) {
                cmd.env(var, value);
            }
        }
        let mut child = cmd.spawn()?;
        child.stdin.take().unwrap().write_all(&body)?;
        let out = child.wait_with_output()?.stdout;
        let split = out
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| (i, i + 4))
            .or_else(|| {
                out.windows(2)
                    .position(|w| w == b"\n\n")
                    .map(|i| (i, i + 2))
            })
            .unwrap_or((0, 0));
        let cgi_headers = String::from_utf8_lossy(&out[..split.0]).into_owned();
        let mut status = "200 OK".to_string();
        let mut response = String::new();
        for header in cgi_headers.lines() {
            match header.split_once(':') {
                Some((k, v)) if k.eq_ignore_ascii_case("status") => status = v.trim().into(),
                Some(_) => response.push_str(&format!("{header}\r\n")),
                None => {}
            }
        }
        let body = &out[split.1..];
        stream.write_all(
            format!(
                "HTTP/1.1 {status}\r\n{response}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )?;
        stream.write_all(body)
    }
}

fn url_path(path: &Path) -> String {
    let path = path.to_str().unwrap().replace('\\', "/");
    path.trim_start_matches('/').replace(' ', "%20")
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A URL on 127.0.0.1 where nothing listens, so connecting fails at once.
pub fn refused_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}/gone.git")
}

/// A server that accepts connections and never answers, counting how many it holds at once.
pub struct Hang {
    pub base: String,
    open: Arc<AtomicUsize>,
    most: Arc<AtomicUsize>,
}

impl Default for Hang {
    fn default() -> Self {
        Self::new()
    }
}

impl Hang {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let open = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let (o, m) = (Arc::clone(&open), Arc::clone(&most));
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let now = o.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(now, Ordering::SeqCst);
                let o = Arc::clone(&o);
                std::thread::spawn(move || {
                    // Returns when the client gives up and closes the connection.
                    let _ = std::io::copy(&mut stream, &mut std::io::sink());
                    o.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Self { base, open, most }
    }

    /// Connections open now. A client that gave up but left a process connected still counts.
    pub fn open_now(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }

    /// The most connections held open at the same time so far.
    pub fn most_at_once(&self) -> usize {
        self.most.load(Ordering::SeqCst)
    }
}

/// How long any one network test may take before it fails instead of hanging the run.
pub const TEST_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

/// Runs `test` and panics if it takes longer than `limit`, so a hang fails fast. A test that
/// timed out leaves its thread behind; the test process ends with it.
pub fn within<T: Send + 'static>(
    limit: std::time::Duration,
    test: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let handle = std::thread::spawn(move || {
        let _ = tx.send(test());
    });
    match rx.recv_timeout(limit) {
        Ok(value) => value,
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => match handle.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => unreachable!("the test sent its result"),
        },
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
            panic!("test still running after {limit:?}; it hangs")
        }
    }
}
