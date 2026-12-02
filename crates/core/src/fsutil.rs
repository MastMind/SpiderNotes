//! Durable file writes: temp file + rename is only half the story — the
//! data must also reach the disk before the rename becomes visible, and on
//! Unix the directory entry of the rename must be synced too. Without the
//! fsyncs, a power loss in the write→rename window can leave the previous
//! file intact but lose the new one, or (worse) keep a stale index.

use std::io::Write;
use std::path::Path;

/// Test-only fsync counter (first-sync benchmark): counts every file and directory
/// fsync performed through this module.
#[cfg(test)]
static FSYNC_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn count_fsync() {
    FSYNC_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
pub fn test_reset_fsync_count() {
    FSYNC_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
pub fn test_fsync_count() -> usize {
    FSYNC_COUNT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Create `tmp` and write `data` completely, fsync'd. The caller renames it
/// into place and syncs the containing directory (see [`sync_dir`]).
pub fn create_synced(tmp: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::create(tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    #[cfg(test)]
    count_fsync();
    Ok(())
}

/// fsync a directory so a create/rename inside it is durable. Best-effort:
/// some filesystems or platforms (e.g. Windows, where NTFS journals renames)
/// make this unnecessary or unsupported — a failure here must not fail the
/// write itself (the data is already synced and renamed).
pub fn sync_dir(dir: Option<&Path>) {
    let Some(dir) = dir else { return };
    #[cfg(unix)]
    {
        let synced = std::fs::File::open(dir).and_then(|d| d.sync_all()).is_ok();
        if synced {
            #[cfg(test)]
            count_fsync();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// Write `data` to `path` durably: write a temp file in the same directory,
/// fsync it, rename it over the target, sync the directory. A crash or power
/// loss leaves the PREVIOUS file intact and the new content durable (P1-8).
pub fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".tmp-{}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    create_synced(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    sync_dir(path.parent());
    Ok(())
}
