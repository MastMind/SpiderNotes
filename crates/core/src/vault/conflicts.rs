//! Conflict resolution API: list, inspect, resolve, forced adopts.

use super::*;

use crate::conflict::Conflict;
use crate::frontmatter;
use crate::note::{body_hash, NoteSummary};
use anyhow::{Context, Result};
use uuid::Uuid;
use super::paths::atomic_write;

impl Vault {
    /// The note's pending conflicts (for the UI).
    pub fn conflicts(&self) -> Vec<Conflict> {
        self.conflicts.list().to_vec()
    }

    /// Whether this note's current version is a "keep ours" resolution that
    /// must still be pushed to peers verbatim (forced flag on the update).
    pub fn is_forced(&self, uuid: &Uuid) -> bool {
        self.conflicts.is_forced(uuid)
    }

    /// The peer's version stored with a conflict.
    pub fn conflict_content(&self, id: &str) -> Result<String> {
        let c = self
            .conflicts
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("unknown conflict {id}"))?;
        self.conflicts.read_their(c)
    }

    /// Resolve a conflict by keeping OUR version: the note already holds it;
    /// drop the recorded peer version and suppress it — the peer still
    /// holds that (newer) version and will re-send it on every sync, so
    /// without suppression the same conflict would come back forever.
    pub fn resolve_conflict_keep_ours(&mut self, id: &str) -> Result<()> {
        let c = self
            .conflicts
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown conflict {id}"))?;
        self.conflicts.remove(id);
        self.conflicts.suppress(&c.note_uuid, &c.their_hash);
        // The resolution is a NEW event: give our version a fresh HLC that
        // beats the peer's, mark it forced so the next sync pushes it
        // verbatim (the peer's version must not be merged back in, and a
        // suppressed re-send of it is dropped, not re-conflicted), and
        // advance the base to OUR content — once the peer adopts it, that
        // is the shared version both sides merge against.
        let path = self
            .index
            .notes
            .get(&c.note_uuid)
            .filter(|s| !s.deleted)
            .map(|s| s.path.clone());
        if let Some(path) = path {
            self.absorb_clock(&c.their_hlc);
            let hlc = self.next_clock();
            if let Ok(content) = std::fs::read_to_string(self.abs_path(&path)) {
                self.write_base(&c.note_uuid, &content)?;
            }
            self.index.notes.get_mut(&c.note_uuid).unwrap().hlc = hlc;
            self.conflicts.mark_forced(c.note_uuid);
        }
        self.conflicts.save()?;
        self.save_index()
    }

    /// Resolve a conflict by adopting the PEER's version: write it as a
    /// local edit (fresh HLC that beats the peer's), refresh the base, drop
    /// the conflict. If the note is still live it keeps its current path
    /// (it may have been renamed since the conflict); otherwise it is
    /// recreated where the conflict recorded it.
    pub fn resolve_conflict_keep_theirs(&mut self, id: &str) -> Result<()> {
        let c = self
            .conflicts
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown conflict {id}"))?;
        let content = self.conflicts.read_their(&c)?;
        let path = match self.index.notes.get(&c.note_uuid) {
            Some(s) if !s.deleted => s.path.clone(),
            _ => c.note_path.clone(),
        };
        self.absorb_clock(&c.their_hlc);
        let hlc = self.next_clock();
        let with_id = frontmatter::ensure_id(&content, &c.note_uuid.to_string());
        if let Some(p) = self.index.notes.get(&c.note_uuid).filter(|s| !s.deleted) {
            // P1-5: the peer's version replaces our live one — keep ours
            self.save_snapshot(&c.note_uuid, &self.abs_path(&p.path), &with_id);
        }
        let abs = self.abs_path(&path);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("mkdir {}", parent.display()))?;
        }
        atomic_write(&abs, with_id.as_bytes())?;
        // a resolved version now backs the file — the intent is done
        self.clear_crdt_intent(&c.note_uuid);
        let (title, preview) = crate::note::title_preview(&content);
        self.index.notes.insert(
            c.note_uuid,
            NoteSummary {
                uuid: c.note_uuid,
                path: path.clone(),
                hlc,
                hash: body_hash(&content),
                deleted: false,
                title,
                preview,
                encrypted: frontmatter::is_encrypted(&content),
                assets: self.assets_of(&content),
                base_hash: Some(body_hash(&content)),
            },
        );
        // 0.5.3: restore the peer's FULL CRDT history (if it was quarantined
        // with the conflict), not just their text: future merges and the
        // mesh's canonical history need the causal context. Without a
        // quarantined state, re-seed from their content.
        if let Some(state) = self.conflicts.read_crdt_sidecar(id) {
            if let Some(doc) = self.adopt_crdt_state(&c.note_uuid, &state) {
                self.write_seed(&c.note_uuid, &content, &doc.state_vector_pairs());
            }
        } else if let Some(doc) = self.load_or_bootstrap_crdt(&c.note_uuid, &content) {
            let sv = doc.state_vector_pairs();
            self.write_seed(&c.note_uuid, &content, &sv);
        }
        self.reconcile_path(&path)?;
        self.write_base(&c.note_uuid, &with_id)?;
        self.conflicts.remove(id);
        self.conflicts.save()?;
        self.save_index()?;
        Ok(())
    }

    /// Drop the "keep ours" force flag of notes the peer already holds in
    /// our exact version (its summary hash equals ours): the resolution has
    /// propagated, and the note returns to normal merging — a forced flag
    /// left in place would make our LATER plain edits overwrite the peer's
    /// concurrent ones verbatim.
    pub fn clear_forced_adopted(&mut self, peer: &[NoteSummary]) {
        let mine = self.index.notes.clone();
        let mut changed = false;
        for uuid in self.conflicts.forced_list() {
            let Some(m) = mine.get(&uuid) else {
                continue;
            };
            if m.deleted {
                self.conflicts.clear_forced(&uuid);
                changed = true;
                continue;
            }
            if peer.iter().any(|p| p.uuid == uuid && p.hash == m.hash) {
                self.conflicts.clear_forced(&uuid);
                changed = true;
            }
        }
        if changed {
            let _ = self.conflicts.save();
        }
    }

    // ─────────────────────────── CRDT (0.5.3) ───────────────────────────
    //
    // Content substrate: one yrs document per note (.spidernotes/crdt/).
    // The markdown file stays the user-facing projection; the doc carries
    // the causal history, which makes convergence, dedup and catch-up
    // properties of the data. The three-way merge remains the user-visible
    // conflict DECISION layer (crdt_reconcile below).

}
