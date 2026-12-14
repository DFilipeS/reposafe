//! Reads the index file directly, so repos with no hidden files or submodules cost no git call.

use std::path::Path;

const ASSUME_UNCHANGED: u16 = 0x8000;
const EXTENDED: u16 = 0x4000;
const SKIP_WORKTREE: u16 = 0x4000;
const GITLINK: u32 = 0o160000;

/// Whether any index entry might be marked assume-unchanged or skip-worktree, or be a gitlink.
///
/// Answers yes when it can't tell, such as for a split index, so the caller asks Git.
pub(crate) fn needs_listing(index: &Path, hash_len: usize) -> bool {
    match std::fs::read(index) {
        Ok(data) => scan(&data, hash_len).unwrap_or(true),
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

fn scan(data: &[u8], hash_len: usize) -> Option<bool> {
    if data.get(..4)? != b"DIRC" {
        return None;
    }
    let version = be32(data, 4)?;
    let count = be32(data, 8)?;
    let mut pos = 12;
    for _ in 0..count {
        let start = pos;
        // ctime, mtime, dev, ino, mode, uid, gid, size: 40 bytes, then the object ID.
        let flags_at = pos + 40 + hash_len;
        let flags = be16(data, flags_at)?;
        if flags & ASSUME_UNCHANGED != 0 || be32(data, start + 24)? == GITLINK {
            return Some(true);
        }
        let mut path_at = flags_at + 2;
        if flags & EXTENDED != 0 {
            if be16(data, path_at)? & SKIP_WORKTREE != 0 {
                return Some(true);
            }
            path_at += 2;
        }
        if version >= 4 {
            // A varint saying how much of the previous path to reuse, then the rest.
            while data.get(path_at)? & 0x80 != 0 {
                path_at += 1;
            }
            path_at += 1;
        }
        let path_len = data.get(path_at..)?.iter().position(|b| *b == 0)?;
        pos = if version >= 4 {
            path_at + path_len + 1
        } else {
            // Entries are NUL-padded to a multiple of 8 bytes.
            start + ((path_at - start + path_len + 8) & !7)
        };
    }
    while pos + 8 <= data.len().checked_sub(hash_len)? {
        // A split index keeps most entries, and their flags, in another file.
        if data.get(pos..pos + 4)? == b"link" {
            return None;
        }
        pos += 8 + be32(data, pos + 4)? as usize;
    }
    Some(false)
}

fn be16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}
