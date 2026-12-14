//! Sync conflicts: peer versions that could not be auto-merged with the
//! local version of the same note.
//!
//! A conflict is never a silent loss: the local version stays live in the
//! note file, and the peer's version is kept here (metadata in
//! `conflicts.json`, content in a per-conflict sidecar) until the user
//! resolves it ("keep this version" / "keep the other one").

use crate::hlc::Hlc;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// 0.5.9 (M11): a peer can try to record unboundedly many conflicts (one per
/// divergent version) with arbitrarily large sidecars. Both the entry count
/// and the total sidecar bytes are capped so a hostile peer cannot fill the
/// disk or bloat conflicts.json without bound.
pub const MAX_CONFLICTS: usize = 10_000;
pub const MAX_CONFLICT_BYTES: u64 = 256 * 1024 * 1024;

/// A pending sync conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    /// Unique id (a v4 uuid); also the sidecar file name.
    pub id: String,
    /// The note this conflict belongs to.
    pub note_uuid: Uuid,
    /// The note's path when the conflict was recorded (display only — the
    /// note may be renamed or deleted before the conflict is resolved).
    pub note_path: String,
    /// Friendly name of the device that sent the conflicting version.
    pub peer_name: String,
    /// The (short) device id of the conflicting version (from its HLC).
    pub peer_id: String,
    /// When the conflict was recorded (unix ms).
    pub created_ms: u64,
    /// Hash of our live version at the moment of the conflict.
    pub our_hash: String,
    /// Hash of the peer's version. Together with `note_uuid` this is the
    /// dedup key: re-syncing the same version never stacks duplicates.
    pub their_hash: String,
    /// The peer version's HLC (re-absorbed when resolving "keep theirs").
    pub their_hlc: Hlc,
    /// Title/preview of the peer version, for the list row.
    #[serde(default)]
    pub their_title: String,
    #[serde(default)]
    pub their_preview: String,
}

/// On-disk shape of `conflicts.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    conflicts: Vec<Conflict>,
    /// (note uuid, peer-version hash) pairs the user already rejected with
    /// "keep ours". The peer keeps holding that newer version, so it arrives
    /// again on every sync — without the suppression list the same conflict
    /// would just be re-created forever.
    #[serde(default)]
    suppressed: Vec<Suppressed>,
    /// Notes whose "keep ours" resolution must still be PUSHED: their version
    /// is sent with `forced = true` until the peer's summary shows our hash.
    #[serde(default)]
    forced: Vec<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Suppressed {
    note_uuid: Uuid,
    their_hash: String,
}

#[derive(Debug, Clone, Default)]
pub struct ConflictStore {
    /// Vault root; the files live under `.spidernotes/`.
    root: PathBuf,
    items: Vec<Conflict>,
    suppressed: Vec<Suppressed>,
    forced: Vec<Uuid>,
}

impl ConflictStore {
    /// Load the store from `<vault>/.spidernotes/conflicts.json`
    /// (missing or broken file = no conflicts).
    pub fn open(vault_root: &Path) -> anyhow::Result<Self> {
        let p = vault_root.join(crate::index::Index::DIR).join("conflicts.json");
        let f: File = std::fs::read_to_string(&p)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        Ok(Self {
            root: vault_root.to_path_buf(),
            items: f.conflicts,
            suppressed: f.suppressed,
            forced: f.forced,
        })
    }

    /// A store that never persists (tests).
    pub fn memory() -> Self {
        Self::default()
    }

    pub fn list(&self) -> &[Conflict] {
        &self.items
    }

    pub fn get(&self, id: &str) -> Option<&Conflict> {
        self.items.iter().find(|c| c.id == id)
    }

    /// Add a conflict. Returns `false` (and adds nothing) when a conflict
    /// with the same note + peer version already exists, or when the user
    /// already rejected that version ("keep ours") — a peer re-sending the
    /// same version must not create duplicates or resurrect rejected ones.
    pub fn add(&mut self, c: Conflict) -> bool {
        // 0.5.9 (M11): the entry-count cap is checked first (and is what
        // bounds conflicts.json); a peer past the cap is rejected.
        if self.items.len() >= MAX_CONFLICTS {
            return false;
        }
        let seen = |x: &Uuid, h: &str| x == &c.note_uuid && h == &c.their_hash;
        let dup = self.items.iter().any(|x| seen(&x.note_uuid, &x.their_hash))
            || self.suppressed.iter().any(|x| seen(&x.note_uuid, &x.their_hash));
        if dup {
            return false;
        }
        self.items.push(c);
        true
    }

    /// Total bytes of the content sidecars on disk (`.md` + `.crdt`). Used
    /// for the byte budget (M11); a peer cannot grow it past
    /// [`MAX_CONFLICT_BYTES`].
    pub fn sidecar_bytes(&self) -> u64 {
        let dir = self.root.join(crate::index::Index::DIR).join("conflicts");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return 0;
        };
        rd.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
            .sum()
    }

    /// Whether a new sidecar of `new_bytes` fits within `budget` given the
    /// bytes already stored (M11). The cap is a parameter so tests can use a
    /// small budget; `record_conflict` passes [`MAX_CONFLICT_BYTES`].
    pub fn fits_sidecar(&self, new_bytes: usize, budget: u64) -> bool {
        self.sidecar_bytes().saturating_add(new_bytes as u64) <= budget
    }

    /// Whether this peer version is already recorded — as a conflict or
    /// rejected with "keep ours" — so callers can skip storing content that
    /// would be deduped away anyway.
    pub fn contains(&self, note_uuid: &Uuid, their_hash: &str) -> bool {
        self.items
            .iter()
            .any(|x| x.note_uuid == *note_uuid && x.their_hash == their_hash)
            || self
                .suppressed
                .iter()
                .any(|x| x.note_uuid == *note_uuid && x.their_hash == their_hash)
    }

    /// Remember that the user rejected this peer version ("keep ours"), so
    /// re-syncs of the same version do not recreate the conflict.
    pub fn suppress(&mut self, note_uuid: &Uuid, their_hash: &str) {
        if !self
            .suppressed
            .iter()
            .any(|x| &x.note_uuid == note_uuid && x.their_hash == their_hash)
        {
            self
                .suppressed
                .push(Suppressed { note_uuid: *note_uuid, their_hash: their_hash.into() });
        }
    }

    /// Whether the user already rejected this exact peer version with
    /// "keep ours" (as opposed to it being an open conflict).
    pub fn is_suppressed(&self, note_uuid: &Uuid, their_hash: &str) -> bool {
        self.suppressed
            .iter()
            .any(|x| x.note_uuid == *note_uuid && x.their_hash == their_hash)
    }

    /// The "keep ours" resolutions still waiting to be pushed (see `File`).
    pub fn is_forced(&self, uuid: &Uuid) -> bool {
        self.forced.iter().any(|x| x == uuid)
    }

    /// Mark a note's current version as a "keep ours" resolution to push.
    pub fn mark_forced(&mut self, uuid: Uuid) {
        if !self.forced.iter().any(|x| x == &uuid) {
            self.forced.push(uuid);
        }
    }

    /// The peer already holds our version — stop forcing it.
    pub fn clear_forced(&mut self, uuid: &Uuid) {
        self.forced.retain(|x| x != uuid);
    }

    pub fn forced_list(&self) -> Vec<Uuid> {
        self.forced.clone()
    }

    /// 0.6 (H1): does a PENDING conflict exist for this note from this
    /// device? The `forced` flag on an incoming update is honored only
    /// against one: the flag is self-reported, and an unconditional forced
    /// adopt would let any peer silently overwrite any note (bypassing the
    /// merge and conflict guards). `peer_id` is the (short) device id from
    /// the conflicting version's HLC — the same value `record_conflict`
    /// stores.
    pub fn has_pending_from(&self, note_uuid: &Uuid, peer_id: &str) -> bool {
        self.items
            .iter()
            .any(|c| c.note_uuid == *note_uuid && c.peer_id == peer_id)
    }

    /// Remove a conflict by id (also deletes its content + CRDT sidecars).
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|c| c.id != id);
        if self.items.len() == before {
            return false;
        }
        let _ = std::fs::remove_file(self.sidecar_path(id));
        let _ = std::fs::remove_file(self.crdt_sidecar_path(id));
        true
    }

    /// Delete a content sidecar without touching the list (orphan cleanup:
    /// the sidecar was written, but the conflict ended up not being kept).
    pub fn remove_sidecar(&self, id: &str) {
        let _ = std::fs::remove_file(self.sidecar_path(id));
    }

    /// Drop the conflicts of a note whose PEER side equals the version we
    /// just adopted (a forced "keep ours" from the peer made their version
    /// ours — the question is moot).
    pub fn clear_adopted(&mut self, note_uuid: &Uuid, adopted_hash: &str) {
        let ids: Vec<String> = self
            .items
            .iter()
            .filter(|c| c.note_uuid == *note_uuid && c.their_hash == adopted_hash)
            .map(|c| c.id.clone())
            .collect();
        for id in ids {
            self.remove(&id);
        }
    }

    /// Drop every conflict belonging to a note (the note was deleted).
    /// Returns the number removed.
    pub fn clear_for_note(&mut self, note_uuid: &Uuid) -> usize {
        let before = self.items.len();
        self.items
            .iter()
            .filter(|c| c.note_uuid == *note_uuid)
            .for_each(|c| {
                let _ = std::fs::remove_file(self.sidecar_path(&c.id));
            });
        self.items.retain(|c| c.note_uuid != *note_uuid);
        self.suppressed.retain(|x| x.note_uuid != *note_uuid);
        self.forced.retain(|x| x != note_uuid);
        before - self.items.len()
    }

    /// Persist the list (atomic-ish, 0600 like the trust list).
    pub fn save(&self) -> anyhow::Result<()> {
        let p = self
            .root
            .join(crate::index::Index::DIR)
            .join("conflicts.json");
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("mkdir {}", dir.display()))?;
        }
        let f = File {
            conflicts: self.items.clone(),
            suppressed: self.suppressed.clone(),
            forced: self.forced.clone(),
        };
        let mut raw = serde_json::to_string_pretty(&f)?;
        raw.push('\n');
        let tmp = crate::fsutil::random_tmp_name(&p);
        crate::fsutil::create_synced(&tmp, raw.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &p)?;
        crate::fsutil::sync_dir(p.parent());
        Ok(())
    }

    /// The peer's version stored with the conflict.
    pub fn read_their(&self, c: &Conflict) -> anyhow::Result<String> {
        std::fs::read_to_string(self.sidecar_path(&c.id))
            .with_context(|| format!("read conflict sidecar {}", c.id))
    }

    /// The peer's CRDT state stored with the conflict (0.5.3): "keep
    /// theirs" restores their full history, not just their text.
    pub fn write_crdt_sidecar(&self, id: &str, state: &[u8]) -> anyhow::Result<()> {
        let p = self.crdt_sidecar_path(id);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("mkdir {}", dir.display()))?;
        }
        let tmp = crate::fsutil::random_tmp_name(&p);
        crate::fsutil::create_synced(&tmp, state)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &p)?;
        crate::fsutil::sync_dir(p.parent());
        Ok(())
    }

    pub fn read_crdt_sidecar(&self, id: &str) -> Option<Vec<u8>> {
        std::fs::read(self.crdt_sidecar_path(id)).ok().filter(|b| !b.is_empty())
    }

    fn crdt_sidecar_path(&self, id: &str) -> PathBuf {
        self.root
            .join(crate::index::Index::DIR)
            .join("conflicts")
            .join(format!("{id}.crdt"))
    }

    /// Store the peer's version (0600: it is the user's note content).
    pub fn write_sidecar(&self, id: &str, content: &str) -> anyhow::Result<()> {
        let p = self.sidecar_path(id);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("mkdir {}", dir.display()))?;
        }
        // atomic + durable (P1-8): fsync'd temp file with 0600, then rename
        let tmp = crate::fsutil::random_tmp_name(&p);
        crate::fsutil::create_synced(&tmp, content.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &p)?;
        crate::fsutil::sync_dir(p.parent());
        Ok(())
    }

    fn sidecar_path(&self, id: &str) -> PathBuf {
        self.root
            .join(crate::index::Index::DIR)
            .join("conflicts")
            .join(format!("{id}.md"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct T(std::path::PathBuf);
    impl T {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!(
                "spidernotes-conf-{}-{}",
                std::process::id(),
                Uuid::new_v4()
            ));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }
    impl Drop for T {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mk(id: &str, uuid: Uuid, their_hash: &str) -> Conflict {
        Conflict {
            id: id.into(),
            note_uuid: uuid,
            note_path: "n.md".into(),
            peer_name: "peer".into(),
            peer_id: "peer".into(),
            created_ms: 1,
            our_hash: "o".into(),
            their_hash: their_hash.into(),
            their_hlc: Hlc::from_parts(1, 0, "peer".into()),
            their_title: String::new(),
            their_preview: String::new(),
        }
    }

    #[test]
    fn add_dedup_and_remove() {
        let t = T::new();
        let mut s = ConflictStore::open(&t.0).unwrap();
        let u = Uuid::new_v4();
        assert!(s.add(mk("a", u, "h1")));
        // same note + same peer version: duplicate
        assert!(!s.add(mk("b", u, "h1")));
        // same note, different version: new conflict
        assert!(s.add(mk("c", u, "h2")));
        // other note, same version: new conflict
        assert!(s.add(mk("d", Uuid::new_v4(), "h1")));
        assert_eq!(s.list().len(), 3);
        assert!(s.remove("a"));
        assert!(!s.remove("a"));
        assert_eq!(s.list().len(), 2);
    }

    #[test]
    fn suppressed_version_does_not_come_back() {
        let t = T::new();
        let mut s = ConflictStore::open(&t.0).unwrap();
        let u = Uuid::new_v4();
        assert!(s.add(mk("a", u, "h1")));
        // "keep ours": the conflict goes away, the version is suppressed
        s.remove("a");
        s.suppress(&u, "h1");
        s.save().unwrap();
        // re-sync of the same version: no new conflict
        let mut s2 = ConflictStore::open(&t.0).unwrap();
        assert!(!s2.add(mk("b", u, "h1")));
        assert!(s2.list().is_empty());
        // a DIFFERENT version of the same note is still a conflict
        assert!(s2.add(mk("c", u, "h2")));
    }

    #[test]
    fn persists_and_roundtrips() {
        let t = T::new();
        let mut s = ConflictStore::open(&t.0).unwrap();
        let u = Uuid::new_v4();
        assert!(s.add(mk("a", u, "h1")));
        s.write_sidecar("a", "their content").unwrap();
        s.save().unwrap();

        let mut s2 = ConflictStore::open(&t.0).unwrap();
        assert_eq!(s2.list().len(), 1);
        let c = s2.list()[0].clone();
        assert_eq!(c.id, "a");
        assert_eq!(s2.read_their(&c).unwrap(), "their content");

        // clearing for the note drops the record and the sidecar
        assert_eq!(s2.clear_for_note(&u), 1);
    }

    // 0.5.9 (M11): a peer can try to record unboundedly many conflicts (one
    // per divergent version). The store must cap the entry count so the
    // metadata (conflicts.json) and the sidecar count stay bounded.
    #[test]
    fn conflict_store_caps_entry_count() {
        let t = T::new();
        let mut s = ConflictStore::open(&t.0).unwrap();
        // 10_000 is the cap (MAX_CONFLICTS); a peer may try more
        let limit = 10_000usize;
        let mut added = 0usize;
        for i in 0..(limit + 100) {
            if s.add(mk(&format!("c{i}"), Uuid::new_v4(), &format!("h{i}"))) {
                added += 1;
            }
        }
        assert_eq!(added, limit, "the conflict count must be capped");
        assert_eq!(s.list().len(), limit);
    }

    // 0.5.9 (M11): the sidecar byte budget — a peer cannot grow the content
    // sidecars past MAX_CONFLICT_BYTES. The gate uses a small budget here so
    // the test is fast; record_conflict passes the real cap.
    #[test]
    fn conflict_sidecar_byte_budget() {
        let t = T::new();
        let s = ConflictStore::open(&t.0).unwrap();
        assert_eq!(s.sidecar_bytes(), 0);
        let chunk = "x".repeat(1024 * 1024); // 1 MiB
        s.write_sidecar("a", &chunk).unwrap();
        assert!(s.sidecar_bytes() >= chunk.len() as u64);
        // a 1 MiB budget already spent by 1 MiB: one more byte does not fit
        assert!(!s.fits_sidecar(1, chunk.len() as u64));
        // the real cap: 1 MiB used leaves the rest of the 256 MiB budget
        assert!(s.fits_sidecar(1, MAX_CONFLICT_BYTES));
        // a single sidecar larger than the whole budget never fits
        assert!(!s.fits_sidecar(MAX_CONFLICT_BYTES as usize + 1, MAX_CONFLICT_BYTES));
    }

    #[test]
    fn open_tolerates_missing_and_corrupted_file() {
        // A missing conflicts.json (first run) is just "no conflicts".
        let t = T::new();
        let s = ConflictStore::open(&t.0).unwrap();
        assert!(s.list().is_empty());

        // A corrupted conflicts.json must NOT crash or lose the ability to
        // open the vault: it degrades to "no conflicts" (the peer versions
        // stay on the peer and are re-requested on the next sync).
        let p = t.0.join(crate::index::Index::DIR).join("conflicts.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"{ this is not valid json !!!").unwrap();
        let mut s2 = ConflictStore::open(&t.0).unwrap();
        assert!(s2.list().is_empty());
        // and the store is still usable (a new conflict can be recorded)
        assert!(s2.add(mk("a", Uuid::new_v4(), "h1")));
    }
}
