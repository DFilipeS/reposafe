//! Remotes that are folders on the same disk as the repo, which the same failure would take.

use std::io;
use std::path::{Path, PathBuf};

use crate::config::Remote;
use crate::model::{Finding, FindingKind, Level};

pub(crate) fn findings(repo: &Path, remotes: &[Remote]) -> Vec<Finding> {
    let mut findings = Vec::new();
    for remote in remotes {
        for url in remote.all_urls() {
            let Some(target) = local_path(url, repo) else {
                continue;
            };
            let message = match same_filesystem(repo, &target) {
                Ok(true) => format!(
                    "Remote {} is a folder on the same disk as this repo",
                    remote.name
                ),
                Ok(false) => continue,
                Err(err) if err.kind() == io::ErrorKind::NotFound => format!(
                    "Remote {} points to a folder that doesn't exist",
                    remote.name
                ),
                Err(err) => {
                    tracing::warn!(url, %err, "couldn't compare remote's disk");
                    format!(
                        "Remote {} is a folder reposafe couldn't read: {err}",
                        remote.name
                    )
                }
            };
            findings.push(
                Finding::new(FindingKind::LocalRemote, Level::AtRisk, message)
                    .details(vec![url.to_string()])
                    .evidence("git remote -v"),
            );
        }
    }
    findings
}

/// The folder a remote URL names, or `None` for a network URL.
pub(crate) fn local_path(url: &str, repo: &Path) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("file://") {
        let path = percent_decode(rest);
        let path = if path.starts_with('/') {
            path
        } else if cfg!(windows) {
            // `file://server/share` is a network share on Windows.
            let path = path.strip_prefix("localhost").unwrap_or(&path);
            if !path.starts_with('/') {
                return Some(PathBuf::from(format!("//{path}")));
            }
            path.to_string()
        } else {
            // Git on Unix ignores the host, such as `127.0.0.1`, and uses the path after it.
            path[path.find('/')?..].to_string()
        };
        let path = match path.as_bytes() {
            [b'/', drive, b':', ..] if cfg!(windows) && drive.is_ascii_alphabetic() => &path[1..],
            _ => &path,
        };
        return Some(PathBuf::from(path));
    }
    if url.contains("://") {
        return None;
    }
    // Git reads `host:path` as SSH when the colon comes before any slash.
    if let Some(colon) = url.find(':') {
        let before = &url[..colon];
        let drive =
            cfg!(windows) && before.len() == 1 && before.as_bytes()[0].is_ascii_alphabetic();
        if !before.contains(['/', '\\']) && !drive {
            return None;
        }
    }
    Some(repo.join(url))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(unix)]
fn same_filesystem(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(a)?.dev() == std::fs::metadata(b)?.dev())
}

/// Compares drive letters or network shares. A volume mounted into a folder counts as its parent.
#[cfg(windows)]
fn same_filesystem(a: &Path, b: &Path) -> io::Result<bool> {
    use std::path::Component;
    let volume = |p: &Path| -> io::Result<String> {
        match std::fs::canonicalize(p)?.components().next() {
            Some(Component::Prefix(prefix)) => {
                Ok(prefix.as_os_str().to_string_lossy().to_lowercase())
            }
            _ => Ok(String::new()),
        }
    };
    Ok(volume(a)? == volume(b)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_folders_from_network_urls() {
        let repo = Path::new("/home/me/app");
        for url in [
            "https://github.com/me/app.git",
            "ssh://host/srv/app.git",
            "git@github.com:me/app.git",
            "host:app.git",
        ] {
            assert_eq!(local_path(url, repo), None, "{url}");
        }
        assert_eq!(
            local_path("../backup.git", repo),
            Some(repo.join("../backup.git"))
        );
        assert_eq!(local_path("./a:b", repo), Some(repo.join("./a:b")));
        #[cfg(unix)]
        {
            assert_eq!(
                local_path("file:///mnt/my%20disk/app.git", repo),
                Some(PathBuf::from("/mnt/my disk/app.git"))
            );
            for host in ["localhost", "127.0.0.1", "server"] {
                assert_eq!(
                    local_path(&format!("file://{host}/srv/app.git"), repo),
                    Some(PathBuf::from("/srv/app.git"))
                );
            }
            assert_eq!(
                local_path("/srv/app.git", repo),
                Some(PathBuf::from("/srv/app.git"))
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(
                local_path("file:///D:/backup/app.git", repo),
                Some(PathBuf::from("D:/backup/app.git"))
            );
            assert_eq!(
                local_path(r"D:\backup\app.git", repo),
                Some(PathBuf::from(r"D:\backup\app.git"))
            );
        }
    }
}
