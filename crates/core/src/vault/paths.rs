//! Path normalization, validation and filesystem-walking helpers.

use crate::index::Index;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
/// True for a dot-prefixed path component (`.assets`, `.hidden.md`, …).
pub(super) fn is_hidden(comp: &str) -> bool {
    comp.starts_with('.')
}

/// A note/folder path with a dot-prefixed component is hidden: it does
/// not appear in listings or search and cannot be created. Existing hidden
/// files keep working — they are read, saved, found by uuid and synced.
pub fn is_hidden_path(rel: &str) -> bool {
    rel.split('/').any(is_hidden)
}

/// Write `data` to `path` atomically AND durably: temp file in the same
/// directory, fsync, rename over the target, sync the directory. A crash or
/// power loss leaves the PREVIOUS file intact and the new content durable
/// (P1-8).
pub(super) fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    crate::fsutil::atomic_write(path, data)
}

/// Normalize a relative path: strip leading `/`, use `/` separators, forbid `..`.
pub fn normalize_rel_path(p: &str) -> Result<String> {
    let trimmed = p.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        bail!("empty path");
    }
    for comp in trimmed.split('/') {
        if comp == ".." {
            bail!("path component '..' not allowed: {p}");
        }
    }
    if !trimmed.ends_with(".md") {
        bail!("only .md notes are supported: {p}");
    }
    Ok(trimmed.to_string())
}

/// 0.5.9 / 0.5.10: validate a note path that a PEER sends in a sync update.
/// Unlike `normalize_rel_path` (lenient: it strips leading `/` for user-typed
/// paths), this one REJECTS — a peer path becomes a real file path in
/// `apply_update_peer` (note writes, remote deletes, moves), and an absolute
/// path or `..` component would reach outside the vault.
///
/// The rules are OS-agnostic: a path is rejected on EVERY OS if it would be
/// dangerous on the STRICTEST one (Windows). Honest peers always send
/// forward-slash, lowercase, reserved-name-free paths, so rejecting the
/// Windows-hostile forms costs nothing and closes the cross-platform gap.
///
/// Rules: non-empty, ≤4096 bytes, no control characters (R6), no backslash
/// (R1), not absolute (no leading `/`, no `C:`/`\\` form — R1/R2 cover the
/// Windows absolutes), every component non-empty and not `.`/`..`, no `:` in
/// any component (R2), no component ending in `.` or ` ` (R4), no reserved
/// dir (`.spidernotes`/`.assets`, case-insensitive — R5), no Windows reserved
/// device name (R3), and a `.md` suffix (the vault only ever indexes `.md`
/// notes, so an honest peer never sends anything else).
pub fn is_valid_peer_note_path(p: &str) -> bool {
    const MAX_LEN: usize = 4096;
    let t = p.trim();
    if t.is_empty() || t.len() > MAX_LEN {
        return false;
    }
    // R6: no control characters (U+0000-U+001F) — a NUL, newline or tab could
    // truncate or confuse a downstream path handler.
    if t.chars().any(|c| (c as u32) < 0x20) {
        return false;
    }
    // R1: no backslash anywhere. Honest peers always use '/'; on Windows '\'
    // is a path separator, so "a\..\x" and "\x" would be real traversal /
    // absolute paths there.
    if t.contains('\\') {
        return false;
    }
    if t.starts_with('/') {
        return false;
    }
    // Windows absolute path ("C:..." / "\\..."): the "\\" form is already
    // caught by R1, the "C:" form by R2 (any ':' in a component).
    if t.len() >= 2 && t.as_bytes()[1] == b':' {
        return false;
    }
    if !t.ends_with(".md") {
        return false;
    }
    for comp in t.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return false;
        }
        // R2: no ':' in any component (drive letters / drive-relative paths).
        if comp.contains(':') {
            return false;
        }
        // R4: no component ending in '.' or ' ' — Windows silently strips
        // trailing dots/spaces, so "a ./b.md" would land in "a/b.md" there.
        if matches!(comp.chars().last(), Some('.' | ' ')) {
            return false;
        }
        let lc = comp.to_ascii_lowercase();
        // R5: reserved dirs, case-insensitive (Windows paths are
        // case-insensitive, so ".SPIDERNOTES" is the same dir as ".spidernotes").
        if lc == ".spidernotes" || lc == ".assets" {
            return false;
        }
        // R3: Windows reserved device names (CON, PRN, AUX, NUL, COM1-9,
        // LPT1-9), with or without extension, case-insensitive. The stem is
        // the part before the first dot; a longer name (e.g. "connect") is
        // not reserved.
        let stem = lc.split('.').next().unwrap_or("");
        if is_windows_reserved_stem(stem) {
            return false;
        }
    }
    true
}

/// 0.5.10 (P1/R3): the part of a Windows file name before the first dot that
/// is a reserved device name (case-insensitive). Such a name cannot be used
/// as a file or directory on Windows, so a peer sending it is not an honest
/// cross-platform peer.
fn is_windows_reserved_stem(stem: &str) -> bool {
    const RESERVED: &[&str] = &[
        "con", "prn", "aux", "nul",
        "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9",
        "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
    ];
    RESERVED.contains(&stem)
}

/// 0.5.9: a full device id is the hex of a 32-byte ed25519 public key —
/// exactly 64 lowercase hex chars (`DeviceIdentity::id`).
pub fn is_valid_device_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// 0.5.9: a short device id (HLC tiebreak, shared-record key) is the first
/// 16 chars of a full id — exactly 16 lowercase hex chars.
pub fn is_valid_short_device_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// 0.5.9: the `device` field an HLC carries is either a full or a short
/// device id (both are produced by this codebase; anything else is
/// foreign input).
pub fn is_valid_hlc_device(s: &str) -> bool {
    is_valid_device_id(s) || is_valid_short_device_id(s)
}

/// Normalize a relative folder path: strip leading/trailing `/`, forbid
/// `..`, `.`, empty components and the reserved index dir.
pub fn normalize_dir_rel_path(p: &str) -> Result<String> {
    let trimmed = p.trim().trim_matches('/');
    if trimmed.is_empty() {
        bail!("empty folder path");
    }
    for comp in trimmed.split('/') {
        if comp == ".." {
            bail!("path component '..' not allowed: {p}");
        }
        if comp == "." || comp.is_empty() {
            bail!("bad path component in folder: {p}");
        }
        if comp == Index::DIR {
            bail!("folder name {comp} is reserved");
        }
    }
    Ok(trimmed.to_string())
}

pub(super) fn walk_dirs(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for e in entries.flatten() {
        let p = e.path();
        // 0.5.9 (L3): never follow a symlinked dir — its target may be
        // outside the vault (an untrusted archive or a local attacker).
        if e.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        if !p.is_dir() {
            continue;
        }
        // dot-prefixed dirs are hidden from the listings: the reserved
        // index dir (.spidernotes), the media dir (.assets), and anything
        // else the user placed there
        if p.file_name().map(|n| n.to_string_lossy().starts_with('.')).unwrap_or(false) {
            continue;
        }
        if let Ok(rel) = p.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
        walk_dirs(root, &p, out);
    }
}

pub(super) fn walk_md(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    walk(root, &mut out)?;
    out.sort();
    Ok(out)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        // the index dir and the media dir never hold notes. Other dot
        // dirs are still walked: hiding them from the index would
        // tombstone the notes inside on the next scan
        if p.file_name().map(|n| n == ".spidernotes" || n == ".assets").unwrap_or(false) {
            continue;
        }
        // 0.5.9 (L3): never follow a symlink (dir or file) — indexing the
        // target would pull a file that lives outside the vault into the
        // index and sync it to peers.
        if e.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        if p.is_dir() {
            walk(&p, out)?;
        } else if p.extension().is_some_and(|x| x == "md") {
            out.push(p);
        }
    }
    Ok(())
}

/// Whether `dir` (recursively) contains any `.md` file. Used to guard the
/// `assets/` -> `.assets/` migration: a markdown file in there is a real
/// note, and moving it under the (scan-skipped) `.assets` dir would
/// tombstone it.
pub(super) fn has_md_file(dir: &Path) -> bool {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return false,
    };
    for e in entries.flatten() {
        let p = e.path();
        // 0.5.9 (L3): never follow a symlink (dir or file) — its target may
        // be outside the vault.
        if e.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        if p.is_dir() {
            if has_md_file(&p) {
                return true;
            }
        } else if p.extension().is_some_and(|x| x == "md") {
            return true;
        }
    }
    false
}

pub(super) fn to_rel_slash(p: &Path, root: &Path) -> Result<String> {
    let rel = p.strip_prefix(root).context("strip prefix")?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

/// True when two texts are equal modulo line endings (CRLF on a Windows
/// device vs LF elsewhere must never look like a divergence).
pub(super) fn textually_equal(a: &str, b: &str) -> bool {
    crate::threeway::normalize_newlines(a) == crate::threeway::normalize_newlines(b)
}
