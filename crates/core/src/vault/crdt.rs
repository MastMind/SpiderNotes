//! Per-note CRDT plumbing: docs, seeds, intent journal, shared bases, reconcile.

use super::*;

use crate::note::NoteSummary;
use crate::NoteUpdate;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;
use super::paths::textually_equal;
use super::sync::MergeOutcome;

/// intent journal entry: the CRDT doc was persisted AHEAD of the
/// markdown file (a merge/adopt result) and the process may have died
/// before the file write. `content` is the exact file text the doc holds;
/// `expected_hash` is the hash of the file as it was when the intent was
/// written. Roll-forward happens only while both sides are exactly where
/// the crash left them — anything else touching the file in the meantime
/// means the file is the user's truth again.
#[derive(Serialize, Deserialize)]
struct CrdtIntent {
    expected_hash: String,
    content: String,
}

impl Vault {
    /// A fresh 32-bit CRDT client id. 32-bit bound: yrs 0.21's update
    /// decoder reads client ids as u32, so a wider id would be silently
    /// truncated on the wire (corrupting history identity).
    pub(super) fn random_crdt_client() -> u64 {
        (Uuid::new_v4().as_u128() & 0xFFFF_FFFF).max(1) as u64
    }

    /// This session's CRDT client id (rotated on every `Vault::open` and
    /// after every full-replacement adopt, see those): one writer identity
    /// per open session across all notes. The fallback below is defensive —
    /// open() always sets a valid id, this only covers an index missing the
    /// field (corrupt / hand-written).
    pub(super) fn crdt_client(&mut self) -> u64 {
        if self.index.crdt_client.map_or(true, |c| c > 0xFFFF_FFFF) {
            let v = (Uuid::new_v4().as_u128() & 0xFFFF_FFFF) as u64;
            self.index.crdt_client = Some(v.max(1));
        }
        self.index.crdt_client.unwrap()
    }

    fn crdt_path(&self, uuid: &Uuid) -> PathBuf {
        crate::crdt::Manifest::dir(&self.root).join(format!("{uuid}.crdt"))
    }

    fn crdt_seed_path(&self, uuid: &Uuid) -> PathBuf {
        crate::crdt::Manifest::dir(&self.root).join(format!("{uuid}.seed"))
    }

    pub(super) fn crdt_shared_path(&self, uuid: &Uuid, peer_id: &str) -> PathBuf {
        crate::crdt::Manifest::dir(&self.root)
            .join("shared")
            .join(format!("{uuid}-{peer_id}"))
    }

    fn crdt_intent_path(&self, uuid: &Uuid) -> PathBuf {
        crate::crdt::Manifest::dir(&self.root)
            .join("intent")
            .join(uuid.to_string())
    }

    fn read_crdt_intent(&self, uuid: &Uuid) -> Option<CrdtIntent> {
        let raw = std::fs::read_to_string(self.crdt_intent_path(uuid)).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn write_crdt_intent(&self, uuid: &Uuid, content: &str, expected_hash: &str) {
        let intent = CrdtIntent {
            expected_hash: expected_hash.to_string(),
            content: content.to_string(),
        };
        let raw = match serde_json::to_string(&intent) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("cannot serialize CRDT intent for {uuid}: {e}");
                return;
            }
        };
        if let Err(e) = crate::fsutil::atomic_write(&self.crdt_intent_path(uuid), raw.as_bytes())
        {
            tracing::warn!("cannot write CRDT intent for {uuid}: {e}");
        }
    }

    pub(super) fn clear_crdt_intent(&self, uuid: &Uuid) {
        let _ = std::fs::remove_file(self.crdt_intent_path(uuid));
    }

    /// The seed content — the text this note's history was bootstrapped
    /// from (or canonically adopted). A verified merge base for any history
    /// that extends this seed. The content is checked against the hash
    /// recorded in the manifest — a truncated or corrupt seed means "no
    /// verified base" (the caller asks), never a fake clean merge with a
    /// duplicated tail (the same check `read_shared` applies to shared
    /// records).
    fn read_seed(&self, uuid: &Uuid) -> Option<String> {
        let m = &self.manifest;
        let hash = m.notes.get(uuid)?.seed_hash.clone();
        if hash.is_empty() {
            return None;
        }
        let c = std::fs::read_to_string(self.crdt_seed_path(uuid)).ok()?;
        (crate::note::sha256_hex(c.as_bytes()) == hash).then_some(c)
    }

    /// Record a new seed (bootstrap or adoption): content + the state
    /// vector it corresponds to. Atomic (a crash mid-write leaves the
    /// previous seed intact — a truncated seed would read as a fake merge
    /// base, see `read_seed`).
    pub(super) fn write_seed(&mut self, uuid: &Uuid, content: &str, sv: &[(u64, u32)]) {
        let p = self.crdt_seed_path(uuid);
        let _ = crate::fsutil::atomic_write(&p, content.as_bytes());
        if let Some(e) = self.manifest.notes.get_mut(uuid) {
            e.seed_sv = sv.to_vec();
            e.seed_hash = crate::note::sha256_hex(content.as_bytes());
        }
        self.manifest_mutated();
    }

    /// Load the note's CRDT doc, bootstrapping it from `file_content` when
    /// no state exists yet (migration: existing notes get their history
    /// from their current file — safe, repeatable, non-destructive). A
    /// CRDT failure degrades to the pre-0.5.3 sync path; it must never
    /// block editing or lose markdown.
    pub(super) fn load_or_bootstrap_crdt(
        &mut self,
        uuid: &Uuid,
        file_content: &str,
    ) -> Option<crate::crdt::NoteDoc> {
        let path = self.crdt_path(uuid);
        let client = self.crdt_client();
        let mut doc = if path.exists() {
            match crate::crdt::NoteDoc::load(&path, client) {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(
                        "CRDT state for {uuid} unreadable ({e}) — re-bootstrapping from the file"
                    );
                    let _ = std::fs::remove_file(&path);
                    self.rebootstraps += 1;
                    crate::crdt::NoteDoc::bootstrap(&path, client, file_content).ok()?
                }
            }
        } else if self.manifest.notes.contains_key(uuid) {
            // A known note with no state file: the state was lost (a crash,
            // a partial copy). Rebuild the history from the file and count
            // it for the sync report — the peer's full state heals it on a
            // later exchange (the disjoint canonical adoption when the
            // content matches).
            self.rebootstraps += 1;
            crate::crdt::NoteDoc::bootstrap(&path, client, file_content).ok()?
        } else {
            crate::crdt::NoteDoc::bootstrap(&path, client, file_content).ok()?
        };
        // The file is the user's truth. When the doc has drifted from it (a
        // legacy merge or an external edit wrote the file without the CRDT
        // layer), realign the doc's text while keeping its history. An
        // intent journal entry means the DOC is the truth — it was persisted
        // ahead of the file and the process died before the file write; roll
        // the file forward from the doc instead of rolling the merge back.
        if !textually_equal(&doc.content(), file_content) {
            let mut rolled_forward = false;
            if let Some(it) = self.read_crdt_intent(uuid) {
                let actual = crate::note::sha256_hex(file_content.as_bytes());
                if it.content == doc.content() && it.expected_hash == actual {
                    // both sides exactly where the crash left them: finish
                    // the merge/adopt by writing the file from the doc
                    if let Some(p) = self.index.notes.get(uuid).map(|s| s.path.clone()) {
                        match crate::fsutil::atomic_write(
                            &self.abs_path(&p),
                            doc.content().as_bytes(),
                        ) {
                            Ok(()) => {
                                tracing::info!(
                                    "CRDT intent roll-forward for {uuid}: file rewritten from the doc"
                                );
                                self.clear_crdt_intent(uuid);
                                rolled_forward = true;
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "CRDT intent roll-forward for {uuid} failed: {e} — realigning the doc to the file"
                                );
                            }
                        }
                    }
                } else {
                    tracing::warn!(
                        "stale CRDT intent for {uuid} (doc or file changed meanwhile) — realigning the doc to the file"
                    );
                    self.clear_crdt_intent(uuid);
                }
            }
            if !rolled_forward && doc.set_content(file_content).is_err() {
                return None;
            }
        }
        // the seed (and the manifest entry) is recorded exactly once: when
        // the history is created. Without the manifest entry the note would
        // be invisible to the state-vector frame — the peer would never
        // learn the state exists.
        if !self.manifest.notes.contains_key(uuid) {
            let sv = doc.state_vector_pairs();
            let file_hash = std::fs::read(&path)
                .ok()
                .map(|b| crate::note::sha256_hex(&b))
                .unwrap_or_default();
            // atomic seed write (see `write_seed`)
            let sp = self.crdt_seed_path(uuid);
            let _ = crate::fsutil::atomic_write(&sp, file_content.as_bytes());
            self.manifest.notes.insert(
                *uuid,
                crate::crdt::Entry {
                    sv: sv.clone(),
                    file_hash,
                    seed_sv: sv.clone(),
                    seed_hash: crate::note::sha256_hex(file_content.as_bytes()),
                    shared: Default::default(),
                    shared_sv: Default::default(),
                },
            );
            self.manifest_mutated();
        }
        Some(doc)
    }

    /// Persist a doc's state and refresh the manifest cache (SV + hash).
    /// when the doc's content differs from the markdown file, the doc
    /// is AHEAD — a merge/adopt result whose file write happens later in
    /// the caller. The intent journal records that, so a crash in between
    /// is rolled FORWARD (file from doc) on the next open instead of being
    /// rolled back (doc to file) by `load_or_bootstrap_crdt`.
    /// `apply_remote` with collision accounting: a state that advances the
    /// clock of our own session client (a writer-id collision) is refused
    /// and counted for the sync report; the doc on disk stays as it was.
    fn apply_remote_tracked(&mut self, doc: &mut crate::crdt::NoteDoc, state: &[u8]) -> bool {
        match doc.apply_remote(state) {
            Ok(r) if r.writer_id_collision => {
                self.crdt_collisions += 1;
                false
            }
            Ok(_) => true,
            Err(_) => false,
        }
    }

    pub(super) fn save_crdt(&mut self, uuid: &Uuid, doc: &crate::crdt::NoteDoc) {
        if let Err(e) = doc.save() {
            tracing::warn!("cannot persist CRDT state for {uuid}: {e}");
            return;
        }
        let file_hash = std::fs::read(self.crdt_path(uuid))
            .ok()
            .map(|b| crate::note::sha256_hex(&b))
            .unwrap_or_default();
        self.manifest.upsert(*uuid, doc.state_vector_pairs(), file_hash);
        self.manifest_mutated();
        if let Some(p) = self.index.notes.get(uuid).filter(|s| !s.deleted) {
            if let Ok(file) = std::fs::read_to_string(self.abs_path(&p.path)) {
                if !textually_equal(&doc.content(), &file) {
                    self.write_crdt_intent(
                        uuid,
                        &doc.content(),
                        &crate::note::sha256_hex(file.as_bytes()),
                    );
                }
            }
        }
    }

    /// Rebuild this note's doc from a peer's full state (adoption: their
    /// history becomes ours). Returns the doc on success.
    pub(super) fn adopt_crdt_state(&mut self, uuid: &Uuid, state: &[u8]) -> Option<crate::crdt::NoteDoc> {
        // I5: a full replacement drops our ops, so the next edit must not
        // continue a client whose clocks a peer may still hold with OTHER
        // content (we adopt a state that lacks our recently sent ops, then
        // re-edit under the old client: same (client, clock), different
        // content — yrs keeps the first-integrated item and drops the new
        // edit, I2). Rotate the writer id FIRST so the rebuilt doc (and
        // everything edited through it) starts under a fresh client.
        let client = Self::random_crdt_client();
        self.index.crdt_client = Some(client);
        let doc = crate::crdt::NoteDoc::adopt_state(&self.crdt_path(uuid), client, state)
            .inspect_err(|e| tracing::warn!("CRDT adopt for {uuid} failed: {e}"))
            .ok()?;
        self.save_crdt(uuid, &doc);
        Some(doc)
    }

    /// Drop a note's CRDT state (the note was deleted).
    pub(super) fn remove_crdt(&mut self, uuid: &Uuid) {
        let _ = std::fs::remove_file(self.crdt_path(uuid));
        let _ = std::fs::remove_file(self.crdt_seed_path(uuid));
        self.clear_crdt_intent(uuid);
        self.manifest.notes.remove(uuid);
        self.manifest_mutated();
    }

    /// Record the last content we and `peer_id` both held for this note —
    /// a TRUE convergence point (recorded only after both sides held
    /// exactly this content), usable as a verified merge base later.
    /// `sv` is the state vector of the doc that holds exactly this content:
    /// the record is only ever used as a base while both sides' current
    /// state vectors still extend it.
    pub(super) fn record_shared(
        &mut self,
        uuid: &Uuid,
        peer_id: &str,
        content: &str,
        sv: &[(u64, u32)],
    ) {
        // atomic write — a crash mid-write leaves the previous record
        // intact (a corrupt record is rejected by `read_shared`'s hash
        // check anyway, but truncation would needlessly lose the base).
        // A FAILED write must not update the manifest: a manifest entry
        // without its file is rejected on every read (hash mismatch) and
        // would silently demote this peer's anchor to the stale seed.
        let p = self.crdt_shared_path(uuid, peer_id);
        if let Err(e) = crate::fsutil::atomic_write(&p, content.as_bytes()) {
            tracing::error!(
                "cannot persist the shared record for {uuid} ({peer_id}): {e} — \
                 the previous record stays authoritative"
            );
            return;
        }
        if let Some(e) = self.manifest.notes.get_mut(uuid) {
            e.shared
                .insert(peer_id.to_string(), crate::note::sha256_hex(content.as_bytes()));
            e.shared_sv.insert(peer_id.to_string(), sv.to_vec());
        }
        self.manifest_mutated();
    }

    /// Send-side counterpart of record_shared: we stream the peer our full
    /// state and its advertised state vector is a STRICT subset of ours, so
    /// it adopts our state this session and (our content, our SV) becomes a
    /// verified convergence point for the next one. Without this, a
    /// sender-only device (never the receiver of the note) has no shared
    /// record at all and every later exchange falls back to the stale seed.
    pub fn record_outgoing_shared(
        &mut self,
        uuid: &Uuid,
        peer_id: &str,
        content: &str,
        sv: &[(u64, u32)],
    ) {
        self.record_shared(uuid, peer_id, content, sv);
    }

    /// The last content shared with `peer_id` (verified against the
    /// manifest hash), if recorded.
    fn read_shared(&self, uuid: &Uuid, peer_id: &str) -> Option<String> {
        let m = &self.manifest; // in-memory manifest
        let hash = m.notes.get(uuid)?.shared.get(peer_id)?.clone();
        let c = std::fs::read_to_string(self.crdt_shared_path(uuid, peer_id)).ok()?;
        (crate::note::sha256_hex(c.as_bytes()) == hash).then_some(c)
    }

    /// (uuid, sv) for every live note that has CRDT state — the input of
    /// the sender-side delta computation.
    pub fn crdt_states(&self) -> Vec<(crate::Uuid, Vec<(u64, u32)>)> {
        let m = &self.manifest; // in-memory manifest
        m.notes
            .iter()
            .filter(|(uuid, _)| {
                self.index
                    .notes
                    .get(uuid)
                    .is_some_and(|s| !s.deleted)
            })
            .map(|(uuid, e)| (*uuid, e.sv.clone()))
            .collect()
    }

    /// The note's full CRDT state (the persisted state-as-update bytes),
    /// or None when the note has no state yet.
    pub fn crdt_full_state(&self, uuid: &Uuid) -> Option<Vec<u8>> {
        let b = std::fs::read(self.crdt_path(uuid)).ok()?;
        (!b.is_empty()).then_some(b)
    }

    /// The state-vector frame for this device: every live note's (sv,
    /// seed hash), built from the manifest cache — no doc parsing.
    pub fn crdt_state_frame(&self) -> Vec<crate::crdt::NoteState> {
        let m = &self.manifest; // in-memory manifest
        m.notes
            .iter()
            .filter(|(uuid, _)| {
                self.index
                    .notes
                    .get(uuid)
                    .is_some_and(|s| !s.deleted)
            })
            .map(|(uuid, e)| crate::crdt::NoteState {
                uuid: *uuid,
                sv: e.sv.clone(),
                seed_hash: (!e.seed_hash.is_empty()).then(|| e.seed_hash.clone()),
            })
            .collect()
    }

    /// The verified merge base for a CRDT update from `u`, if one exists:
    /// (1) the last content we both held, when its recorded state vector is
    /// still contained in BOTH current state vectors (verified); (2)
    /// our seed, when the peer's history provably extends it (their SV
    /// contains our seed client); (3) our seed, when the peer advertises
    /// the same seed hash (independent bootstraps of the same file —
    /// migration). The verified last-shared base is checked FIRST: it is
    /// newer than the seed, so a re-edit of already-synced content merges
    /// against the version the peer actually holds. None → the legacy
    /// path (its base sidecar + verification + ask) decides.
    fn crdt_base_for(
        &self,
        u: &NoteUpdate,
        their_sv: &[(u64, u32)],
        their_seed_hash: Option<&str>,
        our_sv: &[(u64, u32)],
    ) -> Option<String> {
        let m = &self.manifest; // in-memory manifest
        let e = m.notes.get(&u.uuid)?;
        // (1) the last content we both held — usable only while verified:
        // the recorded state vector must still be a subset of both current
        // state vectors. A full-replacement adopt on either side orphans an
        // unverified record; records written before 0.5.4 carry no
        // vector and are never used as a base.
        if let Some(shared) = self.read_shared(&u.uuid, &u.hlc.device) {
            if let Some(rec_sv) = e.shared_sv.get(&u.hlc.device) {
                if crate::crdt::sv_subset(rec_sv, their_sv)
                    && crate::crdt::sv_subset(rec_sv, our_sv)
                {
                    return Some(shared);
                }
            }
        }
        // (2) our seed, when the peer's history provably extends it: at
        // least one client of the seed's state vector appears in the peer's
        // vector at an equal or later clock (their history contains the
        // seed's items).
        if e.seed_sv
            .iter()
            .any(|(sc, sk)| their_sv.iter().any(|(c, k)| c == sc && k >= sk))
        {
            return self.read_seed(&u.uuid);
        }
        // (3) the peer advertises the same seed hash.
        if let Some(their_seed) = their_seed_hash {
            if !e.seed_hash.is_empty() && their_seed == e.seed_hash {
                return self.read_seed(&u.uuid);
            }
        }
        None
    }

    /// 0.5.3 content decision for an incoming CRDT update (winner and
    /// loser branches alike), replacing the blind LWW+base merge:
    ///
    /// - shared histories: three-way against a VERIFIED base (seed or
    ///   last-shared content) — disjoint edits merge (the CRDT union is
    ///   applied to our doc), overlapping edits become conflicts;
    /// - disjoint histories (independent bootstraps): equal content →
    ///   canonical adoption (the lexicographically smaller full state
    ///   wins on BOTH sides — one canonical history); different content →
    ///   three-way against the seeds, or a conflict when the base cannot
    ///   be verified (never a silent auto-pick);
    /// - unknown/tombstoned local note: adopt the peer's full state.
    ///
    /// Returns `None` when there is no CRDT state to use (older peer,
    /// delete, or no verifiable base) — the caller then runs the legacy
    /// three-way path.
    pub(super) fn crdt_reconcile(
        &mut self,
        u: &NoteUpdate,
        peer_name: &str,
        winning: bool,
        peer: Option<&crate::crdt::NoteState>,
    ) -> Result<Option<MergeOutcome>> {
        let Some(state) = u.crdt.as_ref().filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let Some(theirs) = u.content.as_deref().filter(|_| !u.deleted) else {
            return Ok(None);
        };

        // Unknown note or local tombstone:
        let Some(p) = self
            .index
            .notes
            .get(&u.uuid)
            .cloned()
            .filter(|s| !s.deleted)
        else {
            let tombstone = self.index.notes.get(&u.uuid).is_some_and(|s| s.deleted);
            if tombstone && !winning {
                // Our delete is newer: the version is stale, keep the
                // tombstone (the legacy path keeps it too).
                return Ok(None);
            }
            // Unknown note (new for us) or a stale tombstone: adopting the
            // peer's full state is exactly right. Record the adopted content
            // as our seed: our history now provably extends the peer's, so
            // the seed is a verified base for every later three-way.
            if let Some(doc) = self.adopt_crdt_state(&u.uuid, state) {
                let sv = doc.state_vector_pairs();
                self.write_seed(&u.uuid, theirs, &sv);
                self.record_shared(&u.uuid, &u.hlc.device, theirs, &sv);
            }
            return Ok(Some(MergeOutcome::Adopt));
        };

        let Ok(file_content) = std::fs::read_to_string(self.abs_path(&p.path)) else {
            // The file is gone (deleted out-of-band): the legacy path
            // decides (it adopts the peer's version).
            return Ok(None);
        };
        let mut doc = match self.load_or_bootstrap_crdt(&u.uuid, &file_content) {
            Some(d) => d,
            None => return Ok(None), // degrade to the legacy path
        };
        let my_content = doc.content();
        let client = self.crdt_client();
        let Ok(their_doc) = crate::crdt::NoteDoc::from_state(client, state) else {
            tracing::warn!("cannot decode the peer's CRDT state for {} ({peer_name})", u.uuid);
            return Ok(None);
        };
        let their_sv = their_doc.state_vector_pairs();
        let their_seed_hash = peer.and_then(|p| p.seed_hash.as_deref());

        // Remote move: the note's path changed. A move is never three-way
        // merged — if we diverged locally (our file differs from the last
        // shared version), preserve both; otherwise adopt the move verbatim
        // (the peer's state becomes ours, the file follows the path).
        if p.path != u.path {
            let diverged = matches!(
                (
                    std::fs::read_to_string(self.abs_path(&p.path)).ok(),
                    self.read_base(&u.uuid),
                ),
                // modulo line endings: a CRLF copy of the base is not a divergence
                (Some(ours), Some(base)) if !textually_equal(&ours, &base)
            );
            if diverged {
                self.record_conflict_crdt(u, &p, theirs, state, peer_name);
                return Ok(Some(MergeOutcome::Conflict));
            }
            if winning {
                if doc.shares_history(&their_sv) {
                    if self.apply_remote_tracked(&mut doc, state) {
                        self.save_crdt(&u.uuid, &doc);
                        self.record_shared(&u.uuid, &u.hlc.device, theirs, &doc.state_vector_pairs());
                    }
                } else if let Some(d) = self.adopt_crdt_state(&u.uuid, state) {
                    let sv = d.state_vector_pairs();
                    self.write_seed(&u.uuid, theirs, &sv);
                    self.record_shared(&u.uuid, &u.hlc.device, theirs, &sv);
                }
                // (no record when neither apply nor adopt succeeded: the
                // local doc does not hold `theirs`, so nothing is verified)
                return Ok(Some(MergeOutcome::Adopt));
            }
            // Stale move (we hold an equal-or-newer version): keep ours.
            return Ok(Some(MergeOutcome::Noop));
        }

        if !doc.shares_history(&their_sv) {
            // Disjoint histories: never merge blindly (identical text with
            // different item identities would corrupt on a raw CRDT merge).
            if textually_equal(&my_content, theirs) {
                // Equal content: canonical adoption. The lexicographically
                // smaller full state wins on BOTH sides (deterministic),
                // leaving one canonical history for the note.
                if state < &doc.full_state() {
                    if let Some(d) = self.adopt_crdt_state(&u.uuid, state) {
                        self.write_seed(&u.uuid, theirs, &d.state_vector_pairs());
                    }
                }
                // Content is identical: the legacy path handles the summary
                // (Noop, or a clean move) exactly as before 0.5.3.
                return Ok(None);
            }
            // Different content: three-way against the seeds, and only when
            // the seeds verifiably match — otherwise a conflict (the v0.5.1
            // rule: an unverified ancestor never auto-resolves).
            let seed_ok = match (self.read_seed(&u.uuid), their_seed_hash) {
                (Some(seed), Some(peer_seed)) => {
                    crate::note::sha256_hex(seed.as_bytes()) == peer_seed
                }
                _ => false,
            };
            if !seed_ok {
                self.record_conflict_crdt(u, &p, theirs, state, peer_name);
                return Ok(Some(MergeOutcome::Conflict));
            }
            let seed = self.read_seed(&u.uuid).unwrap();
            // The three-way merge is side-LOCAL: it orders same-position
            // concurrent inserts "ours first" (threeway::merge), so the two
            // sides compute DIFFERENT texts for the same (seed, ours,
            // theirs) — and disjoint histories stay disjoint after the merge
            // (no common client), so the next exchange would merge the two
            // different texts against the same seed and DUPLICATE the
            // concurrent lines on every round (unbounded growth). Both
            // sides therefore compute BOTH orders and keep the
            // lexicographically smaller text: the choice is identical on
            // every device, the content converges in THIS exchange, and the
            // histories converge on the next one (canonical adoption of the
            // equal result). The Conflict verdict is symmetric
            // (hunks_overlap is order-insensitive), so either order's
            // verdict is the one both sides reach.
            let ours_first = crate::threeway::merge(&seed, &my_content, theirs);
            let theirs_first = crate::threeway::merge(&seed, theirs, &my_content);
            return match (ours_first, theirs_first) {
                (crate::threeway::Merge::Ok(a), crate::threeway::Merge::Ok(b)) => {
                    let m = if a <= b { a } else { b };
                    // Content converges now; the histories converge on the
                    // next exchange (canonical adoption of the equal result).
                    if doc.set_content(&m).is_ok() {
                        self.save_crdt(&u.uuid, &doc);
                    }
                    self.write_base(&u.uuid, &seed)?;
                    self.record_shared(&u.uuid, &u.hlc.device, &m, &doc.state_vector_pairs());
                    Ok(Some(MergeOutcome::Merged(m)))
                }
                _ => {
                    self.record_conflict_crdt(u, &p, theirs, state, peer_name);
                    Ok(Some(MergeOutcome::Conflict))
                }
            };
        }

        // Shared histories: the CRDT guarantees convergence; the guard only
        // decides whether to let it through or ask the user.
        let our_sv = doc.state_vector_pairs();
        // The descendant fast path (0.5.6), checked BEFORE any base lookup:
        // our state vector is contained in the peer's — we hold NO unique
        // ops, so the peer's history is a strict superset of ours and its
        // text is the state our own ops already led to. Take it as-is: no
        // base (stored or otherwise), no three-way, no clock comparison.
        // This keeps a passive device quiet no matter how stale its base
        // anchor got (a pre-0.5.4 shared record without a vector, a sync
        // that died between the doc save and the shared-record write, a
        // lost sidecar) — the history itself is the anchor.
        // The peer's state must not advance the clock of OUR OWN client:
        // if it does, the peer is another writer under our session id
        // (a birthday collision, or a corrupt state) — the "their history
        // is a superset of ours" premise below stops holding (their items
        // under our id are not our items) and adopting their state would
        // drop our edits. A well-behaved peer holds our client at exactly
        // our clock (it received our latest state) or not at all.
        let our_me = our_sv
            .iter()
            .find(|(c, _)| *c == client)
            .map(|(_, k)| *k)
            .unwrap_or(0);
        let their_me = their_sv
            .iter()
            .find(|(c, _)| *c == client)
            .map(|(_, k)| *k)
            .unwrap_or(0);
        if crate::crdt::sv_subset(&our_sv, &their_sv)
            && their_me <= our_me
            && !textually_equal(&my_content, theirs)
        {
            let applied = self.apply_remote_tracked(&mut doc, state);
            if applied {
                self.save_crdt(&u.uuid, &doc);
                self.record_shared(
                    &u.uuid,
                    &u.hlc.device,
                    theirs,
                    &doc.state_vector_pairs(),
                );
            }
            if winning {
                // Adopt verbatim (their HLC is the newer coordinate; the
                // Adopt branch writes the file and advances the base).
                return Ok(Some(MergeOutcome::Adopt));
            }
            // We hold a newer HLC (e.g. after a merge) but no unique ops:
            // their content is still the superset state — publish it under
            // a fresh HLC that beats both, exactly like a clean merge.
            return Ok(Some(MergeOutcome::Merged(theirs.to_string())));
        }
        let Some(base) = self.crdt_base_for(u, &their_sv, their_seed_hash, &our_sv) else {
            // No verifiable base: the legacy path (its base sidecar +
            // verification + ask) decides.
            return Ok(None);
        };
        if textually_equal(&my_content, &base) {
            // We did not change since this shared version: the peer's
            // version is a direct descendant of it.
            if winning {
                // Take it verbatim (the Adopt branch writes the file and
                // advances the base to the peer's content) — the same
                // outcome the legacy path reaches for ours == base.
                if self.apply_remote_tracked(&mut doc, state) {
                    self.save_crdt(&u.uuid, &doc);
                    self.record_shared(&u.uuid, &u.hlc.device, theirs, &doc.state_vector_pairs());
                }
                return Ok(Some(MergeOutcome::Adopt));
            }
            // We hold an equal-or-newer version (the peer is stale): keep ours.
            return Ok(Some(MergeOutcome::Noop));
        }
        if crate::note::body_hash(&my_content) == crate::note::body_hash(theirs)
            || textually_equal(&my_content, theirs)
        {
            // Identical content: nothing to decide. Merge the peer's
            // history into ours INSTEAD of replacing the doc: a full
            // adopt would drop our ops and restart our client's clock under
            // clocks the peer already holds with other content — the next
            // edit collides on (client, clock) and is silently dropped.
            // Concurrent identical edits double on a raw merge (yrs keeps
            // both inserts), so correct the text to the shared content
            // deterministically — the same pattern as the Merged branch.
            // Both sides hold exactly this content: a verified shared base.
            if self.apply_remote_tracked(&mut doc, state) {
                if doc.content() != theirs {
                    if let Err(e) = doc.set_content(theirs) {
                        tracing::warn!(
                            "cannot correct CRDT content for {} after merge: {e}",
                            u.uuid
                        );
                    }
                }
                self.save_crdt(&u.uuid, &doc);
                self.record_shared(&u.uuid, &u.hlc.device, theirs, &doc.state_vector_pairs());
            }
            return Ok(Some(MergeOutcome::Noop));
        }
        if crate::frontmatter::is_encrypted(&my_content)
            || crate::frontmatter::is_encrypted(theirs)
        {
            // ciphertext never three-way-merges (same rule as the legacy)
            self.record_conflict_crdt(u, &p, theirs, state, peer_name);
            return Ok(Some(MergeOutcome::Conflict));
        }
        match crate::threeway::merge(&base, &my_content, theirs) {
            crate::threeway::Merge::Ok(m) => {
                // Apply the peer's state onto OURS: the union of both
                // histories (idempotent — shared items are skipped). The
                // three-way result is a CONFLICT DETECTOR only: the
                // content result is the CRDT union itself — it is computed
                // identically on every device, so it converges by
                // construction. Forcing each side's own three-way text
                // instead (which orders same-position concurrent inserts by
                // "ours first") made the two sides' files diverge, and the
                // stale shared record written with that text could roll
                // back the peer's lines on the next exchange.
                //
                // The one correction kept: concurrent IDENTICAL edits
                // double on a raw union (yrs keeps both inserts), and the
                // three-way collapses them — when the union differs from
                // the three-way text only by duplicated lines, that text
                // IS the deduplicated union, so take it.
                // A decode error leaves the doc untouched; a writer-id
                // COLLISION has already integrated the peer's items into
                // the in-memory doc, so its SV must not be recorded either
                // (it would mix two histories under our own client id).
                let (applied, collision) = match doc.apply_remote(state) {
                    Ok(r) => (!r.writer_id_collision, r.writer_id_collision),
                    Err(_) => (false, false),
                };
                if collision {
                    self.crdt_collisions += 1;
                }
                if applied {
                    let dc = doc.content();
                    if dc != m && crate::crdt::is_dedup_of(&dc, &m) {
                        if let Err(e) = doc.set_content(&m) {
                            tracing::warn!(
                                "cannot dedupe CRDT content for {} after merge: {e}",
                                u.uuid
                            );
                        }
                    }
                    self.save_crdt(&u.uuid, &doc);
                }
                // The merge was derived against THIS base: make the legacy
                // write_merged carry its hash for the peer's verification.
                self.write_base(&u.uuid, &base)?;
                // Record what the doc ACTUALLY holds at this state (the
                // union, or the deduplicated text) — never a side-local
                // three-way variant. On a collision the doc was not
                // persisted, so no new shared record is written either.
                let merged = if applied { doc.content() } else { m };
                if !collision {
                    self.record_shared(&u.uuid, &u.hlc.device, &merged, &doc.state_vector_pairs());
                }
                Ok(Some(MergeOutcome::Merged(merged)))
            }
            crate::threeway::Merge::Conflict => {
                self.record_conflict_crdt(u, &p, theirs, state, peer_name);
                Ok(Some(MergeOutcome::Conflict))
            }
        }
    }

    /// record_conflict + the peer's CRDT state as a sidecar, so
    /// "keep theirs" can restore their full history, not just their text.
    fn record_conflict_crdt(
        &mut self,
        u: &NoteUpdate,
        p: &NoteSummary,
        their_content: &str,
        their_state: &[u8],
        peer_name: &str,
    ) {
        self.record_conflict(u, p, their_content, peer_name);
        let their_hash = crate::note::body_hash(their_content);
        if let Some(c) = self
            .conflicts
            .list()
            .iter()
            .find(|c| c.note_uuid == p.uuid && c.their_hash == their_hash)
        {
        if !their_state.is_empty() {
            if let Err(e) = self.conflicts.write_crdt_sidecar(&c.id, their_state) {
                tracing::warn!("cannot store the peer's CRDT state for a conflict: {e}");
            }
        }
        }
    }

}
