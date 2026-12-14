//! Acknowledgements: findings the user has seen and accepts, from `[[acknowledge]]` entries.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{env, fs, io};

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};

use crate::model::{FindingKind, RepoReport};
use crate::settings::{Settings, SettingsError};
use crate::walk::same_path;

/// An `[[acknowledge]]` entry: the user has seen these findings on this repo and accepts them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acknowledgement {
    pub path: PathBuf,
    /// `"all"` was listed: covers every kind except `unreadable`.
    pub all: bool,
    /// Kinds named one by one.
    pub kinds: Vec<FindingKind>,
    pub reason: String,
}

impl Acknowledgement {
    /// Whether this entry covers findings of `kind`. `unreadable` means reposafe couldn't check
    /// the repo at all, so only naming it explicitly covers it.
    pub fn covers(&self, kind: FindingKind) -> bool {
        self.kinds.contains(&kind) || (self.all && kind != FindingKind::Unreadable)
    }
}

/// Marks the findings that `entries` cover as acknowledged and recomputes each verdict.
///
/// An entry applies to the one repo at its path, compared after canonicalizing both (and
/// ignoring case on Windows). Returns the entries that matched no report.
pub fn apply_acknowledgements<'a>(
    reports: &mut [RepoReport],
    entries: &'a [Acknowledgement],
) -> Vec<&'a Acknowledgement> {
    if entries.is_empty() {
        return Vec::new();
    }
    let wanted: Vec<PathBuf> = entries.iter().map(|e| canonical(&e.path)).collect();
    let mut matched = vec![false; entries.len()];
    for report in reports.iter_mut() {
        let path = canonical(&report.path);
        let mut changed = false;
        for (index, entry) in entries.iter().enumerate() {
            if !same_path(&wanted[index], &path) {
                continue;
            }
            matched[index] = true;
            for finding in &mut report.findings {
                if finding.acknowledged.is_none() && entry.covers(finding.kind) {
                    tracing::debug!(repo = %report.path.display(), kind = %finding.kind, "acknowledged");
                    finding.acknowledged = Some(entry.reason.clone());
                    changed = true;
                }
            }
        }
        if changed {
            report.update_verdict();
        }
    }
    entries
        .iter()
        .zip(matched)
        .filter(|(_, matched)| !matched)
        .map(|(entry, _)| entry)
        .collect()
}

fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// How long to wait in all when Windows reports the config file busy.
const RETRY_FOR: std::time::Duration = std::time::Duration::from_millis(2500);

/// The waits between attempts: doubling from 10 ms, adding up to [`RETRY_FOR`].
fn retry_waits() -> impl Iterator<Item = std::time::Duration> {
    let (mut wait, mut left) = (std::time::Duration::from_millis(10), RETRY_FOR);
    std::iter::from_fn(move || {
        let this = wait.min(left);
        left -= this;
        wait *= 2;
        (!this.is_zero()).then_some(this)
    })
}

/// Moves `temp` over `target`. On Windows the move fails with "access denied" while another
/// program, such as a virus scanner, still has `target` open, so it is retried there for up to
/// [`RETRY_FOR`] in all.
fn replace_file(temp: &Path, target: &Path) -> io::Result<()> {
    let mut waits = retry_waits();
    loop {
        let err = match fs::rename(temp, target) {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        let busy = cfg!(windows) && err.kind() == io::ErrorKind::PermissionDenied;
        let Some(wait) = busy.then(|| waits.next()).flatten() else {
            return Err(err);
        };
        tracing::debug!(file = %target.display(), %err, ?wait, "file busy, retrying");
        std::thread::sleep(wait);
    }
}

/// Appends `entry` to the `[[acknowledge]]` list in `file`, creating the file if needed and
/// keeping the user's comments and formatting. Refuses a file that doesn't parse as settings,
/// and an entry that wouldn't read back as valid.
///
/// Holds an OS lock on `<file>.lock` from reading the file until the new one replaces it, so
/// appends from several threads or processes, such as two app windows, never lose one another.
pub fn append_acknowledgement(file: &Path, entry: &Acknowledgement) -> Result<(), SettingsError> {
    let write_error = |source| SettingsError::Write {
        file: file.to_path_buf(),
        source,
    };
    // A config file kept in a dotfiles repo is often a symlink; write to what it points at.
    let target = canonical(file);
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir).map_err(write_error)?;
    }
    let mut lock_name = target.file_name().unwrap_or_default().to_os_string();
    lock_name.push(".lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(target.with_file_name(lock_name))
        .map_err(write_error)?;
    lock.lock().map_err(write_error)?;
    let source = match fs::read_to_string(&target) {
        Ok(source) => source,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(SettingsError::Read {
                file: file.to_path_buf(),
                source,
            });
        }
    };
    let home = env::home_dir();
    Settings::parse(&source, file, home.as_deref())?;

    let path = entry.path.to_str().ok_or_else(|| {
        write_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the repo path isn't valid UTF-8",
        ))
    })?;
    let mut findings = Array::new();
    if entry.all {
        findings.push("all");
    }
    for kind in &entry.kinds {
        findings.push(kind.as_str());
    }
    let mut table = Table::new();
    table.insert("path", value(path));
    table.insert("findings", value(findings));
    table.insert("reason", value(entry.reason.as_str()));
    let mut tables = ArrayOfTables::new();
    tables.push(table);
    let mut block = DocumentMut::new();
    block.insert("acknowledge", Item::ArrayOfTables(tables));

    // Add the new entry as text after everything already there, so the user's file stays as is.
    let crlf = source.contains("\r\n");
    let blank_lines_needed = if source.is_empty() {
        0
    } else {
        let newlines = source
            .chars()
            .rev()
            .take_while(|c| matches!(c, '\n' | '\r'))
            .filter(|c| *c == '\n')
            .count();
        2 - newlines.min(2)
    };
    let mut updated = source.clone();
    updated.extend(std::iter::repeat_n(
        if crlf { "\r\n" } else { "\n" },
        blank_lines_needed,
    ));
    let block = block.to_string();
    updated.push_str(&if crlf {
        block.replace('\n', "\r\n")
    } else {
        block
    });
    Settings::parse(&updated, file, home.as_deref())?;

    static TEMP_FILES: AtomicU64 = AtomicU64::new(0);
    let mut temp_name = target.file_name().unwrap_or_default().to_os_string();
    temp_name.push(format!(
        ".reposafe-tmp-{}-{}",
        std::process::id(),
        TEMP_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = target.with_file_name(temp_name);
    let result = fs::write(&temp, &updated)
        .and_then(|()| match fs::metadata(&target) {
            Ok(meta) => fs::set_permissions(&temp, meta.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| replace_file(&temp, &target));
    if let Err(err) = result {
        let _ = fs::remove_file(&temp);
        tracing::warn!(file = %target.display(), %err, "couldn't save the acknowledgement");
        return Err(write_error(err));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_busy_file_retries_add_up_to_the_stated_total() {
        let waits: Vec<_> = retry_waits().collect();
        assert_eq!(waits.iter().sum::<std::time::Duration>(), RETRY_FOR);
        assert_eq!(RETRY_FOR, std::time::Duration::from_millis(2500));
        assert_eq!(waits[0], std::time::Duration::from_millis(10));
    }
}
