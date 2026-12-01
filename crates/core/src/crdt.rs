//! Per-note CRDT documents (yrs, the pure-Rust Yjs port) — the content
//! substrate of 0.5.3 sync.
//!
//! The markdown file stays the user-facing projection; each note additionally
//! has a causal text document at `.spidernotes/crdt/<uuid>.crdt`. Because
//! updates are idempotent and commutative, duplicate delivery, arbitrary sync
//! order and offline catch-up become properties of the data instead of
//! merge-base bookkeeping.
//!
//! Identity model: a note's history is created exactly once — either when the
//! first 0.5.3 device bootstraps it from the markdown file (the "seed") or
//! when a device receives the note's state from a peer (adoption). Two
//! devices that independently bootstrapped the same text hold DISJOINT
//! histories (different item identities for identical bytes); merging those
//! blindly would corrupt the text. Disjoint histories are reconciled at the
//! content level instead: equal content → canonical adoption (the smaller
//! encoded state wins on both sides — deterministic); different content →
//! three-way merge against the seed (see `Vault`). Once histories share at
//! least one client, plain CRDT delta exchange converges with no base at all.
//!
//! The proven three-way merge remains the user-visible conflict DECISION
//! layer: before a remote state is applied, overlapping changes are detected
//! and quarantined as conflicts instead of being interleaved into garbled
//! text.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use uuid::Uuid;
use yrs::types::text::Text;
use yrs::updates::decoder::Decode;
use yrs::{Doc, GetString, ReadTxn, StateVector, Transact, Update};

/// The CRDT state lives under `.spidernotes/crdt/` (inside the vault, so a
/// directory copy backs up the mesh state too; gitignore-able by users who
/// want markdown-only version control).
pub const CRDT_DIR: &str = "crdt";
const TEXT_KEY: &str = "main";
/// LCS DP cell cap for the edit diff: above it (huge notes) the edit is
/// applied as a full replace — still correct, just coarser granularity.
const MAX_DIFF_CELLS: u128 = 4_000_000;

/// One note's content as a causal document. The doc tracks the EXACT file
/// bytes (frontmatter included — it is user content too).
pub struct NoteDoc {
    doc: Doc,
    path: PathBuf,
}

impl NoteDoc {
    /// Load an existing state file. `client_id` is this DEVICE's stable CRDT
    /// client (persisted in the index) so local edits keep one identity
    /// across restarts and notes.
    pub fn load(path: &Path, client_id: u64) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("read CRDT state {}", path.display()))?;
        let d = Doc::with_client_id(client_id);
        d.transact_mut()
            .apply_update(Update::decode_v1(&bytes)?)
            .with_context(|| format!("integrate CRDT state {}", path.display()))?;
        Ok(Self {
            doc: d,
            path: path.to_path_buf(),
        })
    }

    /// Bootstrap a note that has no CRDT state yet (migration): the seed is
    /// the current markdown content. Safe and repeatable — a corrupt or
    /// missing state file falls back to this instead of losing the markdown.
    pub fn bootstrap(path: &Path, client_id: u64, markdown: &str) -> Result<Self> {
        let doc = Doc::with_client_id(client_id);
        {
            // the TextRef handle must be created BEFORE any transaction is
            // open: get_or_insert_text opens its own transact_mut internally
            let text = doc.get_or_insert_text(TEXT_KEY);
            text.push(&mut doc.transact_mut(), markdown);
        }
        let d = Self {
            doc,
            path: path.to_path_buf(),
        };
        d.save()?;
        Ok(d)
    }

    /// Replace this note's state with a peer's full state (adoption: the
    /// peer's history becomes ours). The doc is rebuilt — item identities
    /// belong to the peer's writers; our future edits use our own client.
    pub fn adopt_state(path: &Path, client_id: u64, state: &[u8]) -> Result<Self> {
        let d = Doc::with_client_id(client_id);
        d.transact_mut()
            .apply_update(Update::decode_v1(state)?)
            .with_context(|| "adopt peer CRDT state")?;
        let d = Self {
            doc: d,
            path: path.to_path_buf(),
        };
        d.save()?;
        Ok(d)
    }

    /// Decode a peer's full state IN MEMORY (no file, no save) — used by the
    /// conflict guard to compare histories before applying anything.
    pub fn from_state(client_id: u64, state: &[u8]) -> Result<Self> {
        let d = Doc::with_client_id(client_id);
        d.transact_mut()
            .apply_update(Update::decode_v1(state)?)
            .context("decode peer CRDT state")?;
        Ok(Self {
            doc: d,
            path: PathBuf::from("/dev/null"),
        })
    }

    /// Current content — the exact bytes the markdown file should hold.
    pub fn content(&self) -> String {
        let text = self.doc.get_or_insert_text(TEXT_KEY);
        let txn = self.doc.transact();
        text.get_string(&txn)
    }

    /// What this device has seen so far: (client, clock) pairs.
    pub fn state_vector_pairs(&self) -> Vec<(u64, u32)> {
        let txn = self.doc.transact();
        let sv = txn.state_vector();
        sv.iter().map(|(c, k)| (*c, *k)).collect()
    }

    /// Full state (encoded as an update set from an empty state vector).
    /// This is what a peer without any history needs to catch up, and what
    /// a conflict quarantine / resolution stores.
    pub fn full_state(&self) -> Vec<u8> {
        let txn = self.doc.transact();
        txn.encode_state_as_update_v1(&StateVector::default())
    }

    /// Encode exactly the updates a peer holding `their_sv` is missing.
    /// Empty when the peer already has everything we have.
    pub fn encode_for(&self, their_sv: &[(u64, u32)]) -> Vec<u8> {
        let their: StateVector = their_sv.iter().map(|(c, k)| (*c, *k)).collect();
        let txn = self.doc.transact();
        txn.encode_state_as_update_v1(&their)
    }

    /// Do our two state vectors share at least one client (i.e. do the two
    /// histories have a common origin)?
    pub fn shares_history(&self, their_sv: &[(u64, u32)]) -> bool {
        let my: StateVector = self.state_vector_pairs().into_iter().collect();
        their_sv.iter().any(|(c, k)| *k > 0 && my.contains_client(c))
    }

    /// Do we hold updates (or deletions) the peer with `their_sv` lacks?
    /// This is the "is there anything to send" test — NOT the emptiness of
    /// `encode_for`, which always carries the whole delete set (harmless to
    /// resend, but never empty once a deletion exists).
    pub fn has_updates_for(&self, their_sv: &[(u64, u32)]) -> bool {
        let their: StateVector = their_sv.iter().map(|(c, k)| (*c, *k)).collect();
        self.state_vector_pairs()
            .iter()
            .any(|(c, k)| *k > their.get(c))
    }

    /// Apply a remote update set (delta or full state). Idempotent:
    /// re-delivering updates we already have is a no-op.
    pub fn apply_remote(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let update = Update::decode_v1(bytes).context("decode remote CRDT update")?;
        self.doc
            .transact_mut()
            .apply_update(update)
            .context("apply remote CRDT update")?;
        Ok(())
    }

    /// Apply a local edit: diff `old` -> `new` into line-granularity causal
    /// ops. Concurrent edits in different regions merge cleanly on all
    /// devices; overlapping edits are intercepted by the conflict guard on
    /// the receiving side before its state is applied.
    pub fn apply_edit(&mut self, old: &str, new: &str) -> Result<()> {
        if old == new {
            return Ok(());
        }
        let text = self.doc.get_or_insert_text(TEXT_KEY);
        for r in diff_regions(old, new).into_iter().rev() {
            let txn = &mut self.doc.transact_mut();
            if r.del_len > 0 {
                text.remove_range(txn, r.at, r.del_len);
            }
            if !r.insert.is_empty() {
                text.insert(txn, r.at, &r.insert);
            }
        }
        Ok(())
    }

    /// Replace the whole content (resolution reset: the resolution is
    /// authoritative, the superseded branch's history is dropped).
    pub fn set_content(&mut self, new: &str) -> Result<()> {
        let current = self.content();
        self.apply_edit(&current, new)
    }

    /// Persist the full state (encoded as an update set) atomically + fsync.
    pub fn save(&self) -> Result<()> {
        let txn = self.doc.transact();
        let bytes = txn.encode_state_as_update_v1(&StateVector::default());
        crate::fsutil::atomic_write(&self.path, &bytes)
            .with_context(|| format!("write CRDT state {}", self.path.display()))?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// One changed region of an old->new diff, in old-content byte coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub at: u32,
    pub del_len: u32,
    pub insert: String,
}

/// Line-granularity diff of `old` -> `new` as byte-coordinate regions,
/// sorted by `at`. Applying each region (remove `del_len` bytes at `at`,
/// insert `insert`) back-to-front transforms `old` into `new` exactly.
fn diff_regions(old: &str, new: &str) -> Vec<Region> {
    // split_inclusive keeps line endings so byte offsets stay exact
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    let n = old_lines.len();
    let m = new_lines.len();
    let mut offs = Vec::with_capacity(n + 1);
    let mut o = 0u32;
    for l in &old_lines {
        offs.push(o);
        o += l.len() as u32;
    }
    offs.push(o);

    let mut regions = Vec::new();
    if n as u128 * m as u128 > MAX_DIFF_CELLS {
        // huge note: full replace (correct; granularity degrades)
        regions.push(Region {
            at: 0,
            del_len: offs[n],
            insert: new.to_string(),
        });
        return regions;
    }

    // LCS over lines (same algorithm family as the three-way merge)
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old_lines[i] == new_lines[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    // walk the alignment; emit a region for every run of unmatched lines
    let (mut i, mut j) = (0usize, 0usize);
    let (mut prev_i, mut prev_j) = (0usize, 0usize);
    let flush = |regions: &mut Vec<Region>,
                 offs: &Vec<u32>,
                 new_lines: &[&str],
                 pi: usize,
                 pj: usize,
                 ci: usize,
                 cj: usize| {
        if ci > pi || cj > pj {
            let at = offs[pi];
            let del_len = offs[ci] - at;
            let insert: String = new_lines[pj..cj].iter().copied().collect();
            regions.push(Region { at, del_len, insert });
        }
    };
    while i < n && j < m {
        if old_lines[i] == new_lines[j] {
            flush(&mut regions, &offs, &new_lines, prev_i, prev_j, i, j);
            i += 1;
            j += 1;
            prev_i = i;
            prev_j = j;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    flush(&mut regions, &offs, &new_lines, prev_i, prev_j, n, m);
    regions
}

/// One note's CRDT state as advertised in the sync state-vector frame
/// (both directions of a session).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NoteState {
    pub uuid: Uuid,
    /// (client, clock) pairs.
    pub sv: Vec<(u64, u32)>,
    /// sha256 of the seed content (verifies a common bootstrap origin).
    #[serde(default)]
    pub seed_hash: Option<String>,
}

/// The CRDT state index: cached state vectors + file fingerprints so a sync
/// session can build the state-vector frame without parsing every document,
/// plus the seed (the content the history was bootstrapped from — the
/// fallback merge base for disjoint histories) and the last content shared
/// with each peer (a TRUE convergence point — it cannot desync, because it
/// is recorded only after both sides held exactly this content).
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub notes: HashMap<Uuid, Entry>,
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    /// (client, clock) pairs of the current state.
    pub sv: Vec<(u64, u32)>,
    /// sha256 of the .crdt file (freshness check of the cached sv).
    pub file_hash: String,
    /// (client, clock) pairs of the seed state.
    #[serde(default)]
    pub seed_sv: Vec<(u64, u32)>,
    /// sha256 of the seed content.
    #[serde(default)]
    pub seed_hash: String,
    /// peer short id -> sha256 of the last content both sides held
    /// (the content itself lives in `shared/<uuid>-<peer>`).
    #[serde(default)]
    pub shared: HashMap<String, String>,
}

impl Manifest {
    pub fn dir(root: &Path) -> PathBuf {
        root.join(crate::index::Index::DIR).join(CRDT_DIR)
    }

    pub fn path(root: &Path) -> PathBuf {
        Self::dir(root).join("manifest.json")
    }

    pub fn load(root: &Path) -> Self {
        std::fs::read_to_string(Self::path(root))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        let p = Self::path(root);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("mkdir {}", dir.display()))?;
        }
        let raw = serde_json::to_string(self)?;
        let mut tmp = p.as_os_str().to_os_string();
        tmp.push(format!(".tmp-{}", std::process::id()));
        let tmp = PathBuf::from(tmp);
        crate::fsutil::create_synced(&tmp, raw.as_bytes())?;
        std::fs::rename(&tmp, &p)?;
        crate::fsutil::sync_dir(p.parent());
        Ok(())
    }

    /// Record the (re)computed state of a note (seed fields are kept).
    pub fn upsert(&mut self, uuid: Uuid, sv: Vec<(u64, u32)>, file_hash: String) {
        let prev = self.notes.remove(&uuid).unwrap_or_default();
        self.notes
            .insert(uuid, Entry { file_hash, sv, ..prev });
    }
}

/// The state vector of the file at `path`, using the manifest cache when it
/// is fresh (file hash matches); otherwise parsing the doc.
pub fn state_vector_cached(root: &Path, uuid: &Uuid, path: &Path) -> Vec<(u64, u32)> {
    let manifest = Manifest::load(root);
    if let Some(e) = manifest.notes.get(uuid) {
        if let Ok(bytes) = std::fs::read(path) {
            if crate::note::sha256_hex(&bytes) == e.file_hash {
                return e.sv.clone();
            }
        }
    }
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    if bytes.is_empty() {
        return Vec::new();
    }
    let Ok(update) = Update::decode_v1(&bytes) else {
        return Vec::new();
    };
    let doc = Doc::new();
    if doc.transact_mut().apply_update(update).is_err() {
        return Vec::new();
    }
    let txn = doc.transact();
    let sv = txn.state_vector();
    sv.iter().map(|(c, k)| (*c, *k)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!("sn-crdt-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("n.crdt");
        let d = NoteDoc::bootstrap(&path, 1, "l1\nl2\nl3").unwrap();
        assert_eq!(d.content(), "l1\nl2\nl3");
        let d2 = NoteDoc::load(&path, 1).unwrap();
        assert_eq!(d2.content(), "l1\nl2\nl3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_ops_reconstruct_content() {
        let dir = std::env::temp_dir().join(format!("sn-crdt-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("n.crdt");
        let mut d = NoteDoc::bootstrap(&path, 1, "l1\nl2\nl3\nl4").unwrap();
        d.apply_edit("l1\nl2\nl3\nl4", "L1\nl2\nl3\nL4\nl5").unwrap();
        assert_eq!(d.content(), "L1\nl2\nl3\nL4\nl5");
        d.apply_edit("L1\nl2\nl3\nL4\nl5", "L1\nl2\nL4\nl5").unwrap();
        assert_eq!(d.content(), "L1\nl2\nL4\nl5");
        // unicode: byte offsets must stay exact
        d.apply_edit("L1\nl2\nL4\nl5", "L1\n★2\nL4\nl5").unwrap();
        assert_eq!(d.content(), "L1\n★2\nL4\nl5");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_history_converges_in_any_order() {
        // B adopts A's state (shared origin), then both edit offline. The
        // deltas are applied in BOTH orders on two fresh replicas: same
        // result (commutativity), duplicates are no-ops.
        let dir_a = std::env::temp_dir().join(format!("sn-crdt-a-{}", Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("sn-crdt-b-{}", Uuid::new_v4()));
        let dir_c1 = std::env::temp_dir().join(format!("sn-crdt-c1-{}", Uuid::new_v4()));
        let dir_c2 = std::env::temp_dir().join(format!("sn-crdt-c2-{}", Uuid::new_v4()));
        for d in [&dir_a, &dir_b, &dir_c1, &dir_c2] {
            std::fs::create_dir_all(d).unwrap();
        }
        let base = "l1\nl2\nl3";
        let mut a = NoteDoc::bootstrap(&dir_a.join("n.crdt"), 11, base).unwrap();
        // B starts from A's full state (adoption — the normal mesh path)
        let mut b = NoteDoc::adopt_state(&dir_b.join("n.crdt"), 22, &a.full_state()).unwrap();
        assert!(b.shares_history(&a.state_vector_pairs()));

        a.apply_edit(base, "L1\nl2\nl3").unwrap();
        b.apply_edit(base, "l1\nl2\nL3").unwrap();

        let upd_a = a.encode_for(&b.state_vector_pairs());
        let upd_b = b.encode_for(&a.state_vector_pairs());

        let mut c1 = NoteDoc::adopt_state(&dir_c1.join("n.crdt"), 33, &a.full_state()).unwrap();
        let mut c2 = NoteDoc::adopt_state(&dir_c2.join("n.crdt"), 44, &b.full_state()).unwrap();
        c1.apply_remote(&upd_a).unwrap();
        c1.apply_remote(&upd_b).unwrap();
        c2.apply_remote(&upd_b).unwrap();
        c2.apply_remote(&upd_a).unwrap();

        let expected = "L1\nl2\nL3";
        assert_eq!(c1.content(), expected);
        assert_eq!(c2.content(), expected, "order must not matter");
        // duplicate delivery is a no-op
        c1.apply_remote(&upd_a).unwrap();
        assert_eq!(c1.content(), expected);
        for d in [&dir_a, &dir_b, &dir_c1, &dir_c2] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn catch_up_after_offline() {
        // B goes offline; A makes three edits; one state round trip brings
        // B fully up to date; the other direction is then empty.
        let dir_a = std::env::temp_dir().join(format!("sn-crdt-a-{}", Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("sn-crdt-b-{}", Uuid::new_v4()));
        for d in [&dir_a, &dir_b] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut a = NoteDoc::bootstrap(&dir_a.join("n.crdt"), 11, "v0").unwrap();
        let mut b = NoteDoc::adopt_state(&dir_b.join("n.crdt"), 22, &a.full_state()).unwrap();
        a.apply_edit("v0", "v1").unwrap();
        a.apply_edit("v1", "v1\nv2").unwrap();
        a.apply_edit("v1\nv2", "v1\nv2\nv3").unwrap();
        b.apply_remote(&a.encode_for(&b.state_vector_pairs())).unwrap();
        assert_eq!(b.content(), "v1\nv2\nv3");
        assert!(!a.has_updates_for(&b.state_vector_pairs()));
        for d in [&dir_a, &dir_b] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn disjoint_histories_are_detected() {
        // Two devices bootstrap the same text independently: disjoint SVs,
        // identical content. shares_history must say NO (the caller then
        // reconciles at the content level instead of merging blindly).
        let dir = std::env::temp_dir().join(format!("sn-crdt-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = NoteDoc::bootstrap(&dir.join("a.crdt"), 11, "same").unwrap();
        let b = NoteDoc::bootstrap(&dir.join("b.crdt"), 22, "same").unwrap();
        assert!(!a.shares_history(&b.state_vector_pairs()));
        assert_eq!(a.content(), b.content());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_cache_roundtrip() {
        let root = std::env::temp_dir().join(format!("sn-crdt-root-{}", Uuid::new_v4()));
        std::fs::create_dir_all(Manifest::dir(&root)).unwrap();
        let path = Manifest::dir(&root).join("n.crdt");
        let u = Uuid::new_v4();
        let d = NoteDoc::bootstrap(&path, 11, "x").unwrap();
        let sv = d.state_vector_pairs();
        let mut m = Manifest::default();
        m.upsert(u, sv.clone(), crate::note::sha256_hex(std::fs::read(&path).unwrap().as_slice()));
        m.save(&root).unwrap();
        assert_eq!(state_vector_cached(&root, &u, &path), sv);
        let _ = std::fs::remove_dir_all(&root);
    }
}



