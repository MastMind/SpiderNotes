//! Filesystem scan and repair: missing files, mass-disappearance detection.

use super::*;

use crate::frontmatter;
use crate::note::{body_hash, NoteSummary};
use anyhow::Result;
use uuid::Uuid;
use super::paths::{atomic_write, walk_md};

/// mass-disappearance threshold: more than this many missing files AND
/// more than this percent of the live notes.
const MASS_GONE_MIN: usize = 5;
const MASS_GONE_PERCENT: u32 = 20;

impl Vault {
    /// Scan the filesystem and reconcile the index:
    /// - new `.md` files get a uuid (written into frontmatter)
    /// - files that disappeared become tombstones
    /// - hashes are refreshed
    pub fn scan_and_repair(&mut self) -> Result<ScanReport> {
        let mut seen = std::collections::HashSet::new();
        let mut changed = false;

        for entry in walk_md(&self.root)? {
            let rel = to_rel_slash(&entry, &self.root)?;
            seen.insert(rel.clone());
            let abs = self.root.join(&entry);
            let content = match std::fs::read_to_string(&abs) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("skip unreadable {}: {e}", abs.display());
                    continue;
                }
            };

        // the index owner of this path: prefer the live note with the
        // highest HLC, else any entry (a tombstone)
        let existing = self
            .index
            .notes
            .values()
            .filter(|s| s.path == rel)
            .max_by(|a, b| {
                (b.deleted as u8, b.hlc.clone()).cmp(&(a.deleted as u8, a.hlc.clone()))
            })
            .cloned();
            let Some(existing) = existing else {
                // a manually added file may already carry an id in its
                // frontmatter (copied from another device) — keep it, except
                // a tombstoned one (P1-11)
                let uuid = self.file_uuid(&content);
                let with_id = frontmatter::ensure_id(&content, &uuid.to_string());
                atomic_write(&abs, with_id.as_bytes())?;
                let hlc = self.next_clock();
                let (title, preview) = crate::note::title_preview(&content);
                let summary = NoteSummary {
                    uuid,
                    path: rel.clone(),
                    hlc,
                    hash: body_hash(&content),
                    deleted: false,
                    title,
                    preview,
                    encrypted: frontmatter::is_encrypted(&content),
                    assets: self.assets_of(&content),
                    // a re-adopted file may carry a base sidecar from before
                    base_hash: self.base_hash_of(&uuid),
                };
                self.index.notes.insert(uuid, summary);
                // 0.5.3: bootstrap the note's CRDT state from the file
                // (migration is lazy per note and non-destructive)
                if let Some(mut doc) = self.load_or_bootstrap_crdt(&uuid, &with_id) {
                    let from = doc.content();
                    if from != with_id && doc.apply_edit(&from, &with_id).is_ok() {
                        self.save_crdt(&uuid, &doc);
                    }
                }
                tracing::info!("indexed new note {}", rel);
                changed = true;
                continue;
            };

            if existing.deleted {
                // P1-11: a file reappeared where a note was DELETED. Do not
                // auto-resurrect it: a fresh (newest) HLC would override the
                // delete and propagate that choice to every peer. The
                // tombstone stays (the delete wins), and the file is indexed
                // as a NEW note (fresh identity) so the content is preserved
                // — the user decides what to do with it (golden rule: keep
                // both, never auto-choose).
                let uuid = self.file_uuid(&content);
                let with_id = frontmatter::ensure_id(&content, &uuid.to_string());
                atomic_write(&abs, with_id.as_bytes())?;
                let hlc = self.next_clock();
                let (title, preview) = crate::note::title_preview(&content);
                let summary = NoteSummary {
                    uuid,
                    path: rel.clone(),
                    hlc,
                    hash: body_hash(&content),
                    deleted: false,
                    title,
                    preview,
                    encrypted: frontmatter::is_encrypted(&content),
                    assets: self.assets_of(&content),
                    // a re-adopted file may carry a base sidecar from before
                    base_hash: self.base_hash_of(&uuid),
                };
                self.index.notes.insert(uuid, summary);
                tracing::info!(
                    "indexed reappeared file {} as a new note (the delete of {} is kept)",
                    rel,
                    existing.uuid
                );
                changed = true;
            } else {
                // A live note whose file changed OUTSIDE the app (another
                // editor / cloud sync): refresh its hash and bump its clock so
                // the edit enters the sync delta. Without this the external
                // edit is invisible to sync and can be silently lost to a
                // peer's newer version. (P1-8)
                let new_hash = body_hash(&content);
                if new_hash != existing.hash {
                    let hlc = self.next_clock();
                    let (title, preview) = crate::note::title_preview(&content);
                    let summary = NoteSummary {
                        uuid: existing.uuid,
                        path: rel.clone(),
                        hlc,
                        hash: new_hash,
                        deleted: false,
                        title,
                        preview,
                        encrypted: frontmatter::is_encrypted(&content),
                        assets: self.assets_of(&content),
                        // an external edit does not move the merge base
                        base_hash: existing.base_hash,
                    };
                    self.index.notes.insert(existing.uuid, summary);
                    // 0.5.3 (spec 10): import the external edit as a CRDT
                    // change, not as an unconditional replacement — the doc
                    // stays the history source of truth and the file and the
                    // doc cannot silently diverge.
                    if let Some(mut doc) = self.load_or_bootstrap_crdt(&existing.uuid, &content)
                    {
                        let from = doc.content();
                        if from != content && doc.apply_edit(&from, &content).is_ok() {
                            self.save_crdt(&existing.uuid, &doc);
                        }
                    }
                    tracing::info!("refreshed externally modified note {}", rel);
                    changed = true;
                }
            }
        }

        // tombstone files that vanished — UNLESS the disappearance is
        // MASSIVE: a whole-vault file loss (folder moved outside,
        // cloud client, antivirus, partial restore) is not a user deletion.
        // Tombstoning would destroy the only local CRDT copies and
        // propagate the loss to every peer, so the notes are held and the
        // user must confirm (tombstone_missing_notes) or the files
        // reappear.
        let gone: Vec<(Uuid, String)> = self
            .index
            .notes
            .values()
            .filter(|s| !s.deleted && !seen.contains(&s.path))
            .map(|s| (s.uuid, s.path.clone()))
            .collect();
        let gone_count = gone.len();
        let live: usize = self.index.notes.values().filter(|s| !s.deleted).count();
        let mass = gone_count > MASS_GONE_MIN
            && (gone_count as u32) * 100 > (live as u32) * MASS_GONE_PERCENT;
        if mass {
            tracing::warn!(
                "{} of {} live notes have no file on disk — looks like a mass \
                 disappearance (folder move / cloud client / antivirus), not \
                 deletions: no tombstones created, confirm with \
                 tombstone_missing_notes",
                gone_count,
                live
            );
        }
        if !mass {
            for (u, path) in gone {
                let hlc = self.next_clock();
                if let Some(s) = self.index.notes.get_mut(&u) {
                    s.deleted = true;
                    s.hash = String::new();
                    s.hlc = hlc;
                    self.remove_crdt(&u);
                    tracing::info!("tombstoned {} (file gone)", path);
                    changed = true;
                }
            }
        }

        if changed {
            self.save_index()?;
        }
        Ok(ScanReport {
            mass_disappeared: if mass { gone_count } else { 0 },
        })
    }

    /// live-indexed notes whose files are missing on disk (read-only —
    /// no tombstones created). Used for the mass-disappearance threshold
    /// and the UI state.
    pub fn missing_notes(&self) -> Vec<(Uuid, String)> {
        let mut seen = std::collections::HashSet::new();
        for entry in walk_md(&self.root).into_iter().flatten() {
            if let Ok(rel) = to_rel_slash(&entry, &self.root) {
                seen.insert(rel);
            }
        }
        self.index
            .notes
            .values()
            .filter(|s| !s.deleted && !seen.contains(&s.path))
            .map(|s| (s.uuid, s.path.clone()))
            .collect()
    }

    /// confirmation (the mass-disappearance banner): tombstone every
    /// live note whose file is missing, regardless of the threshold.
    /// Returns how many notes were tombstoned.
    pub fn tombstone_missing_notes(&mut self) -> Result<usize> {
        let gone = self.missing_notes();
        for (u, path) in &gone {
            let hlc = self.next_clock();
            if let Some(s) = self.index.notes.get_mut(u) {
                s.deleted = true;
                s.hash = String::new();
                s.hlc = hlc;
                self.remove_crdt(u);
                tracing::info!("tombstoned {} (file gone, user confirmed)", path);
            }
        }
        if !gone.is_empty() {
            self.save_index()?;
        }
        Ok(gone.len())
    }

}
