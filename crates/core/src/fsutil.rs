//! Durable file writes: temp file + rename is only half the story — the
//! data must also reach the disk before the rename becomes visible, and on
//! Unix the directory entry of the rename must be synced too. Without the
//! fsyncs, a power loss in the write→rename window can leave the previous
//! file intact but lose the new one, or (worse) keep a stale index.

use rand::RngCore;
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

/// An unpredictable temp file name next to `path`: `path` + `.tmp-` + 16
/// random hex bytes (0.5.9 M15). The old `.tmp-<pid>` name was predictable,
/// so a local attacker could pre-create it as a symlink and have the write
/// follow it. A fresh random name each call also avoids stale-tmp collisions.
pub fn random_tmp_name(path: &Path) -> std::path::PathBuf {
    let mut buf = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut buf);
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".tmp-{}", hex::encode(buf)));
    std::path::PathBuf::from(s)
}

/// Create `tmp` and write `data` completely, fsync'd. The caller renames it
/// into place and syncs the containing directory (see [`sync_dir`]).
///
/// 0.5.9 (M15): created with O_EXCL (`create_new`) so a path that already
/// exists — including an attacker-planted symlink — is never overwritten or
/// followed; the write fails instead. Callers must pass a fresh
/// [`random_tmp_name`].
pub fn create_synced(tmp: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::create_new(tmp)?;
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
    let tmp = random_tmp_name(path);
    create_synced(&tmp, data)?;
    // L1: the file holds the user's content — owner read/write only
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)?;
    sync_dir(path.parent());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tempdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "sn-fsutil-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    // 0.5.9 (M15): the old tmp name was `.tmp-<pid>` — predictable. A local
    // attacker pre-creates it as a symlink to a sensitive file; `File::create`
    // (O_TRUNC) follows the symlink and overwrites the victim. The tmp name
    // must be unpredictable AND created with O_EXCL so a pre-planted path is
    // never followed.
    #[cfg(unix)]
    #[test]
    fn atomic_write_does_not_follow_a_preplanted_symlink() {
        use std::os::unix::fs::symlink;
        let d = tempdir("symlink");
        let target = d.join("note.md");
        let victim = d.join("victim.txt");
        std::fs::write(&victim, b"precious").unwrap();
        // plant a symlink at the OLD predictable tmp name
        let mut tmpname = target.as_os_str().to_os_string();
        tmpname.push(format!(".tmp-{}", std::process::id()));
        let tmp = PathBuf::from(tmpname);
        symlink(&victim, &tmp).unwrap();
        atomic_write(&target, b"new content").unwrap();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"new content",
            "the write must land on the target"
        );
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"precious",
            "the symlink's destination must be untouched"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    // 0.5.9 (L1): note files hold the user's content and must not be
    // world/group-readable. atomic_write is how every note (and snapshot)
    // is written, so the files it creates must be 0600.
    #[cfg(unix)]
    #[test]
    fn atomic_write_creates_files_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempdir("perm");
        let target = d.join("note.md");
        atomic_write(&target, b"secret").unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "files written by atomic_write must be 0600, got {:03o}",
            mode & 0o777
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn atomic_write_is_atomic_and_durable() {
        let d = tempdir("atomic");
        let target = d.join("sub/note.md");
        atomic_write(&target, b"v1").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"v1");
        atomic_write(&target, b"v2-longer").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"v2-longer");
        // no tmp file left behind
        let leftovers: Vec<_> = std::fs::read_dir(d.join("sub"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "no tmp file may remain");
        let _ = std::fs::remove_dir_all(&d);
    }
}
