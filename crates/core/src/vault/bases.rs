//! Merge-base and snapshot bookkeeping used by writes and sync.

use super::*;

use crate::index::Index;
use crate::note::{body_hash, NoteSummary};
use anyhow::Result;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use super::paths::atomic_write;

impl Vault {
    /// The base sidecar: the last version of the note both sides shared —
    /// the reference point for three-way merges. `.spidernotes/base/<uuid>`.
    fn base_path(&self, uuid: &Uuid) -> PathBuf {
        self.root.join(Index::DIR).join("base").join(uuid.to_string())
    }

    /// The snapshot sidecar: the version the note held BEFORE its most recent
    /// replacement — local "undo" protection (P1-5). `.spidernotes/snapshots/<uuid>`.
    /// Local-only: never synced, never shared with peers.
    pub(super) fn snapshot_path(&self, uuid: &Uuid) -> PathBuf {
        self.root.join(Index::DIR).join("snapshots").join(uuid.to_string())
    }

    /// Best-effort: before the note file at `abs` is replaced by
    /// `new_content`, preserve its current on-disk content as the snapshot.
    /// Skipped when nothing actually changes. A failure here never fails the
    /// caller's write — the snapshot is a safety net, not a gate.
    pub(super) fn save_snapshot(&self, uuid: &Uuid, abs: &Path, new_content: &str) {
        let old = match std::fs::read_to_string(abs) {
            Ok(o) => o,
            Err(_) => return,
        };
        if old == new_content {
            return;
        }
        if let Err(e) = atomic_write(&self.snapshot_path(uuid), old.as_bytes()) {
            tracing::warn!("cannot snapshot the previous version of {uuid}: {e}");
        }
    }

    pub(super) fn read_base(&self, uuid: &Uuid) -> Option<String> {
        std::fs::read_to_string(self.base_path(uuid)).ok()
    }

    /// sha256 of the base sidecar (the hash carried in
    /// `NoteSummary::base_hash`), or `None` when no base is recorded.
    pub(super) fn base_hash_of(&self, uuid: &Uuid) -> Option<String> {
        self.read_base(uuid).map(|c| body_hash(&c))
    }

    pub(super) fn write_base(&mut self, uuid: &Uuid, content: &str) -> Result<()> {
        let p = self.base_path(uuid);
        atomic_write(&p, content.as_bytes())?;
        // keep the index in step so the next summary carries the base hash
        if let Some(s) = self.index.notes.get_mut(uuid) {
            s.base_hash = Some(body_hash(content));
        }
        Ok(())
    }

    /// Remember the last version both sides share (the merge base). Called
    /// when we send a version a peer will adopt: without it, the device that
    /// created a note would keep no base and a first divergent edit could be
    /// silently lost to LWW.
    pub fn set_base(&mut self, uuid: &Uuid, content: &str) -> Result<()> {
        self.write_base(uuid, content)
    }

    /// Notes where BOTH sides diverged from the last shared version (base):
    /// we hold a version different from the base, and the peer's summary
    /// differs from both our current hash and the base hash. These notes
    /// must be sent even when our version is OLDER than the peer's — so the
    /// peer can record the conflict (with the content) instead of silently
    /// letting its own version win.
    pub fn diverged_from_base(&self, peer: &[NoteSummary]) -> Vec<Uuid> {
        let mut out = Vec::new();
        for s in self.index.notes.values() {
            if s.deleted {
                continue;
            }
            let Some(base) = self.read_base(&s.uuid) else {
                continue;
            };
            let Ok(ours) = std::fs::read_to_string(self.abs_path(&s.path)) else {
                continue;
            };
            if ours == base {
                continue; // we still hold the shared version
            }
            let Some(p) = peer.iter().find(|p| p.uuid == s.uuid) else {
                continue; // peer has no record: it will adopt ours as-is
            };
            if p.hash == s.hash {
                continue; // identical content: nothing to combine
            }
            if p.hash == body_hash(&base) {
                continue; // peer still holds the shared version
            }
            out.push(s.uuid);
        }
        out
    }

    /// Self-heal stale merge bases. When the peer's summary for a note is
    /// byte-identical to our live content, that content is by definition the
    /// newest version both sides share — if our base sidecar lags behind it,
    /// advance the base. Without this, a base that was never advanced (e.g. by
    /// an older version of the app) would keep flagging the common ancestor as
    /// unverified (see `threeway`) and force a conflict on every sync of that
    /// note even though both sides hold exactly the same version.
    pub fn reconcile_bases(&mut self, peer: &[NoteSummary]) {
        let to_heal: Vec<(Uuid, String)> = self
            .index
            .notes
            .values()
            .filter(|s| !s.deleted)
            .filter_map(|s| {
                let Ok(ours) = std::fs::read_to_string(self.abs_path(&s.path)) else {
                    return None;
                };
                let h = body_hash(&ours);
                let p = peer.iter().find(|p| p.uuid == s.uuid)?;
                if p.deleted || p.hash != h {
                    return None; // not byte-identical: nothing to anchor on
                }
                (self.base_hash_of(&s.uuid).as_deref() != Some(h.as_str()))
                    .then_some((s.uuid, ours))
            })
            .collect();
        for (uuid, content) in to_heal {
            if self.write_base(&uuid, &content).is_ok() {
                let _ = self.save_index();
            }
        }
    }

    pub(super) fn remove_base(&mut self, uuid: &Uuid) {
        let _ = std::fs::remove_file(self.base_path(uuid));
        if let Some(s) = self.index.notes.get_mut(uuid) {
            s.base_hash = None;
        }
    }

    /// Enforce the path invariant: at most one LIVE note per path. The live
    /// note is the one with the highest HLC among all entries at the path;
    /// every other live entry is tombstoned (keeping its HLC, so the tombstone
    /// can never outvote the winner). If the winner is a tombstone, the file
    /// goes away.
    pub fn reconcile_path(&mut self, path: &str) -> Result<()> {
        let entries: Vec<(Uuid, NoteSummary)> = self
            .index
            .notes
            .iter()
            .filter(|(_, s)| s.path == path)
            .map(|(u, s)| (*u, s.clone()))
            .collect();
        if entries.len() <= 1 {
            return Ok(());
        }
        let Some((winner_uuid, winner)) = entries
            .iter()
            .max_by(|a, b| a.1.hlc.cmp(&b.1.hlc))
        else {
            return Ok(());
        };
        let mut purged_conflicts = false;
        for (u, s) in &entries {
            if *u != *winner_uuid && !s.deleted {
                if let Some(l) = self.index.notes.get_mut(u) {
                    l.deleted = true;
                    l.hash = String::new();
                }
                // the losing split version has no shared base / conflicts left
                self.remove_base(u);
                if self.conflicts.clear_for_note(u) > 0 {
                    purged_conflicts = true;
                }
            }
        }
        if winner.deleted {
            let abs = self.abs_path(path);
            if abs.exists() {
                let _ = std::fs::remove_file(&abs);
            }
            self.remove_base(winner_uuid);
            if self.conflicts.clear_for_note(winner_uuid) > 0 {
                purged_conflicts = true;
            }
        }
        if purged_conflicts {
            self.conflicts.save()?;
        }
        Ok(())
    }

}
