//! Incoming sync pipeline: apply peer updates, three-way merge, conflict recording.

use super::*;

use crate::conflict::Conflict;
use crate::frontmatter;
use crate::note::{body_hash, NoteSummary};
use crate::NoteUpdate;
use anyhow::{Context, Result};
use uuid::Uuid;
use super::paths::{atomic_write, textually_equal};
#[cfg(test)]
use anyhow::bail;

/// What to do with an incoming version of a note we also hold.
pub(super) enum MergeOutcome {
    /// Adopt the peer's version verbatim with its own HLC: the note is new
    /// for us, we still hold the shared base, or it is a clean move. We have
    /// nothing unique to lose.
    Adopt,
    /// Write the given content under a fresh HLC that beats both sides (a
    /// clean merge, or "keep ours" when the peer made no net change — the
    /// fresh HLC makes the peer converge to it on the next sync).
    Merged(String),
    /// Nothing to do: the versions are already identical.
    Noop,
    /// Our version stays live and the peer's version was recorded in the
    /// conflict store: overlapping edits, an un-mergeable move, or a path
    /// collision. Never a silent loss.
    Conflict,
}

impl Vault {
 /// Apply a full note update (from a peer or the server) into the vault.
    /// LWW at two levels, both strict:
    /// - uuid level: the update must be newer than our record of the same uuid;
    /// - path level: the update must beat every other LIVE note at the same
    ///   path. The path level exists because two disconnected devices can
    ///   create the same path with different uuids ("split"); without it both
    ///   uuids would stay live forever and the file content would depend on
    ///   application order (permanent desync, visible as duplicates).
    ///
    /// When both sides hold the same live note and both diverged from the
    /// last version they shared (the base sidecar), the versions are
    /// combined with a three-way merge instead of a silent LWW drop:
    /// disjoint edits are auto-merged, overlapping edits become a CONFLICT —
    /// our version stays live and the peer's version is kept in the
    /// conflict store until the user resolves it (never a silent loss).
    /// `peer_name` (the sender's friendly name) is recorded with conflicts.
    /// Returns `Ok(true)` if the update — or its merged result — became the
    /// path winner.
     pub fn apply_update(&mut self, u: &NoteUpdate, peer_name: &str) -> Result<bool> {
        self.apply_update_peer(u, peer_name, None)
    }

    /// `apply_update` with the peer's CRDT state (from the session's
    /// state-vector frame): enables the 0.5.3 content path. `None` keeps
    /// the pre-0.5.3 behavior for notes without CRDT context.
    pub fn apply_update_peer(
        &mut self,
        u: &NoteUpdate,
        peer_name: &str,
        peer: Option<&crate::crdt::NoteState>,
    ) -> Result<bool> {
        // 0.5.9: validate the peer-controlled strings BEFORE any file
        // operation. `u.path` becomes a real file path (note writes, remote
        // deletes, moves) and `u.hlc.device` becomes the shared-record key
        // (crdt/shared/<uuid>-<device>); both used to reach outside the
        // vault (absolute path / `..`) — arbitrary write/delete for a
        // trusted peer. An honest peer only ever sends vault-relative .md
        // paths and 16/64-hex device ids, so a violation is rejected
        // wholesale: no file operation, no index entry, no clock absorption.
        if !is_valid_peer_note_path(&u.path) {
            tracing::warn!(
                "rejecting update for {} from {peer_name}: invalid peer path ({} bytes)",
                u.uuid,
                u.path.len()
            );
            return Ok(false);
        }
        if !is_valid_hlc_device(&u.hlc.device) {
            tracing::warn!(
                "rejecting update for {} from {peer_name}: invalid hlc device ({} bytes)",
                u.uuid,
                u.hlc.device.len()
            );
            return Ok(false);
        }
        // 0.5.9 (M10): the declared hash is peer-controlled. The sender
        // always sets it to body_hash of the exact bytes it sends, so when
        // content is present a mismatch means a lying or corrupted peer.
        // The BYTES are authoritative: every stored hash keys on
        // body_hash(content), never on the declared value — a stored
        // declared hash lets the peer make a Noop match different content
        // or collide with a suppressed version's key.
        let content_hash = u.content.as_deref().map(body_hash);
        if let (Some(d), Some(c)) = (&u.hash, &content_hash) {
            if d != c {
                tracing::warn!(
                    "update for {} from {peer_name}: declared hash {d} != content hash {c}; trusting the content",
                    u.uuid
                );
            }
        }
        // title/preview/encrypted/assets are filled in below when the content
        // arrives
        let mut incoming = NoteSummary {
            uuid: u.uuid,
            path: u.path.clone(),
            hlc: u.hlc.clone(),
            hash: content_hash.clone().or_else(|| u.hash.clone()).unwrap_or_default(),
            deleted: u.deleted,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: Vec::new(),
            // the adopt branch's write_base fills it after the insert below
            // (the merged branch sets its own summary explicitly)
            base_hash: None,
        };
        let beats_uuid = crate::merge::remote_should_apply(self.index.notes.get(&u.uuid), &incoming);
        let beats_path = self
            .index
            .notes
            .iter()
            .filter(|(_, s)| s.path == u.path && s.uuid != u.uuid && !s.deleted)
            .all(|(_, s)| crate::merge::a_beats_b(&incoming, s));

        // P0-4 / split-path: a DIFFERENT live note already occupies u.path
        // (a rename/move onto an occupied path, or two offline notes with the
        // same name). Do not destroy the victim and do not silently drop the
        // incoming one either — record the incoming version as a conflict and
        // keep the victim live (never a silent loss). Checked BEFORE the LWW
        // split so it applies whether the incoming version is newer or older.
        if !u.deleted {
            let victim = self
                .index
                .notes
                .iter()
                .find(|(_, s)| s.path == u.path && s.uuid != u.uuid && !s.deleted)
                .map(|(_, s)| s.clone());
            if let Some(victim) = victim {
                if let Some(theirs) = u.content.as_deref() {
                    self.record_conflict(u, &victim, theirs, peer_name);
                }
                self.absorb_clock(&u.hlc);
                self.save_index()?; // persist the absorbed clock
                return Ok(false);
            }
        }

        // 0.6 (H1): the sender's `forced` flag is self-reported. It is
        // honored ONLY against a pending conflict this vault actually holds
        // for that note from that device — the "keep ours" resolution the
        // flag exists to propagate. An unproved forced update flows through
        // the ordinary guards: never a silent overwrite.
        let forced_ok = u.forced && self.conflicts.has_pending_from(&u.uuid, &u.hlc.device);
        // A version the user already rejected with "keep ours" arrives again:
        // dropping it IS the resolution. It must be ignored on BOTH paths —
        // the winner path would re-ask (suppressed conflicts are not recorded)
        // and the loser path would fold its edits back in via a clean merge.
        if !u.deleted
            && !forced_ok
            && self
                .conflicts
                .is_suppressed(
                    &u.uuid,
                    content_hash
                        .as_deref()
                        .or(u.hash.as_deref())
                        .unwrap_or_default(),
                )
        {
            self.absorb_clock(&u.hlc);
            self.save_index()?;
            return Ok(false);
        }

        if !beats_uuid || !beats_path {
            // Loses LWW. The peer's version is stale, but it may still
            // contain edits we do not have: when both sides diverged from
            // the shared base, combine them (the merged version gets a fresh
            // HLC that beats both). A conflicting merge keeps ours live and
            // records the peer's version (threeway does that).
            let outcome = match self.crdt_reconcile(u, peer_name, false, peer)? {
                Some(o) => o,
                None => self.threeway(u, peer_name, false)?,
            };
            let is_noop = matches!(outcome, MergeOutcome::Noop);
            let merged = match outcome {
                MergeOutcome::Merged(m) => Some(m),
                _ => None,
            };
            if let Some(m) = merged {
                self.absorb_clock(&u.hlc);
                // crash window: the doc is persisted (inside crdt_reconcile),
                // the file is written here
                self.crash_if_armed()?;
                self.write_merged(u, &m)?;
                return Ok(true);
            }
            // the content is already shared (Noop) — adopt the newer
            // HLC for it so the LWW coordinate converges in one exchange
            // and the note stops being re-sent by the newer side.
            if is_noop {
                self.adopt_noop_hlc(u);
            }
            // Otherwise: if we did not know this uuid, remember it as a
            // tombstone (at the received HLC, so it cannot outlive the
            // path winner) instead of re-encountering it on every sync.
            if self.index.notes.get(&u.uuid).is_none() {
                self.index.notes.insert(
                    u.uuid,
                    NoteSummary {
                        uuid: u.uuid,
                        path: u.path.clone(),
                        hlc: u.hlc.clone(),
                        hash: String::new(),
                        deleted: true,
                        title: String::new(),
                        preview: String::new(),
                        encrypted: false,
                        assets: Vec::new(),
                        base_hash: None,
                    },
                );
                self.save_index()?;
            }
            return Ok(false);
        }

        self.absorb_clock(&u.hlc);
        // The note's PREVIOUS location (same uuid, different path) — a remote
        // move. The old file must go away here: if it stayed on disk with no
        // index entry pointing at its path, the next scan_and_repair would see
        // it as a "manually added file", read its frontmatter id (the same
        // uuid) and re-index it at the OLD path with a fresh (newest) HLC —
        // the note would fly back, overwriting the move, and flip on every
        // vault open.
        let prev = self.index.notes.get(&u.uuid).cloned();
        if u.deleted {
            // P0-3: a delete must not silently destroy a local divergent edit.
            // If we hold a version that diverged from the shared base, preserve
            // it in the conflict store (recoverable) before removing the file.
            let mut preserved = false;
            if let Some(p) = &prev {
                if !p.deleted {
                    if let (Ok(ours), Some(base)) = (
                        std::fs::read_to_string(self.abs_path(&p.path)),
                        self.read_base(&p.uuid),
                    ) {
                        if !textually_equal(&ours, &base) {
                            self.record_conflict(u, p, &ours, peer_name);
                            preserved = true;
                        }
                    }
                }
            }
            let abs = self.abs_path(&u.path);
            // the file lands in the trash (30-day retention) ALWAYS —
            // the conflict store above only kept DIVERGED edits, an
            // un-diverged file (no base, or content == base) just vanished.
            if let Err(e) = self.trash_file(&u.uuid, &abs) {
                tracing::warn!("cannot trash {} on remote delete: {e}", abs.display());
            }
            if abs.exists() {
                let _ = std::fs::remove_file(&abs);
            }
            // emptied folders are kept (same as on the sender)
            self.index.notes.insert(u.uuid, incoming);
            // a deleted note has no shared base, no CRDT state and no
            // pending conflicts (except one we just preserved above)
            self.remove_base(&u.uuid);
            self.remove_crdt(&u.uuid);
            if !preserved {
                self.conflicts.clear_for_note(&u.uuid);
            }
            self.conflicts.save()?;
        } else {
            let content = u
                .content
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("update for {} has no content", u.uuid))?;
                // The peer resolved a conflict on this note with "keep ours":
                // adopt their (now authoritative) version verbatim. A three-way
                // merge would fold OUR divergent edit back in against their
                // decision. Any conflict whose peer side is exactly this
                // version is moot (we now hold it) and is dropped.
                // 0.6 (H1): only when a pending conflict from THIS device
                // proves the flag — see `forced_ok` above.
                let outcome = if forced_ok {
                    let h = content_hash.clone().unwrap_or_else(|| body_hash(content));
                    self.conflicts.clear_adopted(&u.uuid, &h);
                    // the resolution is authoritative: their (resolved) full
                    // CRDT state replaces ours — the losing branch is dropped
                    // (and stale re-sends of it are suppressed by content
                    // hash, so the resolution cannot resurrect)
                    if let Some(state) = u.crdt.as_ref().filter(|s| !s.is_empty()) {
                        if let Some(doc) = self.adopt_crdt_state(&u.uuid, state) {
                            self.write_seed(&u.uuid, content, &doc.state_vector_pairs());
                        }
                    }
                    MergeOutcome::Adopt
                } else {
                    match self.crdt_reconcile(u, peer_name, true, peer)? {
                        Some(MergeOutcome::Adopt) => {
                            if let Some(state) = u.crdt.as_ref().filter(|s| !s.is_empty()) {
                                self.adopt_crdt_state(&u.uuid, state);
                            }
                            MergeOutcome::Adopt
                        }
                        Some(o) => o,
                        None => self.threeway(u, peer_name, true)?,
                    }
                };
            let is_noop = matches!(outcome, MergeOutcome::Noop);
            // crash window: the doc is persisted (inside crdt_reconcile /
            // adopt_crdt_state), the file is written in the arms below
            self.crash_if_armed()?;
            match outcome {
                // The note is new for us, we still hold the shared base, or it
                // is a clean move: adopt the peer's version verbatim with its
                // HLC. We have nothing unique to lose.
                MergeOutcome::Adopt => {
                    let with_id = frontmatter::ensure_id(content, &u.uuid.to_string());
                    if let Some(p) = &prev {
                        if !p.deleted {
                            // P1-5: the peer's version replaces our copy —
                            // keep the replaced version (it may sit at the
                            // old path when this is a move)
                            self.save_snapshot(&u.uuid, &self.abs_path(&p.path), &with_id);
                        }
                    }
                    let abs = self.abs_path(&u.path);
                    if let Some(parent) = abs.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    atomic_write(&abs, with_id.as_bytes())?;
                    // the file now holds the adopted content — the
                    // intent is done
                    self.clear_crdt_intent(&u.uuid);
                    incoming.hash = content_hash.clone().unwrap_or_else(|| body_hash(content));
                    (incoming.title, incoming.preview) = crate::note::title_preview(content);
                    incoming.encrypted = frontmatter::is_encrypted(content);
                    // the peer's asset BLOBS are written by the caller AFTER
                    // this returns, so the list here only covers files that
                    // already existed locally (refresh_assets fixes the rest)
                    incoming.assets = self.assets_of(content);
                    self.index.notes.insert(u.uuid, incoming);
                    // both sides now share exactly this version (store the
                    // base as the on-disk content, frontmatter included, so it
                    // always matches the file the three-way merge reads)
                    self.write_base(&u.uuid, &with_id)?;
                }
                // Both sides diverged and the merge combined them: write the
                // merged content under a fresh HLC (the clock already absorbed
                // the peer's, so this beats both sides).
                MergeOutcome::Merged(m) => {
                    let hlc = self.next_clock();
                    let with_id = frontmatter::ensure_id(&m, &u.uuid.to_string());
                    if let Some(p) = &prev {
                        if !p.deleted {
                            // P1-5: the merge result replaces our pre-merge
                            // version — keep it
                            self.save_snapshot(&u.uuid, &self.abs_path(&p.path), &with_id);
                        }
                    }
                    let abs = self.abs_path(&u.path);
                    if let Some(parent) = abs.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    atomic_write(&abs, with_id.as_bytes())?;
                    // the file now holds the merged content — the
                    // intent is done
                    self.clear_crdt_intent(&u.uuid);
                    let (title, preview) = crate::note::title_preview(&m);
                    self.index.notes.insert(
                        u.uuid,
                        NoteSummary {
                            uuid: u.uuid,
                            path: u.path.clone(),
                            hlc,
                            hash: body_hash(&m),
                            deleted: false,
                            title,
                            preview,
                            encrypted: frontmatter::is_encrypted(&m),
                            assets: self.assets_of(&m),
                            // the merge was derived AGAINST the pre-merge
                            // base: the updates we send must carry that hash,
                            // so the peer (whose base is still the pre-merge
                            // one) can verify the common ancestor. The base
                            // advances to the merge result once both sides
                            // hold it (reconcile_bases / the peer's own merge).
                            base_hash: self.base_hash_of(&u.uuid),
                        },
                    );
                }
                // Identical versions (nothing to do), or overlapping edits /
                // an un-mergeable move (the peer's version is in the conflict
                // store): our version stays live, nothing is written. The
                // update did NOT become the path winner.
                MergeOutcome::Noop | MergeOutcome::Conflict => {
                    // a Noop means the content is already shared —
                    // adopt the newer HLC for it (same content, same
                    // deletion state) so the LWW coordinate converges in
                    // one exchange and the note stops being re-sent.
                    if is_noop {
                        self.adopt_noop_hlc(u);
                    }
                    self.save_index()?; // persist the absorbed clock
                    return Ok(false);
                }
            }
        }
        if let Some(p) = &prev {
            if p.path != u.path {
                let old_abs = self.abs_path(&p.path);
                if old_abs.exists() {
                    let _ = std::fs::remove_file(&old_abs);
                }
                // the folder the note moved out of is kept when empty
            }
        }
        self.reconcile_path(&u.path)?;
        self.save_index()?;
        Ok(true)
    }

    /// Three-way merge of our live version of note `u` with the incoming
    /// version, using the stored base (the last version both sides shared).
    ///
    /// Golden rule: whenever the incoming version would overwrite a local
    /// version we diverged on and we cannot combine them cleanly, record a
    /// conflict (keeping both) instead of silently letting LWW pick one.
    fn threeway(
        &mut self,
        u: &NoteUpdate,
        peer_name: &str,
        winning: bool,
    ) -> Result<MergeOutcome> {
        let Some(p) = self.index.notes.get(&u.uuid).cloned() else {
            // Unknown uuid: a new note for us — adopt it.
            return Ok(MergeOutcome::Adopt);
        };
        if p.deleted {
            // We hold a tombstone (no local content to lose): resurrect.
            return Ok(MergeOutcome::Adopt);
        }
        if p.path != u.path {
            // Remote move/rename. A move cannot be three-way-merged with local
            // edits made at the old path. If we diverged there, preserve both
            // (conflict) — never lose the edit. Otherwise adopt the move.
            let diverged = matches!(
                (
                    std::fs::read_to_string(self.abs_path(&p.path)).ok(),
                    self.read_base(&u.uuid),
                ),
                // modulo line endings: a CRLF copy of the base is not a divergence
                (Some(ours), Some(base)) if !textually_equal(&ours, &base)
            );
            if diverged {
                if let Some(theirs) = u.content.as_deref() {
                    self.record_conflict(u, &p, theirs, peer_name);
                }
                return Ok(MergeOutcome::Conflict);
            }
            return Ok(MergeOutcome::Adopt);
        }
        let Some(theirs) = u.content.as_deref() else {
            // A live update carries content (deletes are handled by the caller).
            return Ok(MergeOutcome::Adopt);
        };
        let Some(base) = self.read_base(&u.uuid) else {
            // No common base recorded. If our content differs from the peer's
            // we cannot three-way merge. If we would otherwise let the peer
            // win (winner branch), preserve both (conflict) instead of a
            // silent LWW loss. If we already win (loser branch) we keep ours
            // anyway — no loss, so no conflict (the peer is just stale).
            let ours = std::fs::read_to_string(self.abs_path(&p.path)).ok();
            return match (winning, ours) {
                (true, Some(o)) if o != theirs => {
                    self.record_conflict(u, &p, theirs, peer_name);
                    Ok(MergeOutcome::Conflict)
                }
                _ => Ok(MergeOutcome::Adopt),
            };
        };
        let Some(ours) = std::fs::read_to_string(self.abs_path(&p.path)).ok() else {
            return Ok(MergeOutcome::Adopt);
        };
        if ours == base {
            if theirs == ours {
                // Identical: nothing to do.
                return Ok(MergeOutcome::Noop);
            }
            // We did not change since the shared version: take the peer's.
            return Ok(MergeOutcome::Adopt);
        }
        // Verify the common ancestor. The peer's update carries the hash of
        // ITS base sidecar (NoteSummary::base_hash). If it disagrees with the
        // base we hold, the version we would merge against is not the one
        // both sides actually shared — and a three-way result is only as good
        // as that base: a wrong base can silently discard one side's edits
        // (the v0.5.0 LWW gap). 0.6 (H2): a MISSING claim is just as
        // unverified — an older or hostile peer simply omits the field, and
        // lines our base holds that the peer's version never had read as peer
        // deletions and vanish. With an unverified common ancestor we never
        // auto-resolve: identical content needs no merge at all (and
        // reconcile_bases heals the stale base), otherwise the user decides.
        let our_base_hash = body_hash(&base);
        let verified = u
            .base_hash
            .as_deref()
            .is_some_and(|pb| pb == our_base_hash.as_str());
        if !verified {
            // The peer's base is not OUR base — but it may be OUR CURRENT
            // CONTENT: the peer branched from the version we hold now
            // (typical after one side resolved a conflict and the other
            // edited on top of it). Then the peer's version is verified:
            // it is a direct descendant of ours, so adopt it as-is.
            // (A MISSING claim proves nothing — never adopt on one.)
            if let Some(peer_base) = &u.base_hash {
                if peer_base.as_str() == body_hash(&ours) {
                    return Ok(MergeOutcome::Adopt);
                }
            }
            // identical TEXT (CRLF vs LF aside) needs no decision
            if textually_equal(theirs, &ours) {
                return Ok(MergeOutcome::Noop);
            }
            self.record_conflict(u, &p, theirs, peer_name);
            return Ok(MergeOutcome::Conflict);
        }
        // Both sides may have diverged. Note: `theirs == base` (the peer
        // reverted to the shared version) is NOT a special case — the merge
        // below resolves it to "keep ours", and writing ours under a fresh HLC
        // makes the peer converge to it on the next sync.
        //
        // Encrypted notes: the content is base64 ciphertext. A three-way LINE
        // merge of it is meaningless (a "merged" ciphertext would decrypt to
        // nothing), so diverged encrypted versions never auto-merge — they
        // always become a conflict the user resolves as keep-mine / keep-theirs.
        if frontmatter::is_encrypted(&ours)
            || frontmatter::is_encrypted(theirs)
            || frontmatter::is_encrypted(&base)
        {
            self.record_conflict(u, &p, theirs, peer_name);
            return Ok(MergeOutcome::Conflict);
        }
        match crate::threeway::merge(&base, &ours, theirs) {
            // A clean merge — or the merge result equals ours (the peer made no
            // net change / its change is a subset of ours). Writing it under a
            // fresh HLC keeps ours and makes the peer converge to it.
            crate::threeway::Merge::Ok(m) => Ok(MergeOutcome::Merged(m)),
            crate::threeway::Merge::Conflict => {
                self.record_conflict(u, &p, theirs, peer_name);
                Ok(MergeOutcome::Conflict)
            }
        }
    }

    /// Write a clean merge result: fresh HLC (newer than both sides, the
    /// clock already absorbed the peer's). The base sidecar KEEPS the
    /// pre-merge version: the merge was derived against it, so outgoing
    /// updates must carry its hash for the peer's verification; it advances
    /// to the merge result once both sides hold that result (reconcile_bases
    /// / the peer's own merge).
    /// the incoming update resolved to a Noop — we already hold this
    /// content. Adopt its newer HLC when the content and deletion state
    /// match (the coordinate is cosmetic then), so the LWW coordinate
    /// converges in one exchange and the note stops being re-sent by the
    /// newer side. A Conflict never adopts the HLC: there the content
    /// genuinely differs and the HLC is the conflict's coordinate.
    fn adopt_noop_hlc(&mut self, u: &NoteUpdate) {
        if let Some(local) = self.index.notes.get_mut(&u.uuid) {
            if local.deleted == u.deleted
                && local.hash == u.hash.clone().unwrap_or_default()
                && u.hlc > local.hlc
            {
                local.hlc = u.hlc.clone();
            }
        }
    }

    /// test hook: fires the injected crash (see `crdt_fault_after_doc_save`)
    /// — the process dies after the CRDT doc is persisted and before the
    /// markdown file is written (the window the intent journal covers).
    fn crash_if_armed(&self) -> Result<()> {
        #[cfg(test)]
        if self.crdt_fault_after_doc_save {
            bail!("injected crash: between the CRDT doc save and the file write");
        }
        Ok(())
    }

    fn write_merged(&mut self, u: &NoteUpdate, merged: &str) -> Result<()> {
        let hlc = self.next_clock();
        let with_id = frontmatter::ensure_id(merged, &u.uuid.to_string());
        if let Some(p) = self.index.notes.get(&u.uuid).filter(|s| !s.deleted) {
            // P1-5: the merge result replaces our pre-merge version — keep it
            self.save_snapshot(&u.uuid, &self.abs_path(&p.path), &with_id);
        }
        let abs = self.abs_path(&u.path);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("mkdir {}", parent.display()))?;
        }
        atomic_write(&abs, with_id.as_bytes())?;
        // the file now holds the merged content — the intent is done
        self.clear_crdt_intent(&u.uuid);
        let (title, preview) = crate::note::title_preview(merged);
        self.index.notes.insert(
            u.uuid,
            NoteSummary {
                uuid: u.uuid,
                path: u.path.clone(),
                hlc,
                hash: body_hash(merged),
                deleted: false,
                title,
                preview,
                encrypted: frontmatter::is_encrypted(merged),
                assets: self.assets_of(merged),
                // see the function doc: the base stays the pre-merge version
                base_hash: self.base_hash_of(&u.uuid),
            },
        );
        self.reconcile_path(&u.path)?;
        self.save_index()?;
        Ok(())
    }

    /// Keep the peer's version in the conflict store. Deduped by
    /// (note uuid, peer-version hash): a peer that re-sends the same version
    /// (its copy still wins LWW over ours) never stacks duplicates.
    pub(super) fn record_conflict(
        &mut self,
        u: &NoteUpdate,
        p: &NoteSummary,
        their_content: &str,
        peer_name: &str,
    ) {
        let their_hash = body_hash(their_content);
        // Already recorded (or rejected with "keep ours"): a peer re-sending
        // the same version on every sync must not re-store it.
        if self.conflicts.contains(&p.uuid, &their_hash) {
            return;
        }
        // 0.5.9 (M11): the byte budget. A peer that records unboundedly many
        // large conflicting versions would fill the disk; once the sidecar
        // budget is exhausted the version is NOT stored (it stays on the peer
        // and is re-requested — bounded cost, bounded disk).
        if !self.conflicts.fits_sidecar(their_content.len(), crate::conflict::MAX_CONFLICT_BYTES) {
            tracing::warn!(
                "conflict store byte budget exhausted: not storing the peer's version \
                 of {} ({peer_name}) — it stays on the peer",
                p.path
            );
            return;
        }
        let (title, preview) = crate::note::title_preview(their_content);
        let c = Conflict {
            id: Uuid::new_v4().to_string(),
            // Key the conflict by the NOTE's uuid (the live version we keep),
            // not the incoming update's — for a path collision the two differ.
            note_uuid: p.uuid,
            note_path: p.path.clone(),
            peer_name: peer_name.to_string(),
            peer_id: u.hlc.device.clone(),
            created_ms: crate::hlc::now_ms(),
            our_hash: p.hash.clone(),
            their_hash,
            their_hlc: u.hlc.clone(),
            their_title: title,
            their_preview: preview,
        };
        // P1-10: store the content FIRST. A conflict entry without its
        // content would be a silent loss — the peer's version marked "kept"
        // but unreadable, with its dedup key blocking re-creation. When the
        // sidecar cannot be written, do not record the conflict at all: the
        // peer still holds this (newer) version and re-sends it on the next
        // sync, where storage is retried.
        if let Err(e) = self.conflicts.write_sidecar(&c.id, their_content) {
            tracing::error!(
                "cannot store the peer's version of {} ({peer_name}): {e} — \
                 it stays on the peer and will be requested again on the next sync",
                p.path
            );
            return;
        }
        if !self.conflicts.add(c.clone()) {
            // duplicate / suppressed: drop the sidecar we just wrote
            self.conflicts.remove_sidecar(&c.id);
            return;
        }
        if let Err(e) = self.conflicts.save() {
            // the list cannot be persisted, so the entry would be lost on the
            // next open — roll it back (entry + sidecar) for a clean retry
            tracing::error!("cannot save the conflict list: {e} — rolling back");
            self.conflicts.remove(&c.id);
        }
    }

}
