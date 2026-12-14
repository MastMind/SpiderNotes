//! Trash with retention and a size cap; restore of previous versions.

use super::*;

use crate::index::Index;
use crate::note::NoteSummary;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use uuid::Uuid;
/// trash retention: deleted files are kept this long (30 days).
const TRASH_RETENTION_SECS: u64 = 30 * 24 * 3600;

/// 0.5.9 (M12): a peer can repeatedly create and delete large notes, each
/// landing in the trash with a 30-day retention — unbounded disk growth. The
/// total trash size is capped; once exhausted, a deleted file is removed
/// without the retention safety net (bounded disk over a guaranteed net).
pub(super) const MAX_TRASH_BYTES: u64 = 1024 * 1024 * 1024;

impl Vault {
    /// trash: `.spidernotes/trash/` — files deleted locally or by a
    /// peer's delete land here before removal, kept for the retention
    /// window (30 days).
    fn trash_dir(&self) -> PathBuf {
        self.root.join(Index::DIR).join("trash")
    }

    /// Total bytes currently held in the trash (all `trash/<uuid>/<ts>`
    /// files). Used for the byte budget (M12).
    pub fn trash_bytes(&self) -> u64 {
        let Ok(uuids) = std::fs::read_dir(self.trash_dir()) else {
            return 0;
        };
        let mut total = 0u64;
        for uuid in uuids.flatten() {
            let Ok(entries) = std::fs::read_dir(uuid.path()) else {
                continue;
            };
            for e in entries.flatten() {
                if let Ok(m) = e.metadata() {
                    if m.is_file() {
                        total = total.saturating_add(m.len());
                    }
                }
            }
        }
        total
    }

    /// Whether a deleted file of `new_bytes` fits within `budget` given the
    /// trash already held (M12). The budget is a parameter so tests can use a
    /// small one; `trash_file` passes [`MAX_TRASH_BYTES`].
    pub fn fits_in_trash(&self, new_bytes: u64, budget: u64) -> bool {
        self.trash_bytes().saturating_add(new_bytes) <= budget
    }

    /// Move `abs` into the trash: `trash/<uuid>/<ts>` (ts = deletion
    /// timestamp in ms; a same-millisecond collision gets a `-1`, `-2`
    /// suffix). Returns the destination, or `None` when the file is
    /// already gone.
    ///
    /// 0.5.9 (M12): when the trash byte budget is exhausted the file is
    /// removed WITHOUT the retention safety net — a peer must not be able to
    /// fill the disk via create/delete cycles.
    pub(super) fn trash_file(&self, uuid: &Uuid, abs: &Path) -> Result<Option<PathBuf>> {
        if !abs.exists() {
            return Ok(None);
        }
        let size = std::fs::metadata(abs).map(|m| m.len()).unwrap_or(0);
        if !self.fits_in_trash(size, MAX_TRASH_BYTES) {
            tracing::warn!(
                "trash byte budget exhausted: deleting {} without the retention net",
                abs.display()
            );
            std::fs::remove_file(abs)
                .with_context(|| format!("delete {} (trash full)", abs.display()))?;
            return Ok(None);
        }
        let dir = self.trash_dir().join(uuid.to_string());
        std::fs::create_dir_all(&dir)?;
        let ts = crate::hlc::now_ms();
        let mut name = ts.to_string();
        let mut dest = dir.join(&name);
        for n in 1u32.. {
            if !dest.exists() {
                break;
            }
            name = format!("{ts}-{n}");
            dest = dir.join(&name);
        }
        std::fs::rename(abs, &dest)
            .with_context(|| format!("trash {} -> {}", abs.display(), dest.display()))?;
        // L1: a trashed file is the user's content — owner read/write only,
        // even if the original note pre-dates the 0600 default
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Some(dest))
    }

    /// Delete trash entries older than the retention window (the filename
    /// IS the deletion timestamp).
    pub fn prune_trash(&self) -> Result<()> {
        let Ok(uuids) = std::fs::read_dir(self.trash_dir()) else {
            return Ok(());
        };
        let cutoff_ms = crate::hlc::now_ms().saturating_sub(TRASH_RETENTION_SECS * 1000);
        for uuid in uuids.flatten() {
            let Ok(entries) = std::fs::read_dir(uuid.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let ts: u64 = name
                    .split('-')
                    .next()
                    .and_then(|t| t.parse().ok())
                    .unwrap_or(0);
                if ts < cutoff_ms {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }

    /// Restore the version the note held before its most recent replacement.
    /// The restore is a regular local write (fresh HLC, synced like any edit),
    /// and the just-replaced version becomes the new snapshot — so the user
    /// can flip back and forth. `Ok(None)` when there is nothing to restore.
    pub fn restore_previous(&mut self, uuid: &Uuid) -> Result<Option<NoteSummary>> {
        let path = self
            .index
            .notes
            .get(uuid)
            .filter(|s| !s.deleted)
            .map(|s| s.path.clone())
            .ok_or_else(|| anyhow::anyhow!("unknown or deleted note {uuid}"))?;
        let content = match std::fs::read_to_string(self.snapshot_path(uuid)) {
            Ok(c) => c,
            Err(_) => return Ok(None),
        };
        Ok(Some(self.write(&path, &content)?))
    }

}
