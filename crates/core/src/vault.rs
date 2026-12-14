use crate::conflict::ConflictStore;
use crate::frontmatter;
use crate::hlc::Hlc;
use crate::index::Index;
use crate::note::{body_hash, NoteSummary};
use crate::DeviceIdentity;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use paths::{has_md_file, to_rel_slash, walk_md};

/// The outcome of `scan_and_repair`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScanReport {
    /// Live-indexed notes whose files are missing AND which crossed the
    /// mass-disappearance threshold (more than 5 and more than 20% of the
    /// live notes): a whole-vault file loss is not a user deletion, so NO
    /// tombstones were created for them — the user must confirm with
    /// `tombstone_missing_notes` (or the files reappear). 0 otherwise.
    pub mass_disappeared: usize,
}

/// A SpiderNotes vault: a directory of plain Markdown files + `.spidernotes/` index.
#[derive(Clone)]
pub struct Vault {
    root: PathBuf,
    index: Index,
    device: DeviceIdentity,
    /// Versions a peer sent that could not be auto-merged (kept, never lost).
    conflicts: ConflictStore,
    /// the CRDT manifest held in memory. Reloading and re-saving the
    /// full JSON (of ALL notes, 2 fsyncs) on every note is O(N^2) per sync.
    /// Mutations mark it dirty; it is flushed every MANIFEST_FLUSH_EVERY
    /// mutations, on `flush_manifest` (the sync agent calls it at session
    /// end) and on Drop. The manifest is a self-healing cache: a stale or
    /// lost flush only makes a peer re-send updates that apply
    /// idempotently (the .crdt files, the intent and the markdown files
    /// stay per-op durable), never corruption.
    manifest: crate::crdt::Manifest,
    /// manifest mutations since the last flush.
    manifest_dirty: usize,
    /// test hook: when set, `apply_update_peer` simulates a crash right
    /// after the CRDT doc was persisted and before the markdown file write
    /// (the doc-ahead-of-file window the intent journal covers).
    #[cfg(test)]
    crdt_fault_after_doc_save: bool,
    /// observability counters for the current sync session (the agent
    /// takes them at session end): notes whose CRDT state had to be
    /// re-bootstrapped from the file, and refused writer-id collisions.
    rebootstraps: usize,
    crdt_collisions: usize,
}

/// flush the in-memory manifest after this many unflushed mutations —
/// a long sync session must not carry the whole cache in memory forever,
/// and a crash between flushes degrades safely (see the `manifest` field).
const MANIFEST_FLUSH_EVERY: usize = 128;

impl Drop for Vault {
    fn drop(&mut self) {
        self.flush_manifest();
    }
}

/// The result of `write_with_base`. A save either wrote the content as-is,
/// merged it with the version that arrived while the caller (the editor) was
/// working, or found overlapping changes — in that case NOTHING was written
/// and the caller must ask the user which version to keep.
#[derive(Debug)]
pub enum WriteOutcome {
    /// The content was written as-is (no base, or the file still held it).
    Saved(NoteSummary),
    /// The file changed since `base` (a peer sync pulled in a newer version,
    /// an external editor touched the file) and the three-way merge of
    /// (base, content, file) was clean: the MERGED text was written — the
    /// caller's edits and the newer version's survive together. `content` is
    /// what the file now holds (and what the editor must display).
    Merged {
        summary: NoteSummary,
        content: String,
    },
    /// Overlapping changes: nothing was written. `disk` is the current file
    /// content — the caller presents both versions and asks. A blind replace
    /// here would record the newer version's lines as deletions under this
    /// device's writer and propagate the loss to every peer.
    Conflict { disk: String },
}

mod assets;
mod bases;
mod conflicts;
mod crud;
mod crdt;
mod paths;
mod scan;
mod sync;
mod trash;

#[cfg(test)]
mod tests;

pub use paths::{
    is_hidden_path, is_valid_device_id, is_valid_short_device_id,
    is_valid_hlc_device, is_valid_peer_note_path, normalize_dir_rel_path,
    normalize_rel_path,
};

impl Vault {
    /// Open (or initialize) a vault at `root`.
    /// Runs a filesystem scan to repair the index and assign ids to new files.
    pub fn open(root: impl Into<PathBuf>, device: DeviceIdentity) -> Result<Self> {
        let root = root.into();
        if !root.is_dir() {
            std::fs::create_dir_all(&root)
                .with_context(|| format!("cannot create vault dir {}", root.display()))?;
        }
        let mut index = Index::load(&root)?;
        if index.device.is_none() {
            index.device = Some(crate::index::DeviceMeta {
                id: device.short_id(),
                name: device.name.clone(),
            });
        }
        // I5: the CRDT writer identity is per SESSION, not per vault file.
        // A copied / cloned / restored vault reusing a stored id would let
        // two lineages emit ops under one client, and yrs resolves same
        // (client, clock) collisions by keeping the first-integrated item —
        // the other side's edit is silently dropped (divergence without a
        // conflict). Rotating on every open covers a copy to another
        // device, a VM clone, a backup restore on THIS device (the
        // discarded "future" ops may still live on peers under the old id),
        // and two live copies of one vault (same device id, both editing).
        if let Some(prev) = index
            .device
            .as_ref()
            .filter(|d| d.id != device.short_id())
        {
            tracing::warn!(
                "vault opened on a different device than its index records \
                 ({} -> {}): rotating the CRDT writer id",
                prev.id,
                device.short_id()
            );
        }
        index.crdt_client = Some(Self::random_crdt_client());
        index.crdt_device = Some(device.short_id());
        let conflicts = ConflictStore::open(&root)
            .context("cannot load conflict store")?;
        // the manifest is loaded once and held in memory (batched
        // flushes instead of a reload+resave per note)
        let manifest = crate::crdt::Manifest::load(&root);
        let mut v = Self {
            root: root.clone(),
            index,
            device,
            conflicts,
            manifest,
            manifest_dirty: 0,
            rebootstraps: 0,
            crdt_collisions: 0,
            #[cfg(test)]
            crdt_fault_after_doc_save: false,
        };
        v.scan_and_repair()
            .context("vault scan failed")?;
        // drop trash entries past the retention window
        let _ = v.prune_trash();
        v.migrate_assets_dir();
        Ok(v)
    }

    /// Read and reset the observability counters of the finished sync
    /// session (the agent calls it in the same place it flushes the
    /// manifest).
    pub fn take_sync_counters(&mut self) -> (usize, usize) {
        let (r, c) = (self.rebootstraps, self.crdt_collisions);
        self.rebootstraps = 0;
        self.crdt_collisions = 0;
        (r, c)
    }

    /// persist the in-memory manifest if it has unflushed mutations.
    /// The sync agent calls it at the end of a session; it also runs
    /// automatically every MANIFEST_FLUSH_EVERY mutations and on Drop.
    /// A failed flush keeps the mutations marked dirty (retried next time)
    /// — the manifest is a cache, so a lost flush degrades, never corrupts.
    pub fn flush_manifest(&mut self) {
        if self.manifest_dirty == 0 {
            return;
        }
        if let Err(e) = self.manifest.save(&self.root) {
            tracing::warn!("cannot flush the CRDT manifest: {e} (will retry)");
            return;
        }
        self.manifest_dirty = 0;
    }

    /// record a manifest mutation and schedule the batched flush.
    fn manifest_mutated(&mut self) {
        self.manifest_dirty += 1;
        if self.manifest_dirty >= MANIFEST_FLUSH_EVERY {
            self.flush_manifest();
        }
    }

    /// One-time upgrade: media assets moved from `assets/` into the hidden
    /// `.assets/` dir. The directory is renamed and every readable markdown
    /// reference rewritten (`assets/` -> `.assets/`, `./assets/` ->
    /// `./.assets/`); the index hashes of the rewritten notes are refreshed.
    /// Encrypted notes and conflict sidecars keep their legacy references —
    /// the asset scanner treats the two dir names as equivalent, so nothing
    /// is reported as an orphan.
    ///
    /// The rename is skipped (the legacy dir stays visible and the scanner
    /// keeps covering it) if `.assets/` already exists, or if `assets/`
    /// holds any `.md` file: those would otherwise leave `walk`'s scan
    /// (which skips `.assets`) and be silently tombstoned.
    fn migrate_assets_dir(&mut self) {
        let old = self.root.join("assets");
        let new = self.root.join(".assets");
        if !old.is_dir() || new.exists() || has_md_file(&old) {
            return;
        }
        if std::fs::rename(&old, &new).is_err() {
            return;
        }
        let mut changed = false;
        if let Ok(files) = walk_md(&self.root) {
            for f in files {
                let Ok(raw) = std::fs::read_to_string(&f) else {
                    continue;
                };
                if frontmatter::is_encrypted(&raw) {
                    continue; // ciphertext is not (and must not be) rewritten
                }
                if !raw.contains("(assets/") && !raw.contains("(./assets/") {
                    continue;
                }
                let next = raw
                    .replace("(./assets/", "(./.assets/")
                    .replace("(assets/", "(.assets/");
                if next == raw {
                    continue;
                }
                if std::fs::write(&f, next.as_bytes()).is_err() {
                    continue;
                }
                let Ok(rel) = to_rel_slash(&f, &self.root) else {
                    continue;
                };
                let hash = body_hash(&next);
                for s in self.index.notes.values_mut() {
                    if !s.deleted && s.path == rel {
                        s.hash = hash.clone();
                    }
                }
                changed = true;
            }
        }
        if changed {
            let _ = self.save_index();
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn device(&self) -> &DeviceIdentity {
        &self.device
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Advance and persist the device clock, returning the new value.
    fn next_clock(&mut self) -> Hlc {
        let dev_id = self
            .index
            .device
            .as_ref()
            .map(|d| d.id.clone())
            .unwrap_or_else(|| self.device.short_id());
        let mut hlc = self
            .index
            .device_clock
            .clone()
            .unwrap_or_else(|| Hlc::now(dev_id));
        hlc.tick();
        self.index.device_clock = Some(hlc.clone());
        hlc
    }

    /// Absorb a remote timestamp into the device clock (HLC receive).
    fn absorb_clock(&mut self, remote: &Hlc) {
        let dev_id = self
            .index
            .device
            .as_ref()
            .map(|d| d.id.clone())
            .unwrap_or_else(|| self.device.short_id());
        let mut hlc = self
            .index
            .device_clock
            .clone()
            .unwrap_or_else(|| Hlc::now(dev_id));
        hlc.receive(remote);
        self.index.device_clock = Some(hlc);
    }

    fn find_by_path(&self, rel: &str) -> Option<NoteSummary> {
        // the path owner is the live note with the highest HLC
        self.index
            .notes
            .values()
            .filter(|s| s.path == rel && !s.deleted)
            .max_by(|a, b| a.hlc.cmp(&b.hlc))
            .cloned()
    }

    /// The identity a manually added / reappeared file gets. A frontmatter
    /// id we do not know is kept (a copy from another device may legitimately
    /// carry one); an id belonging to a note we TOMBSTONED is replaced with a
    /// fresh one: reusing the dead identity would resurrect the delete with a
    /// fresh (newest) HLC and propagate that choice to every peer (P1-11).
    fn file_uuid(&self, content: &str) -> Uuid {
        let id = frontmatter::extract_id(content).and_then(|id| id.parse::<Uuid>().ok());
        match id {
            Some(id)
                if self
                    .index
                    .notes
                    .get(&id)
                    .map(|s| s.deleted)
                    .unwrap_or(false) =>
            {
                Uuid::new_v4()
            }
            other => other.unwrap_or_else(Uuid::new_v4),
        }
    }

    fn abs_path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn save_index(&mut self) -> Result<()> {
        self.index.save(&self.root)
    }
}
