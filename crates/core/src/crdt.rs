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

/// run a yrs decode+integrate behind the wire-format guard and under
/// `catch_unwind`. Two distinct failure classes of corrupt/malicious input:
///
/// 1. yrs 0.21's v1 decoder makes INFALLIBLE allocations sized by
///    attacker-controlled varints (`HashMap::with_capacity` /
///    `Vec::with_capacity` in `Any::decode`'s Map/Array cases — reachable
///    from ANY and DOC content blocks — and in the delete-set `IdRange`).
///    An allocation failure there ABORTS the whole process (SIGABRT,
///    uncatchable — fixed upstream in yrs 0.28 via `try_reserve`). A
///    15-byte payload kills the app. `validate_v1_update` rejects such
///    payloads before they reach the decoder.
/// 2. other malformed input can make the decoder/integrator PANIC; a panic
///    here would take down the whole process (in the app: the Tauri main
///    thread). `catch_unwind` turns that into an Err.
///
/// The caller treats the resulting Err like any other decode failure —
/// degrade to the legacy path, a conflict or a re-bootstrap; never die.
/// The doc is only touched inside the guarded closure, so on a panic the
/// caller discards it (fresh docs) or skips saving it (live docs — the
/// on-disk state stays the last good one).
fn decode_and_integrate(d: &Doc, bytes: &[u8]) -> Result<()> {
    validate_v1_update(bytes)?;
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> Result<()> {
            let update = Update::decode_v1(bytes)?;
            d.transact_mut().apply_update(update)?;
            Ok(())
        },
    ));
    match outcome {
        Ok(r) => r,
        Err(_) => {
            anyhow::bail!("yrs panicked on the CRDT input (corrupt or malicious state)")
        }
    }
}

/// Wire-format guard for yrs 0.21.x's v1 update decoder (see
/// `decode_and_integrate`). A note vault is a TEXT-ONLY document, so a
/// payload we must accept can only contain GC, skip, deleted, string and
/// type-branch blocks (content refs 0, 10, 1, 4, 7). Any other content
/// type is foreign or corrupt — it is exactly the class that reaches the
/// infallible-allocation paths, so reject the whole payload. The walk also
/// bounds the delete-set range count by the remaining bytes (each range is
/// at least two varints), which is the second allocation-bomb site.
///
/// 0.5.9: the max number of distinct client ids a single update may
/// carry. A valid payload can pack millions of them (a few bytes each —
/// a 64-MiB frame holds ~12M); the decoder would accept them all and the
/// state vector (one (client, clock) pair each) would blow the manifest
/// and the sync state frames up into hundreds of MB — a permanent sync
/// break. A real device sends 1-2 clients per update (its session writer
/// id, at most a peer's alongside); above the cap the payload is foreign
/// or hostile and is rejected (the caller degrades to the legacy path).
const MAX_CRDT_CLIENTS_PER_UPDATE: u32 = 10_000;

/// The walk mirrors `yrs::update::Update::decode` + `decode_block` +
/// `ItemContent::decode` + `IdSet::decode` from yrs 0.21.3 byte-for-byte;
/// it is bounded (every loop iteration consumes at least one byte), so a
/// hostile count cannot make it spin.
fn validate_v1_update(data: &[u8]) -> Result<()> {
    let mut c = V1Cursor { data, pos: 0 };
    let clients = c.varint()?;
    if clients > MAX_CRDT_CLIENTS_PER_UPDATE {
        anyhow::bail!(
            "v1 update carries {clients} clients; exceeds the {MAX_CRDT_CLIENTS_PER_UPDATE} cap"
        );
    }
    for _ in 0..clients {
        let blocks = c.varint()?;
        c.varint()?; // client id
        c.varint()?; // first block clock
        for _ in 0..blocks {
            let info = c.byte()?;
            match info & 0b1111 {
                0 | 10 => {
                    c.varint()?; // gc / skip length
                }
                1 => {
                    c.block_header(info)?;
                    c.varint()?; // deleted length
                }
                4 => {
                    c.block_header(info)?;
                    c.buf()?; // string
                }
                7 => {
                    c.block_header(info)?;
                    c.type_ref()?; // branch type
                }
                _ => {
                    anyhow::bail!("v1 update carries non-text content; rejected before decode")
                }
            }
        }
    }
    // delete set (IdSet)
    let clients = c.varint()?;
    if clients > MAX_CRDT_CLIENTS_PER_UPDATE {
        anyhow::bail!(
            "v1 update delete set carries {clients} clients; exceeds the {MAX_CRDT_CLIENTS_PER_UPDATE} cap"
        );
    }
    for _ in 0..clients {
        c.varint()?; // client id
        let tag = c.varint()?;
        if tag == 1 {
            c.ds_range()?;
        } else {
            // yrs does `Vec::with_capacity(tag)` here; a valid payload can
            // hold at most one range per two bytes
            if u64::from(tag) * 2 > c.remaining() as u64 {
                anyhow::bail!("v1 update delete-set range count implausible")
            }
            for _ in 0..tag {
                c.ds_range()?;
            }
        }
    }
    Ok(())
}

/// Byte cursor mirroring yrs 0.21's v1 decoder reads (varint / u8 /
/// length-prefixed buffer), used only by `validate_v1_update`.
struct V1Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> V1Cursor<'a> {
    /// yrs `read_var_u32`: 7-bit groups, wrapping, at most 10 bytes.
    fn varint(&mut self) -> Result<u32> {
        let mut num: u32 = 0;
        let mut len: u32 = 0;
        loop {
            let b = self.byte()?;
            num |= ((b & 0b0111_1111) as u32).wrapping_shl(len);
            len += 7;
            if b < 0b1000_0000 {
                return Ok(num);
            }
            if len > 70 {
                anyhow::bail!("invalid varint in v1 update");
            }
        }
    }

    fn byte(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.pos)
            .with_context(|| "v1 update truncated")?;
        self.pos += 1;
        Ok(b)
    }

    /// Consume a length-prefixed buffer (varint length + that many bytes).
    fn buf(&mut self) -> Result<()> {
        let len = self.varint()? as usize;
        if self.remaining() < len {
            anyhow::bail!("v1 update buffer length exceeds payload");
        }
        self.pos += len;
        Ok(())
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    /// origin / right-origin / parent fields of an item block.
    fn block_header(&mut self, info: u8) -> Result<()> {
        if info & 0b1000_0000 != 0 {
            self.varint()?;
            self.varint()?;
        }
        if info & 0b0100_0000 != 0 {
            self.varint()?;
            self.varint()?;
        }
        if info & 0b1100_0000 == 0 {
            let is_named = self.varint()?;
            if is_named == 1 {
                self.buf()?;
            } else {
                self.varint()?;
                self.varint()?;
            }
            if info & 0b0010_0000 != 0 {
                self.buf()?;
            }
        }
        Ok(())
    }

    /// A shared-type branch item's content: the type-ref byte (an
    /// xml-element name would follow it; we never create those).
    fn type_ref(&mut self) -> Result<()> {
        let t = self.byte()?;
        if t == 3 {
            self.buf()?;
        }
        Ok(())
    }

    fn ds_range(&mut self) -> Result<()> {
        self.varint()?; // clock
        self.varint()?; // length
        Ok(())
    }
}

/// Outcome of applying a remote update set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteApply {
    /// The update carried items under OUR session's writer id that we did
    /// not hold before. A well-behaved peer cannot send that: our id is a
    /// fresh random draw of this session, so the only source is another
    /// session that drew the SAME 32-bit id (a birthday collision —
    /// SYNC_GUARANTEES G1). Where both sessions edited the same note, the
    /// same `(client, clock)` items resolve to the first-integrated one and
    /// the other side's edit is dropped silently. The device that
    /// integrates the other side's items as new always notices; the one
    /// undetectable case is two sessions with EXACTLY equal item counts
    /// under the shared id, which state vectors cannot distinguish.
    pub writer_id_collision: bool,
}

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
        decode_and_integrate(&d, &bytes)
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
        decode_and_integrate(&d, state).with_context(|| "adopt peer CRDT state")?;
        let clock;
        {
            let txn = d.transact();
            clock = txn.state_vector().get(&client_id);
        }
        if clock > 0 {
            // a freshly drawn client id cannot appear in the peer's state
            // unless another session drew the SAME id (birthday collision):
            // the adopted doc would carry their items under OUR id and the
            // real owner's later edits would resolve against them — reject
            // the adoption, the caller degrades (content may still be
            // taken, the history must not be)
            tracing::error!(
                "CRDT writer-id collision at adopt: the adopted peer state already \
                 holds items under our freshly drawn client id {client_id} (clock \
                 {clock}) — two independent sessions drew the same random 32-bit id, \
                 edits on shared notes may have been lost"
            );
            anyhow::bail!("CRDT writer-id collision at adopt (client {client_id})");
        }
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
        decode_and_integrate(&d, state).context("decode peer CRDT state")?;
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
    ///
    /// Reports a writer-id collision (`RemoteApply::writer_id_collision`):
    /// the update advanced the state-vector clock of OUR OWN session client
    /// id, i.e. a peer sent items under an id a well-behaved peer cannot
    /// hold — only another session that drew the same random 32-bit id can
    /// (SYNC_GUARANTEES G1). Also logged at ERROR level.
    pub fn apply_remote(&mut self, bytes: &[u8]) -> Result<RemoteApply> {
        if bytes.is_empty() {
            return Ok(RemoteApply {
                writer_id_collision: false,
            });
        }
        let me = self.doc.client_id();
        let pre;
        {
            let txn = self.doc.transact();
            pre = txn.state_vector().get(&me);
        }
        decode_and_integrate(&self.doc, bytes).context("apply remote CRDT update")?;
        let mut writer_id_collision = false;
        {
            let txn = self.doc.transact();
            let post = txn.state_vector().get(&me);
            if post > pre {
                writer_id_collision = true;
                tracing::error!(
                    "CRDT writer-id collision: a peer sent items under OUR client id \
                     {me} (clock {pre} -> {post}) — two independent sessions drew the \
                     same random 32-bit id, edits on notes both sessions touched may \
                     have been lost"
                );
            }
        }
        Ok(RemoteApply {
            writer_id_collision,
        })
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
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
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
    /// peer short id -> the state vector of that shared version (0.5.4):
    /// a shared record is a usable merge base only while both sides'
    /// current state vectors still extend it — a full-replacement adopt
    /// on either side orphans an unverified record. Records written
    /// before 0.5.4 carry no vector and are treated as unverified.
    #[serde(default)]
    pub shared_sv: HashMap<String, Vec<(u64, u32)>>,
}

/// Does `mine` cover every (client, clock) pair of `theirs` — i.e. is
/// `theirs` a state-vector subset of `mine` (they hold nothing we lack)?
pub fn sv_subset(theirs: &[(u64, u32)], mine: &[(u64, u32)]) -> bool {
    theirs
        .iter()
        .all(|(c, k)| mine.iter().any(|(mc, mk)| *mc == *c && *mk >= *k))
}

/// Is `longer` exactly `shorter` with some of its lines duplicated in
/// place — the signature of the CRDT doubling, where two devices made the
/// VERY SAME edit (the raw union keeps both inserts; the three-way merge
/// collapses identical hunks to one). `shorter` must be an
/// order-preserving subsequence of `longer`, and every line of `longer`
/// must occur in `shorter`. (Same-position inserts with DIFFERENT content
/// are NOT a doubling: there `shorter` is not an order-preserving
/// subsequence of `longer`, so the union must be kept as-is.)
pub fn is_dedup_of(longer: &str, shorter: &str) -> bool {
    let l: Vec<&str> = longer.lines().collect();
    let s: Vec<&str> = shorter.lines().collect();
    let mut si = 0usize;
    for line in &l {
        if si < s.len() && *line == s[si] {
            si += 1;
        }
    }
    if si != s.len() {
        return false;
    }
    let s_set: std::collections::HashSet<&str> = s.iter().copied().collect();
    l.iter().all(|line| s_set.contains(line))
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
        let tmp = crate::fsutil::random_tmp_name(&p);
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
    // the file is ours, but disk corruption lands here too — keep the
    // wire-format guard on this decode as well
    if validate_v1_update(&bytes).is_err() {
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
    fn hostile_crdt_payloads_are_rejected_not_fatal() {
        // yrs 0.21's v1 decoder makes infallible allocations sized by
        // attacker-controlled varints: `HashMap::with_capacity` /
        // `Vec::with_capacity` in `Any::decode`'s Map/Array cases
        // (reachable from ANY content blocks, ref 8) and in
        // `Options::decode`'s options map (reachable from DOC content
        // blocks, ref 9), plus a range-list `Vec::with_capacity` in the
        // delete-set section. An allocation failure there ABORTS the whole
        // process (SIGABRT — unlike a panic, it cannot be caught): on the
        // pre-fix code this test kills the test binary with "memory
        // allocation of N bytes failed". A note vault is a text-only
        // document, so none of these content types can ever occur in a
        // payload we must accept — they must be rejected, not fatal.
        // Layout: [clients, blocks, client, clock, info, origin x2, ...]
        // ANY-bomb:  info 0b10001000 = HAS_ORIGIN | ref 8 (ANY); content =
        // one Any value that is a Map (118) with a 2^41 entry count.
        let any_bomb: &[u8] = &[1, 1, 0, 0, 0b1000_1000, 0, 0, 1, 118, 0x80, 0x80, 0x80, 0x80, 0x80, 0x40];
        // DOC-bomb:  info 0b10001001 = HAS_ORIGIN | ref 9 (DOC); content =
        // guid string (len 0) then the same 2^41-count Map.
        let doc_bomb: &[u8] = &[1, 1, 0, 0, 0b1000_1001, 0, 0, 0, 118, 0x80, 0x80, 0x80, 0x80, 0x80, 0x40];
        // delete-set bomb: no blocks; one delete-set client with a
        // 2^32-1 range count (yrs does Vec::with_capacity(count) — a
        // multi-GB reservation that aborts on memory-limited machines).
        let ds_bomb: &[u8] = &[1, 0, 1, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F];
        assert!(NoteDoc::from_state(1, any_bomb).is_err(), "ANY-bomb must be rejected");
        assert!(NoteDoc::from_state(1, doc_bomb).is_err(), "DOC-bomb must be rejected");
        assert!(NoteDoc::from_state(1, ds_bomb).is_err(), "delete-set bomb must be rejected");

        // and a real document's payloads must still decode fine
        let dir = std::env::temp_dir().join(format!("sn-crdt-hostile-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = NoteDoc::bootstrap(&dir.join("n.crdt"), 11, "real\ncontent").unwrap();
        assert!(NoteDoc::from_state(2, &d.full_state()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validator_accepts_all_real_text_payloads() {
        // Soundness of `validate_v1_update`: a false rejection would silently
        // drop REAL sync data, so every payload a text-only vault can produce
        // (full states, deltas, with deletes/skips/gc and delete-set ranges,
        // unicode included) must pass the guard. Deterministic LCG.
        let dir = std::env::temp_dir().join(format!("sn-crdt-sound-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rng = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };

        let mut a = NoteDoc::bootstrap(&dir.join("a.crdt"), 11, "first\nsecond\nthird\n").unwrap();
        let mut b = NoteDoc::adopt_state(&dir.join("b.crdt"), 22, &a.full_state()).unwrap();
        for i in 0..120u64 {
            // random edit on A (insert / unicode insert / line delete / no-op)
            let content = a.content();
            let mut lines: Vec<String> = content.lines().map(str::to_string).collect();
            let mut new = content.clone();
            match rng() % 4 {
                0 => new.push_str(&format!("\nline {}", i)),
                1 => new.push_str(&format!("\n★ unicode {} ✓", i)),
                2 => {
                    if lines.len() > 1 {
                        let k = (rng() % (lines.len() as u64 - 1)) as usize;
                        lines.remove(k);
                        new = lines.join("\n");
                        new.push('\n');
                    }
                }
                _ => {}
            }
            a.apply_edit(&content, &new).unwrap();

            // random edit on B (shared history — plain deltas both ways)
            let content = b.content();
            let mut new = content.clone();
            if rng() % 3 == 0 {
                new.push_str(&format!("\nfrom-b {}", i));
            }
            b.apply_edit(&content, &new).unwrap();

            // every encodable payload must pass the guard
            for payload in [
                a.full_state(),
                b.full_state(),
                a.encode_for(&b.state_vector_pairs()),
                b.encode_for(&a.state_vector_pairs()),
            ] {
                if !payload.is_empty() {
                    assert!(
                        validate_v1_update(&payload).is_ok(),
                        "step {i}: real text payload rejected by the guard"
                    );
                }
            }
            // and the guard's verdict must agree with yrs' decodability:
            // a payload that passes must actually decode
            let payload = a.full_state();
            assert!(NoteDoc::from_state(33, &payload).is_ok());
        }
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

    #[test]
    fn peer_items_under_our_own_client_id_are_reported() {
        // Two independent sessions that drew the SAME random 32-bit client
        // id (a birthday collision): the peer's items under our id must be
        // reported, not integrated silently.
        let dir_a = std::env::temp_dir().join(format!("sn-crdt-ca-{}", Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("sn-crdt-cb-{}", Uuid::new_v4()));
        for d in [&dir_a, &dir_b] {
            std::fs::create_dir_all(d).unwrap();
        }
        let shared: u64 = 0x1234_5678; // the colliding id
        let mut a = NoteDoc::bootstrap(&dir_a.join("n.crdt"), shared, "a0").unwrap();
        let mut b = NoteDoc::bootstrap(&dir_b.join("n.crdt"), shared, "b0").unwrap();
        a.apply_edit("a0", "a0\na1").unwrap();
        b.apply_edit("b0", "b0\nb1\nb2").unwrap();
        // B is ahead under the shared id: A (the side that integrates the
        // other's items as new) must notice.
        let r = a.apply_remote(&b.encode_for(&a.state_vector_pairs())).unwrap();
        assert!(r.writer_id_collision, "items under our own client id must be reported");
        // the second delivery is empty (A now holds B's clocks) — no re-flag
        let r = a.apply_remote(&b.encode_for(&a.state_vector_pairs())).unwrap();
        assert!(!r.writer_id_collision);
        for d in [&dir_a, &dir_b] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn peer_items_under_foreign_client_ids_are_not_flagged() {
        let dir_a = std::env::temp_dir().join(format!("sn-crdt-fa-{}", Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("sn-crdt-fb-{}", Uuid::new_v4()));
        for d in [&dir_a, &dir_b] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut a = NoteDoc::bootstrap(&dir_a.join("n.crdt"), 0xAAAA, "a0").unwrap();
        a.apply_edit("a0", "a0\na1").unwrap();
        // B adopts A (the normal mesh path) and edits under its OWN client
        let mut b = NoteDoc::adopt_state(&dir_b.join("n.crdt"), 0xBBBB, &a.full_state()).unwrap();
        b.apply_edit("a0\na1", "a0\nb1").unwrap();
        let r = a.apply_remote(&b.encode_for(&a.state_vector_pairs())).unwrap();
        assert!(!r.writer_id_collision, "a peer's own edits are not a collision");
        // a peer echoing OUR items back (its full state contains our
        // client's clocks) must not flag either: our clocks are not new
        let r = a.apply_remote(&b.full_state()).unwrap();
        assert!(!r.writer_id_collision, "our own items echoed by a peer are not a collision");
        for d in [&dir_a, &dir_b] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    // --- 0.5.9: H5 — the per-update client count is capped ---

    fn varint(mut x: u32) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let b = (x & 0x7F) as u8;
            x >>= 7;
            if x == 0 {
                out.push(b);
                return out;
            }
            out.push(b | 0x80);
        }
    }

    /// A hand-built VALID v1 update: `n` clients, each carrying one
    /// single-char string item whose parent is the named root text
    /// `"main"` (an ID-root parent would not integrate), then an empty
    /// delete set. Mirrors yrs 0.21's wire format byte-for-byte (the same
    /// layout `validate_v1_update` walks) and builds instantly — the
    /// real-encoder route (merge into one doc) is O(n^2) in n.
    fn payload_with_n_clients(n: u32) -> Vec<u8> {
        let mut v = Vec::with_capacity(4 + n as usize * 12 + 1);
        v.extend_from_slice(&varint(n));
        for i in 1..=n {
            v.push(1); // blocks_len = 1
            v.extend_from_slice(&varint(i)); // client id
            v.push(0); // first block clock
            v.push(0x04); // info: string content, no origin/parent-sub flags
            v.push(1); // parent info: NAMED reference
            v.extend_from_slice(&varint(4)); // parent name length
            v.extend_from_slice(b"main"); // parent name (root text)
            v.push(1); // string content length
            v.push(b'x');
        }
        v.push(0); // delete set: zero clients
        v
    }

    #[test]
    fn update_with_too_many_clients_is_rejected() {
        // H5: a valid v1 payload can pack millions of client ids (a few
        // bytes each — a 64-MiB frame holds ~12M of them). The decoder
        // would accept them all and the state vector (one (client, clock)
        // pair each) would blow the manifest and the sync state frames up
        // into hundreds of MB — a permanent sync break. The per-update
        // client count is capped; a real device sends 1-2 clients.
        let ok = payload_with_n_clients(3);
        let d = Doc::new();
        decode_and_integrate(&d, &ok).unwrap();
        assert_eq!(d.transact().state_vector().len(), 3, "sanity: small payloads still decode");

        let evil = payload_with_n_clients(20_000);
        let d2 = Doc::new();
        assert!(
            decode_and_integrate(&d2, &evil).is_err(),
            "an update above the client cap must be rejected before decode"
        );
    }

    #[test]
    fn client_ids_wider_than_32_bits_are_not_wire_safe_on_yrs_021() {
        // Why the writer id is capped at 32 bits: yrs 0.21.x ENCODES client
        // ids as full 64-bit varints but DECODES them as u32 varints
        // (read_client / read_id), so a wider id reaches every 0.21.x peer
        // (0.5.3 and 0.5.4 alike) mangled into a garbage 32-bit id. The cap
        // in `Vault::crdt_client` is a wire-format requirement, not a
        // choice; widening needs a yrs upgrade to a 64-bit client codec.
        let wide: u64 = (1u64 << 35) | 0x1234_5678;
        let mut doc = Doc::with_client_id(wide);
        {
            let text = doc.get_or_insert_text(TEXT_KEY);
            text.push(&mut doc.transact_mut(), "x");
        }
        let bytes = {
            let txn = doc.transact();
            txn.encode_state_as_update_v1(&StateVector::default())
        };
        let mut other = Doc::with_client_id(7);
        decode_and_integrate(&other, &bytes).unwrap();
        let sv = other.transact().state_vector();
        assert!(
            !sv.contains_client(&wide),
            "a >32-bit client id must not survive the yrs 0.21 wire"
        );
    }
}



