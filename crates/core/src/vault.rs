use crate::conflict::{Conflict, ConflictStore};
use crate::frontmatter;
use crate::hlc::Hlc;
use crate::index::Index;
use crate::note::{body_hash, rewrite_title, Note, NoteSummary};
use crate::{DeviceIdentity, NoteUpdate};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// mass-disappearance threshold: more than this many missing files AND
/// more than this percent of the live notes.
const MASS_GONE_MIN: usize = 5;
const MASS_GONE_PERCENT: u32 = 20;

/// trash retention: deleted files are kept this long (30 days).
const TRASH_RETENTION_SECS: u64 = 30 * 24 * 3600;

/// 0.5.9 (M12): a peer can repeatedly create and delete large notes, each
/// landing in the trash with a 30-day retention — unbounded disk growth. The
/// total trash size is capped; once exhausted, a deleted file is removed
/// without the retention safety net (bounded disk over a guaranteed net).
const MAX_TRASH_BYTES: u64 = 1024 * 1024 * 1024;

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

    /// All known notes (live + tombstones) with their current summaries.
    pub fn notes(&self) -> Vec<NoteSummary> {
        let mut v: Vec<NoteSummary> = self.index.notes.values().cloned().collect();
        // Old index entries (written before base_hash existed) carry no base
        // hash: recover it from the sidecar so sync summaries stay complete.
        for s in &mut v {
            if !s.deleted && s.base_hash.is_none() {
                s.base_hash = self.base_hash_of(&s.uuid);
            }
        }
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v
    }

    pub fn live_notes(&self) -> Vec<NoteSummary> {
        self.notes().into_iter().filter(|n| !n.deleted).collect()
    }

    /// Live notes the UI shows: hidden (dot-prefixed) paths are excluded.
    /// Sync is unaffected — it enumerates `notes()`, which includes them.
    pub fn visible_notes(&self) -> Vec<NoteSummary> {
        self.live_notes()
            .into_iter()
            .filter(|n| !is_hidden_path(&n.path))
            .collect()
    }

    pub fn get(&self, uuid: &Uuid) -> Option<NoteSummary> {
        self.index.notes.get(uuid).cloned()
    }

    /// Orphan-asset report for the settings panel. `decrypted` is
    /// (uuid, plaintext) of the encrypted notes the caller could read
    /// (their keys are held in memory); every other encrypted note counts
    /// into `encrypted_unchecked`. Conflict sidecars hold peer versions —
    /// their references count as used too.
    pub fn asset_report(&self, decrypted: &[(Uuid, String)]) -> crate::assets::AssetReport {
        let mut bodies: Vec<String> = Vec::new();
        let mut unchecked = 0usize;
        for s in self.live_notes() {
            if s.encrypted {
                match decrypted.iter().find(|(u, _)| *u == s.uuid) {
                    Some((_, plain)) => bodies.push(plain.clone()),
                    None => unchecked += 1,
                }
            } else if let Ok(n) = self.read(&s.uuid) {
                bodies.push(n.content);
            }
        }
        for c in self.conflicts.list() {
            if let Ok(content) = self.conflicts.read_their(c) {
                bodies.push(content);
            }
        }
        crate::assets::scan(&self.root, &bodies, unchecked)
    }

    /// Delete asset files (guarded to `.assets/`, or the legacy `assets/`,
    /// in the core). Assets are not indexed, so no HLC/index update is
    /// needed. Returns freed bytes.
    pub fn delete_assets(&self, paths: &[String]) -> anyhow::Result<u64> {
        crate::assets::delete(&self.root, paths)
    }

    /// The media files a note body references that exist in this vault
    /// (path + hash) — what goes into the summary's `assets` list. Always
    /// empty for encrypted notes: the references are unknowable inside
    /// ciphertext, and a stale list would mislead the sync delta.
    pub fn assets_of(&self, content: &str) -> Vec<crate::note::AssetRef> {
        if frontmatter::is_encrypted(content) {
            return Vec::new();
        }
        crate::assets::referenced_assets(&self.root, content)
    }

    /// Store a media file received from a peer (guarded to the asset dirs).
    pub fn write_asset(&self, rel: &str, data: &[u8]) -> anyhow::Result<()> {
        crate::assets::write(&self.root, rel, data)
    }

    /// Recompute a note summary's asset list from the content on disk and
    /// the files that currently exist. Called after asset files arrived
    /// from a peer (they are written AFTER apply_update, so the list the
    /// apply computed is stale until this runs).
    pub fn refresh_assets(&mut self, uuid: &Uuid) -> Result<()> {
        let Some(s) = self.index.notes.get(uuid).cloned() else {
            return Ok(());
        };
        if s.deleted {
            return Ok(());
        }
        let Ok(n) = self.read(uuid) else {
            return Ok(());
        };
        let mut s = s;
        s.assets = self.assets_of(&n.content);
        self.index.notes.insert(*uuid, s);
        self.save_index()?;
        Ok(())
    }

    /// Read full note content for a uuid.
    pub fn read(&self, uuid: &Uuid) -> Result<Note> {
        let s = self
            .index
            .notes
            .get(uuid)
            .ok_or_else(|| anyhow::anyhow!("unknown note {uuid}"))?
            .clone();
        if s.deleted {
            bail!("note {uuid} is deleted");
        }
        let path = self.abs_path(&s.path);
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("read {}", path.display()))?;
        Ok(Note {
            uuid: *uuid,
            path: s.path,
            content,
            hlc: s.hlc,
            deleted: false,
        })
    }

    /// Create or overwrite a note at a relative path.
    /// If the path is known, keeps its uuid; otherwise assigns a fresh one.
    /// Returns the updated summary.
    pub fn write(&mut self, rel_path: &str, content: &str) -> Result<NoteSummary> {
        let rel = normalize_rel_path(rel_path)?;
        // store LF only: CRLF (pasted from a Windows app, or an older vault
        // file) would make the note look "changed" on every line to a peer
        // with different line endings
        let content = crate::threeway::normalize_newlines(content);
        let hlc = self.next_clock();
        let existing = self.find_by_path(&rel);
        // a hidden (dot) note cannot be CREATED, but an existing hidden file
        // keeps working (it was legal before the rule and stays synced)
        if existing.is_none() && is_hidden_path(&rel) {
            bail!("note names cannot start with '.'");
        }
        let uuid = existing.as_ref().map(|s| s.uuid).unwrap_or_else(Uuid::new_v4);

        let with_id = frontmatter::ensure_id(&content, &uuid.to_string());
        let abs = self.abs_path(&rel);
        // 0.5.3: the file content BEFORE this write (the CRDT diff base)
        let prev_file = existing
            .as_ref()
            .and_then(|s| std::fs::read_to_string(self.abs_path(&s.path)).ok());
        if existing.is_some() {
            // P1-5: the note already exists — keep its previous version
            self.save_snapshot(&uuid, &abs, &with_id);
        }
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("mkdir {}", parent.display()))?;
        }
        atomic_write(&abs, with_id.as_bytes())
            .with_context(|| format!("write {}", abs.display()))?;
        // 0.5.3: apply the edit to the note's CRDT document (the file is
        // the user-facing projection; the doc carries the causal history).
        // A CRDT problem degrades to the legacy path — it must never block
        // a save.
        if let Some(mut doc) =
            self.load_or_bootstrap_crdt(&uuid, prev_file.as_deref().unwrap_or(&with_id))
        {
            let from = doc.content();
            if from != with_id && doc.apply_edit(&from, &with_id).is_ok() {
                self.save_crdt(&uuid, &doc);
            }
        }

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
            // a local edit does not move the merge base
            base_hash: self.base_hash_of(&uuid),
        };
        self.index.notes.insert(uuid, summary.clone());
        // a local write is the newest state on the path: any other live uuid
        // at this path (split from disconnected edits) loses now
        self.reconcile_path(&rel)?;
        self.save_index()?;
        Ok(summary)
    }

    /// `write` with an explicit merge base: `base` is the content the caller
    /// (the editor) started from. When the file changed since then (a peer
    /// sync pulled in a newer version, an external editor touched the file),
    /// the content is three-way-merged against that base instead of
    /// replacing the file: disjoint edits combine (both survive),
    /// overlapping edits yield `Conflict` and nothing is written (see
    /// `WriteOutcome`). `None` base keeps the plain `write` semantics.
    pub fn write_with_base(
        &mut self,
        rel_path: &str,
        content: &str,
        base: Option<&str>,
    ) -> Result<WriteOutcome> {
        let rel = normalize_rel_path(rel_path)?;
        if let (Some(base), Some(existing)) =
            (base, self.find_by_path(&rel).filter(|s| !s.deleted))
        {
            if let Ok(prev) = std::fs::read_to_string(self.abs_path(&existing.path)) {
                if !textually_equal(&prev, base) {
                    return match crate::threeway::merge(base, content, &prev) {
                        crate::threeway::Merge::Ok(m) => {
                            if textually_equal(&m, content) {
                                // The file's newer lines are exactly the
                                // caller's own (the same change made twice):
                                // the plain write is the merge.
                                Ok(WriteOutcome::Saved(self.write(rel_path, content)?))
                            } else {
                                // Write the MERGED text: the doc diff against
                                // the current file then carries only the
                                // caller's new lines (the peer's lines are
                                // already in the file and in the doc's
                                // history).
                                Ok(WriteOutcome::Merged {
                                    summary: self.write(rel_path, &m)?,
                                    content: m,
                                })
                            }
                        }
                        crate::threeway::Merge::Conflict => Ok(WriteOutcome::Conflict {
                            disk: prev,
                        }),
                    };
                }
            }
        }
        Ok(WriteOutcome::Saved(self.write(rel_path, content)?))
    }

    /// Delete a note: removes the file and stores a tombstone.
    pub fn delete(&mut self, uuid: &Uuid) -> Result<NoteSummary> {
        let s = self
            .index
            .notes
            .get(uuid)
            .ok_or_else(|| anyhow::anyhow!("unknown note {uuid}"))?
            .clone();
        let abs = self.abs_path(&s.path);
        // the file lands in the trash (30-day retention) instead of
        // vanishing — a delete is recoverable for a month.
        if let Err(e) = self.trash_file(uuid, &abs) {
            tracing::warn!("cannot trash {} : {e}", abs.display());
        }
        if abs.exists() {
            std::fs::remove_file(&abs).with_context(|| format!("rm {}", abs.display()))?;
        }
        // a deleted note has no restorable previous version (P1-5)
        let _ = std::fs::remove_file(self.snapshot_path(uuid));
        // the folder is intentionally kept when it becomes empty (same as
        // right after creation); the user removes it explicitly if wanted
        let hlc = self.next_clock();
        let summary = NoteSummary {
            uuid: *uuid,
            path: s.path.clone(),
            hlc,
            hash: String::new(),
            deleted: true,
            title: String::new(),
            preview: String::new(),
            encrypted: s.encrypted,
            assets: Vec::new(),
            base_hash: None,
        };
        self.index.notes.insert(*uuid, summary.clone());
        // a deleted note has no shared base, no CRDT state and no pending
        // conflicts
        self.remove_base(uuid);
        self.remove_crdt(uuid);
        self.conflicts.clear_for_note(uuid);
        self.conflicts.save()?;
        // deleting a note kills the whole path, not just this uuid
        self.reconcile_path(&s.path)?;
        self.save_index()?;
        Ok(summary)
    }

    /// Move/rename a note (uuid preserved). With `new_title` the note's
    /// heading is rewritten to the new name (a move alone leaves the
    /// content — and the list title — untouched).
    pub fn rename(
        &mut self,
        uuid: &Uuid,
        new_rel_path: &str,
        new_title: Option<&str>,
    ) -> Result<NoteSummary> {
        let s = self
            .index
            .notes
            .get(uuid)
            .ok_or_else(|| anyhow::anyhow!("unknown note {uuid}"))?
            .clone();
        let new_rel = normalize_rel_path(new_rel_path)?;
        if is_hidden_path(&new_rel) {
            bail!("note names cannot start with '.'");
        }
        // P0-4: refuse to rename onto a path already held by a DIFFERENT live
        // note — applying it would silently destroy that note.
        if self
            .index
            .notes
            .values()
            .any(|s2| s2.path == new_rel && s2.uuid != *uuid && !s2.deleted)
        {
            bail!("cannot rename onto '{new_rel}': a note is already there");
        }
        let old_abs = self.abs_path(&s.path);
        let new_abs = self.abs_path(&new_rel);
        // resolve the title rewrite (and its encrypted-note guard) BEFORE
        // moving anything, so a rejected rename leaves the vault untouched
        let title_rewrite: Option<String> =
            match new_title.map(str::trim).filter(|t| !t.is_empty()) {
                Some(t) if t != s.title => {
                    let raw = std::fs::read_to_string(&old_abs)
                        .with_context(|| format!("read {}", old_abs.display()))?;
                    if frontmatter::is_encrypted(&raw) {
                        anyhow::bail!("cannot rename an encrypted note yet");
                    }
                    // LF only, same as write(): a CRLF file must not stay CRLF
                    Some(rewrite_title(&crate::threeway::normalize_newlines(&raw), t))
                }
                _ => None,
            };
        if let Some(parent) = new_abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&old_abs, &new_abs)
            .with_context(|| format!("rename {} -> {}", old_abs.display(), new_abs.display()))?;
        // the old folder is kept when the move empties it
        let hlc = self.next_clock();
        let (title, preview, hash, assets) = match &title_rewrite {
            Some(content) => {
                atomic_write(&new_abs, content.as_bytes())
                    .with_context(|| format!("write {}", new_abs.display()))?;
                let (title, preview) = crate::note::title_preview(content);
                (title, preview, body_hash(content), self.assets_of(content))
            }
            None => (s.title.clone(), s.preview.clone(), s.hash.clone(), s.assets.clone()),
        };
        let summary = NoteSummary {
            uuid: *uuid,
            path: new_rel.clone(),
            hlc,
            hash,
            deleted: false,
            title,
            preview,
            encrypted: s.encrypted,
            assets,
            // a rename does not move the merge base
            base_hash: s.base_hash,
        };
        self.index.notes.insert(*uuid, summary.clone());
        // the rename is the newest state on the destination path
        self.reconcile_path(&new_rel)?;
        self.save_index()?;
        Ok(summary)
    }

    /// Create a (possibly nested) folder inside the vault.
    /// Empty folders are local-only: folders have no index entries, so a peer
    /// learns about a folder when a note is moved into it (or created there).
    pub fn create_folder(&mut self, rel_dir: &str) -> Result<String> {
        let rel = normalize_dir_rel_path(rel_dir)?;
        if rel.split('/').any(is_hidden) {
            bail!("folder names cannot start with '.'");
        }
        let abs = self.root.join(&rel);
        std::fs::create_dir_all(&abs)
            .with_context(|| format!("mkdir {}", abs.display()))?;
        Ok(rel)
    }

    /// Rename/move a folder: the directory on disk plus every index entry
    /// (live notes AND tombstones) whose path lies under it. Each moved entry
    /// gets a fresh HLC so the move lands in sync deltas like any edit.
    /// Returns the number of index entries moved.
    pub fn rename_folder(&mut self, old_rel: &str, new_rel: &str) -> Result<usize> {
        let old = normalize_dir_rel_path(old_rel)?;
        let new = normalize_dir_rel_path(new_rel)?;
        if new.split('/').any(is_hidden) {
            bail!("folder names cannot start with '.'");
        }
        if old == new {
            bail!("folder already has that name");
        }
        if new.starts_with(&format!("{old}/")) {
            bail!("cannot move a folder into its own subtree: {new}");
        }
        let old_abs = self.root.join(&old);
        let new_abs = self.root.join(&new);
        if !old_abs.is_dir() {
            bail!("folder not found: {old}");
        }
        if new_abs.exists() {
            bail!("folder already exists: {new}");
        }
        if let Some(parent) = new_abs.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
        }
        std::fs::rename(&old_abs, &new_abs)
            .with_context(|| format!("rename folder {old} -> {new}"))?;

        let old_prefix = format!("{old}/");
        let new_prefix = format!("{new}/");
        let moved: Vec<(Uuid, NoteSummary)> = self
            .index
            .notes
            .iter()
            .filter(|(_, s)| s.path.starts_with(&old_prefix))
            .map(|(u, s)| (*u, s.clone()))
            .collect();
        let count = moved.len();
        for (u, s) in moved {
            let new_path = format!("{}{}", new_prefix, &s.path[old_prefix.len()..]);
            let hlc = self.next_clock();
              self.index.notes.insert(
                u,
                NoteSummary {
                    uuid: u,
                    path: new_path,
                    hlc,
                    hash: s.hash,
                    deleted: s.deleted,
                    // a folder move does not touch the content
                    title: s.title,
                    preview: s.preview,
                    encrypted: s.encrypted,
                    assets: s.assets,
                    base_hash: s.base_hash,
                },
            );
        }
        self.save_index()?;
        Ok(count)
    }

    /// Delete a folder: every note under it is deleted (file removed +
    /// tombstone, like a single-note delete, so the deletion propagates),
    /// then the directory tree is removed from disk. Returns the deleted
    /// summaries.
    pub fn delete_folder(&mut self, rel_dir: &str) -> Result<Vec<NoteSummary>> {
        let rel = normalize_dir_rel_path(rel_dir)?;
        let prefix = format!("{rel}/");
        let doomed: Vec<Uuid> = self
            .index
            .notes
            .iter()
            .filter(|(_, s)| !s.deleted && s.path.starts_with(&prefix))
            .map(|(u, _)| *u)
            .collect();
        let mut out = Vec::new();
        for u in doomed {
            let s = self.delete(&u)?;
            out.push(s);
        }
        let abs = self.root.join(&rel);
        if abs.exists() {
            std::fs::remove_dir_all(&abs)
                .with_context(|| format!("rmdir {}", abs.display()))?;
        }
        Ok(out)
    }

    /// All vault folders as relative slash-separated paths, sorted.
    pub fn list_folders(&self) -> Vec<String> {
        let mut out = Vec::new();
        walk_dirs(&self.root, &self.root, &mut out);
        out.sort();
        out
    }

    /// Search note bodies (case-insensitive substring). Returns matching summaries.
    pub fn search(&self, query: &str) -> Vec<NoteSummary> {
        let q = query.to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        self.visible_notes()
            .into_iter()
            .filter(|s| {
                let abs = self.abs_path(&s.path);
                std::fs::read_to_string(&abs)
                    .map(|c| c.to_lowercase().contains(&q))
                    .unwrap_or(false)
            })
            .collect()
    }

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

        // A version the user already rejected with "keep ours" arrives again:
        // dropping it IS the resolution. It must be ignored on BOTH paths —
        // the winner path would re-ask (suppressed conflicts are not recorded)
        // and the loser path would fold its edits back in via a clean merge.
        if !u.deleted
            && !u.forced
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
                let outcome = if u.forced {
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
        // (the v0.5.0 LWW gap). With an unverified common ancestor we never
        // auto-resolve: identical content needs no merge at all (and
        // reconcile_bases heals the stale base), otherwise the user decides.
        if let Some(peer_base) = &u.base_hash {
            if peer_base.as_str() != body_hash(&base) {
                // The peer's base is not OUR base — but it may be OUR CURRENT
                // CONTENT: the peer branched from the version we hold now
                // (typical after one side resolved a conflict and the other
                // edited on top of it). Then the peer's version is verified:
                // it is a direct descendant of ours, so adopt it as-is.
                if peer_base.as_str() == body_hash(&ours) {
                    return Ok(MergeOutcome::Adopt);
                }
                // identical TEXT (CRLF vs LF aside) needs no decision
                if textually_equal(theirs, &ours) {
                    return Ok(MergeOutcome::Noop);
                }
                self.record_conflict(u, &p, theirs, peer_name);
                return Ok(MergeOutcome::Conflict);
            }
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
    fn record_conflict(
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

    /// A fresh 32-bit CRDT client id. 32-bit bound: yrs 0.21's update
    /// decoder reads client ids as u32, so a wider id would be silently
    /// truncated on the wire (corrupting history identity).
    fn random_crdt_client() -> u64 {
        (Uuid::new_v4().as_u128() & 0xFFFF_FFFF).max(1) as u64
    }

    /// This session's CRDT client id (rotated on every `Vault::open` and
    /// after every full-replacement adopt, see those): one writer identity
    /// per open session across all notes. The fallback below is defensive —
    /// open() always sets a valid id, this only covers an index missing the
    /// field (corrupt / hand-written).
    fn crdt_client(&mut self) -> u64 {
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

    fn crdt_shared_path(&self, uuid: &Uuid, peer_id: &str) -> PathBuf {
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

    fn clear_crdt_intent(&self, uuid: &Uuid) {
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
    fn write_seed(&mut self, uuid: &Uuid, content: &str, sv: &[(u64, u32)]) {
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
    fn load_or_bootstrap_crdt(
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

    fn save_crdt(&mut self, uuid: &Uuid, doc: &crate::crdt::NoteDoc) {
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
    fn adopt_crdt_state(&mut self, uuid: &Uuid, state: &[u8]) -> Option<crate::crdt::NoteDoc> {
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
    fn remove_crdt(&mut self, uuid: &Uuid) {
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
    fn record_shared(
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
    fn crdt_reconcile(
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

    /// The base sidecar: the last version of the note both sides shared —
    /// the reference point for three-way merges. `.spidernotes/base/<uuid>`.
    fn base_path(&self, uuid: &Uuid) -> PathBuf {
        self.root.join(Index::DIR).join("base").join(uuid.to_string())
    }

    /// The snapshot sidecar: the version the note held BEFORE its most recent
    /// replacement — local "undo" protection (P1-5). `.spidernotes/snapshots/<uuid>`.
    /// Local-only: never synced, never shared with peers.
    fn snapshot_path(&self, uuid: &Uuid) -> PathBuf {
        self.root.join(Index::DIR).join("snapshots").join(uuid.to_string())
    }

    /// Best-effort: before the note file at `abs` is replaced by
    /// `new_content`, preserve its current on-disk content as the snapshot.
    /// Skipped when nothing actually changes. A failure here never fails the
    /// caller's write — the snapshot is a safety net, not a gate.
    fn save_snapshot(&self, uuid: &Uuid, abs: &Path, new_content: &str) {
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
    fn trash_file(&self, uuid: &Uuid, abs: &Path) -> Result<Option<PathBuf>> {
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

    fn read_base(&self, uuid: &Uuid) -> Option<String> {
        std::fs::read_to_string(self.base_path(uuid)).ok()
    }

    /// sha256 of the base sidecar (the hash carried in
    /// `NoteSummary::base_hash`), or `None` when no base is recorded.
    fn base_hash_of(&self, uuid: &Uuid) -> Option<String> {
        self.read_base(uuid).map(|c| body_hash(&c))
    }

    fn write_base(&mut self, uuid: &Uuid, content: &str) -> Result<()> {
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

    fn remove_base(&mut self, uuid: &Uuid) {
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

/// What to do with an incoming version of a note we also hold.
enum MergeOutcome {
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

/// True for a dot-prefixed path component (`.assets`, `.hidden.md`, …).
fn is_hidden(comp: &str) -> bool {
    comp.starts_with('.')
}

/// A note/folder path with a dot-prefixed component is hidden: it does
/// not appear in listings or search and cannot be created. Existing hidden
/// files keep working — they are read, saved, found by uuid and synced.
pub fn is_hidden_path(rel: &str) -> bool {
    rel.split('/').any(is_hidden)
}

/// Write `data` to `path` atomically AND durably: temp file in the same
/// directory, fsync, rename over the target, sync the directory. A crash or
/// power loss leaves the PREVIOUS file intact and the new content durable
/// (P1-8).
fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    crate::fsutil::atomic_write(path, data)
}

/// Normalize a relative path: strip leading `/`, use `/` separators, forbid `..`.
pub fn normalize_rel_path(p: &str) -> Result<String> {
    let trimmed = p.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        bail!("empty path");
    }
    for comp in trimmed.split('/') {
        if comp == ".." {
            bail!("path component '..' not allowed: {p}");
        }
    }
    if !trimmed.ends_with(".md") {
        bail!("only .md notes are supported: {p}");
    }
    Ok(trimmed.to_string())
}

/// 0.5.9 / 0.5.10: validate a note path that a PEER sends in a sync update.
/// Unlike `normalize_rel_path` (lenient: it strips leading `/` for user-typed
/// paths), this one REJECTS — a peer path becomes a real file path in
/// `apply_update_peer` (note writes, remote deletes, moves), and an absolute
/// path or `..` component would reach outside the vault.
///
/// The rules are OS-agnostic: a path is rejected on EVERY OS if it would be
/// dangerous on the STRICTEST one (Windows). Honest peers always send
/// forward-slash, lowercase, reserved-name-free paths, so rejecting the
/// Windows-hostile forms costs nothing and closes the cross-platform gap.
///
/// Rules: non-empty, ≤4096 bytes, no control characters (R6), no backslash
/// (R1), not absolute (no leading `/`, no `C:`/`\\` form — R1/R2 cover the
/// Windows absolutes), every component non-empty and not `.`/`..`, no `:` in
/// any component (R2), no component ending in `.` or ` ` (R4), no reserved
/// dir (`.spidernotes`/`.assets`, case-insensitive — R5), no Windows reserved
/// device name (R3), and a `.md` suffix (the vault only ever indexes `.md`
/// notes, so an honest peer never sends anything else).
pub fn is_valid_peer_note_path(p: &str) -> bool {
    const MAX_LEN: usize = 4096;
    let t = p.trim();
    if t.is_empty() || t.len() > MAX_LEN {
        return false;
    }
    // R6: no control characters (U+0000-U+001F) — a NUL, newline or tab could
    // truncate or confuse a downstream path handler.
    if t.chars().any(|c| (c as u32) < 0x20) {
        return false;
    }
    // R1: no backslash anywhere. Honest peers always use '/'; on Windows '\'
    // is a path separator, so "a\..\x" and "\x" would be real traversal /
    // absolute paths there.
    if t.contains('\\') {
        return false;
    }
    if t.starts_with('/') {
        return false;
    }
    // Windows absolute path ("C:..." / "\\..."): the "\\" form is already
    // caught by R1, the "C:" form by R2 (any ':' in a component).
    if t.len() >= 2 && t.as_bytes()[1] == b':' {
        return false;
    }
    if !t.ends_with(".md") {
        return false;
    }
    for comp in t.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return false;
        }
        // R2: no ':' in any component (drive letters / drive-relative paths).
        if comp.contains(':') {
            return false;
        }
        // R4: no component ending in '.' or ' ' — Windows silently strips
        // trailing dots/spaces, so "a ./b.md" would land in "a/b.md" there.
        if matches!(comp.chars().last(), Some('.' | ' ')) {
            return false;
        }
        let lc = comp.to_ascii_lowercase();
        // R5: reserved dirs, case-insensitive (Windows paths are
        // case-insensitive, so ".SPIDERNOTES" is the same dir as ".spidernotes").
        if lc == ".spidernotes" || lc == ".assets" {
            return false;
        }
        // R3: Windows reserved device names (CON, PRN, AUX, NUL, COM1-9,
        // LPT1-9), with or without extension, case-insensitive. The stem is
        // the part before the first dot; a longer name (e.g. "connect") is
        // not reserved.
        let stem = lc.split('.').next().unwrap_or("");
        if is_windows_reserved_stem(stem) {
            return false;
        }
    }
    true
}

/// 0.5.10 (P1/R3): the part of a Windows file name before the first dot that
/// is a reserved device name (case-insensitive). Such a name cannot be used
/// as a file or directory on Windows, so a peer sending it is not an honest
/// cross-platform peer.
fn is_windows_reserved_stem(stem: &str) -> bool {
    const RESERVED: &[&str] = &[
        "con", "prn", "aux", "nul",
        "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9",
        "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
    ];
    RESERVED.contains(&stem)
}

/// 0.5.9: a full device id is the hex of a 32-byte ed25519 public key —
/// exactly 64 lowercase hex chars (`DeviceIdentity::id`).
pub fn is_valid_device_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// 0.5.9: a short device id (HLC tiebreak, shared-record key) is the first
/// 16 chars of a full id — exactly 16 lowercase hex chars.
pub fn is_valid_short_device_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// 0.5.9: the `device` field an HLC carries is either a full or a short
/// device id (both are produced by this codebase; anything else is
/// foreign input).
pub fn is_valid_hlc_device(s: &str) -> bool {
    is_valid_device_id(s) || is_valid_short_device_id(s)
}

/// Normalize a relative folder path: strip leading/trailing `/`, forbid
/// `..`, `.`, empty components and the reserved index dir.
pub fn normalize_dir_rel_path(p: &str) -> Result<String> {
    let trimmed = p.trim().trim_matches('/');
    if trimmed.is_empty() {
        bail!("empty folder path");
    }
    for comp in trimmed.split('/') {
        if comp == ".." {
            bail!("path component '..' not allowed: {p}");
        }
        if comp == "." || comp.is_empty() {
            bail!("bad path component in folder: {p}");
        }
        if comp == Index::DIR {
            bail!("folder name {comp} is reserved");
        }
    }
    Ok(trimmed.to_string())
}

fn walk_dirs(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for e in entries.flatten() {
        let p = e.path();
        // 0.5.9 (L3): never follow a symlinked dir — its target may be
        // outside the vault (an untrusted archive or a local attacker).
        if e.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        if !p.is_dir() {
            continue;
        }
        // dot-prefixed dirs are hidden from the listings: the reserved
        // index dir (.spidernotes), the media dir (.assets), and anything
        // else the user placed there
        if p.file_name().map(|n| n.to_string_lossy().starts_with('.')).unwrap_or(false) {
            continue;
        }
        if let Ok(rel) = p.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
        walk_dirs(root, &p, out);
    }
}

fn walk_md(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    walk(root, &mut out)?;
    out.sort();
    Ok(out)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        // the index dir and the media dir never hold notes. Other dot
        // dirs are still walked: hiding them from the index would
        // tombstone the notes inside on the next scan
        if p.file_name().map(|n| n == ".spidernotes" || n == ".assets").unwrap_or(false) {
            continue;
        }
        // 0.5.9 (L3): never follow a symlink (dir or file) — indexing the
        // target would pull a file that lives outside the vault into the
        // index and sync it to peers.
        if e.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        if p.is_dir() {
            walk(&p, out)?;
        } else if p.extension().is_some_and(|x| x == "md") {
            out.push(p);
        }
    }
    Ok(())
}

/// Whether `dir` (recursively) contains any `.md` file. Used to guard the
/// `assets/` -> `.assets/` migration: a markdown file in there is a real
/// note, and moving it under the (scan-skipped) `.assets` dir would
/// tombstone it.
fn has_md_file(dir: &Path) -> bool {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return false,
    };
    for e in entries.flatten() {
        let p = e.path();
        // 0.5.9 (L3): never follow a symlink (dir or file) — its target may
        // be outside the vault.
        if e.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        if p.is_dir() {
            if has_md_file(&p) {
                return true;
            }
        } else if p.extension().is_some_and(|x| x == "md") {
            return true;
        }
    }
    false
}

fn to_rel_slash(p: &Path, root: &Path) -> Result<String> {
    let rel = p.strip_prefix(root).context("strip prefix")?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

/// True when two texts are equal modulo line endings (CRLF on a Windows
/// device vs LF elsewhere must never look like a divergence).
fn textually_equal(a: &str, b: &str) -> bool {
    crate::threeway::normalize_newlines(a) == crate::threeway::normalize_newlines(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "spidernotes-vault-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mk_vault() -> (Vault, Guard) {
        let dir = tmpdir();
        let dev = DeviceIdentity::generate("test-device").unwrap();
        let v = Vault::open(&dir, dev).unwrap();
        (v, Guard(dir))
    }

    #[test]
    fn split_path_becomes_conflict_not_silent_loss() {
        // Two disconnected devices create the same path with different uuids
        // (the "triangle" split). Instead of one silently winning and the
        // other being destroyed, each device keeps its OWN live note and
        // records the peer's version as a conflict (never a silent loss).
        let (mut a, ga) = mk_vault();
        let sa = a.write("shared.md", "A version").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (mut b, gb) = mk_vault();
        let sb = b.write("shared.md", "B version").unwrap();
        assert_ne!(sa.uuid, sb.uuid);

        // a receives b's note at the same path: a keeps its own live and
        // records b's version as a conflict
        a.apply_update(&sb.to_update(Some("B version".into())), "b").unwrap();
        assert!(!a.get(&sa.uuid).unwrap().deleted, "a's note must stay live");
        assert_eq!(
            a.live_notes().iter().filter(|n| n.path == "shared.md").count(),
            1
        );
        assert!(
            std::fs::read_to_string(ga.0.join("shared.md"))
                .unwrap()
                .contains("A version"),
            "a's content must survive"
        );
        let ca = a.conflicts();
        assert_eq!(ca.len(), 1, "peer's version recorded as a conflict");
        assert_eq!(ca[0].note_uuid, sa.uuid, "conflict keyed by the live note");
        assert!(a.conflict_content(&ca[0].id).unwrap().contains("B version"));

        // symmetric for b
        b.apply_update(&sa.to_update(Some("A version".into())), "a").unwrap();
        assert!(!b.get(&sb.uuid).unwrap().deleted, "b's note must stay live");
        assert!(
            std::fs::read_to_string(gb.0.join("shared.md"))
                .unwrap()
                .contains("B version"),
            "b's content must survive"
        );
        let cb = b.conflicts();
        assert_eq!(cb.len(), 1);
        assert_eq!(cb[0].note_uuid, sb.uuid);
        assert!(b.conflict_content(&cb[0].id).unwrap().contains("A version"));
    }

    #[test]
    fn delete_note_with_pending_conflict_clears_it() {
        // A and B create the same path (split -> conflict on A). Deleting A's
        // own note removes the file and clears the now-moot conflict.
        let (mut a, ga) = mk_vault();
        let sa = a.write("shared.md", "A version").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (mut b, _gb) = mk_vault();
        let sb = b.write("shared.md", "B version").unwrap();
        a.apply_update(&sb.to_update(Some("B version".into())), "b").unwrap();
        assert_eq!(a.conflicts().len(), 1, "split became a conflict");
        // deleting A's own note removes the file and clears the conflict
        a.delete(&sa.uuid).unwrap();
        let raw = std::fs::read_to_string(ga.0.join("shared.md"));
        assert!(raw.is_err(), "file gone after delete");
        assert!(a.get(&sa.uuid).unwrap().deleted);
        assert!(a.conflicts().is_empty(), "moot conflict cleared on delete");
    }

    #[test]
    fn write_read_roundtrip() {
        let (mut v, _) = mk_vault();
        let s = v.write("notes/hello.md", "# Hello\n\nworld").unwrap();
        let n = v.read(&s.uuid).unwrap();
        // raw file content (frontmatter included)
        assert!(n.content.contains("# Hello\n\nworld"));
        assert!(n.content.contains("spidernotes-id:"));
        assert_eq!(v.live_notes().len(), 1);
    }

    #[test]
    fn write_same_path_keeps_uuid() {
        let (mut v, _) = mk_vault();
        let a = v.write("x.md", "v1").unwrap();
        let b = v.write("x.md", "v2").unwrap();
        assert_eq!(a.uuid, b.uuid);
        assert_ne!(a.hlc, b.hlc);
    }

    #[test]
    fn delete_tombstones() {
        let (mut v, _) = mk_vault();
        let s = v.write("x.md", "v1").unwrap();
        v.delete(&s.uuid).unwrap();
        let notes = v.notes();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].deleted);
        assert!(!v.root().join("x.md").exists());
    }

    #[test]
    fn rename_keeps_uuid() {
        let (mut v, _) = mk_vault();
        let s = v.write("a.md", "v1").unwrap();
        let r = v.rename(&s.uuid, "sub/b.md", None).unwrap();
        assert_eq!(r.uuid, s.uuid);
        assert_eq!(r.path, "sub/b.md");
        assert!(v.root().join("sub/b.md").exists());
    }

    #[test]
    fn rename_with_new_title_updates_content_and_hash() {
        let (mut v, _) = mk_vault();
        let s = v.write("a.md", "# Old\nbody text\n").unwrap();
        let r = v.rename(&s.uuid, "b.md", Some("New")).unwrap();
        assert_eq!(r.title, "New");
        assert_ne!(r.hash, s.hash);
        let raw = std::fs::read_to_string(v.root().join("b.md")).unwrap();
        assert!(raw.contains("# New\n"));
        assert!(!raw.contains("# Old"));
        // a move without a title keeps the content byte-identical
        let m = v.rename(&r.uuid, "c.md", None).unwrap();
        assert_eq!(m.title, "New");
        assert_eq!(m.hash, r.hash);
    }

    #[test]
    fn rename_encrypted_rejects_title_change() {
        let dir = tmpdir();
        let dev = DeviceIdentity::generate("d").unwrap();
        let mut v = Vault::open(&dir, dev).unwrap();
        let encrypted = "---\nspidernotes-id: x\nspidernotes-encrypted: true\n---\nAAAAciphertext\n";
        std::fs::write(dir.join("enc.md"), encrypted).unwrap();
        v.scan_and_repair().unwrap();
        let s = v.find_by_path("enc.md").unwrap();
        let err = v.rename(&s.uuid, "enc2.md", Some("New")).unwrap_err();
        assert!(err.to_string().contains("encrypted"), "{}", err);
        // a plain move of an encrypted note is fine
        let r = v.rename(&s.uuid, "enc2.md", None).unwrap();
        assert_eq!(r.path, "enc2.md");
    }

    #[test]
    fn encrypted_note_roundtrip_via_vault() {
        let (mut v, g) = mk_vault();
        let (file, _key) = crate::crypto::create("# Secret\n\ntop secret", "Secret", "pw")
            .unwrap();
        let s = v.write("secret.md", &file).unwrap();
        assert!(s.encrypted, "summary must flag the note as encrypted");
        assert_eq!(s.title, "Secret", "title comes from the frontmatter");
        assert!(s.preview.is_empty(), "no preview for ciphertext");
        // the on-disk content is ciphertext, not the plaintext
        let raw = std::fs::read_to_string(g.0.join("secret.md")).unwrap();
        assert!(!raw.contains("top secret"));
        assert!(crate::frontmatter::is_encrypted(&raw));
        // reading back still yields the ciphertext file
        let n = v.read(&s.uuid).unwrap();
        assert!(crate::frontmatter::is_encrypted(&n.content));
    }

    #[test]
    fn encrypted_diverged_versions_become_conflict_not_merge() {
        let (mut a, ga) = mk_vault();
        let (file, _key) = crate::crypto::create("# S\n\nbase", "S", "pw").unwrap();
        let sa = a.write("s.md", &file).unwrap();
        a.set_base(&sa.uuid, &file).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (mut b, _gb) = mk_vault();
        // b adopts a's version (shares the base), then both diverge
        b.apply_update(&sa.to_update(Some(file.clone())), "a").unwrap();
        b.set_base(&sa.uuid, &file).unwrap();

        let fa = crate::crypto::reencrypt(&file, "S", "# S\n\nedit A", &[7; 32]).unwrap();
        let fb = crate::crypto::reencrypt(&file, "S", "# S\n\nedit B", &[9; 32]).unwrap();
        a.write("s.md", &fa).unwrap();
        // b's diverged version arrives: must become a CONFLICT, not a merge
        let sb = b.write("s.md", &fb).unwrap();
        let applied = a.apply_update(&sb.to_update(Some(fb.clone())), "b").unwrap();
        assert!(!applied, "peer's diverged ciphertext must not win/merge");
        // our version stays live, the peer's is kept as a conflict
        let live = a.live_notes().into_iter().find(|n| n.path == "s.md").unwrap();
        assert_eq!(live.uuid, sa.uuid);
        let conflicts = a.conflicts().into_iter().filter(|c| c.note_uuid == sa.uuid);
        assert_eq!(conflicts.count(), 1, "exactly one conflict recorded");
        // resolving "keep theirs" adopts the peer's ciphertext verbatim
        let cid = a
            .conflicts()
            .into_iter()
            .find(|c| c.note_uuid == sa.uuid)
            .unwrap()
            .id;
        a.resolve_conflict_keep_theirs(&cid).unwrap();
        let raw = std::fs::read_to_string(ga.0.join("s.md")).unwrap();
        assert!(crate::frontmatter::is_encrypted(&raw));
        assert!(a.conflicts().is_empty());
    }

    #[test]
    fn scan_indexes_foreign_files() {
        let dir = tmpdir();
        let dev = DeviceIdentity::generate("d").unwrap();
        std::fs::write(dir.join("foreign.md"), "# Foreign").unwrap();
        std::fs::create_dir_all(dir.join("deep")).unwrap();
        std::fs::write(dir.join("deep/nested.md"), "nested").unwrap();
        let mut v = Vault::open(&dir, dev).unwrap();
        assert_eq!(v.live_notes().len(), 2);
        // frontmatter id was added to the files
        let c = std::fs::read_to_string(dir.join("foreign.md")).unwrap();
        assert!(c.contains("spidernotes-id:"));
        // removing a file tombstones it
        std::fs::remove_file(dir.join("foreign.md")).unwrap();
        v.scan_and_repair().unwrap();
        let gone = v
            .notes()
            .into_iter()
            .find(|n| n.path == "foreign.md")
            .unwrap();
        assert!(gone.deleted);
    }

    #[test]
    fn apply_update_writes_file() {
        let (mut v, g) = mk_vault();
        let u = NoteUpdate {
            uuid: Uuid::new_v4(),
            path: "from-peer.md".into(),
            // a real peer's HLC carries its 16-hex short device id
            hlc: Hlc::from_parts(123, 0, "a1b2c3d4e5f60718".into()),
            hash: Some("h".into()),
            deleted: false,
            content: Some("# From peer".into()),
            assets: None,
            base_hash: None,
            forced: false,
            crdt: None,
        };
        assert!(v.apply_update(&u, "peer").unwrap());
        let content = std::fs::read_to_string(g.0.join("from-peer.md")).unwrap();
        assert!(content.contains("# From peer"));
    }

    #[test]
    fn search_finds_text() {
        let (mut v, _) = mk_vault();
        v.write("a.md", "apple pie").unwrap();
        v.write("b.md", "banana").unwrap();
        let r = v.search("apple");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path, "a.md");
    }

    #[test]
    fn create_and_list_folders() {
        let (mut v, g) = mk_vault();
        v.create_folder("a/b").unwrap();
        v.create_folder("c").unwrap();
        assert_eq!(
            v.list_folders(),
            vec!["a".to_string(), "a/b".to_string(), "c".to_string()]
        );
        assert!(g.0.join("a/b").is_dir());
        // bad names are rejected
        assert!(v.create_folder("").is_err());
        assert!(v.create_folder("/").is_err());
        assert!(v.create_folder("a/../b").is_err());
        assert!(v.create_folder("a//b").is_err());
        assert!(v.create_folder(".spidernotes").is_err());
        assert!(v.create_folder("a/.spidernotes").is_err());
        // dot-prefixed names are rejected anywhere in the path
        assert!(v.create_folder(".secret").is_err());
        assert!(v.create_folder("a/.inner").is_err());
        assert!(v.write(".hidden.md", "H").is_err());
        assert!(v.write("a/.hidden.md", "H").is_err());
    }

    #[test]
    fn hidden_notes_are_listed_out_but_still_work() {
        let (mut v, g) = mk_vault();
        // dot files/folders that EXIST (created before the rule or placed
        // there by hand) are still indexed and synced, just hidden
        std::fs::write(g.0.join(".draft.md"), "draft body text\n").unwrap();
        std::fs::create_dir_all(g.0.join(".archive")).unwrap();
        std::fs::write(g.0.join(".archive/old.md"), "archived note\n").unwrap();
        v.scan_and_repair().unwrap();
        assert_eq!(v.live_notes().len(), 2);
        assert!(v.visible_notes().is_empty());
        assert!(v.search("archived").is_empty());
        assert!(!v
            .list_folders()
            .iter()
            .any(|f| f.split('/').any(|c| c.starts_with('.'))));
        // creating hidden entries is rejected
        assert!(v.write(".new.md", "x").is_err());
        assert!(v.write("vis/.inner.md", "x").is_err());
        let t = v.write("t.md", "t").unwrap();
        assert!(v.rename(&t.uuid, ".archive/t.md", None).is_err());
        assert!(v.rename_folder("vis", ".archive2").is_err());
        // an existing hidden note can still be saved (autosave) ...
        let u = v.find_by_path(".draft.md").unwrap().uuid;
        v.write(".draft.md", "draft body text v2\n").unwrap();
        assert_eq!(
            v.get(&u).unwrap().hash,
            crate::note::body_hash("draft body text v2\n")
        );
        // ... and renamed out of the hidden state
        v.rename(&u, "draft.md", None).unwrap();
        let vis = v.visible_notes();
        assert_eq!(vis.len(), 2); // draft.md + t.md
        assert!(v
            .visible_notes()
            .iter()
            .any(|s| s.path == "t.md"));
    }

    #[test]
    fn rename_folder_moves_notes_and_bumps_hlc() {
        let (mut v, g) = mk_vault();
        let s = v.write("work/a.md", "A").unwrap();
        let t = v.write("work/sub/b.md", "B").unwrap();
        let n = v.rename_folder("work", "office").unwrap();
        assert_eq!(n, 2);
        assert_eq!(v.get(&s.uuid).unwrap().path, "office/a.md");
        assert_eq!(v.get(&t.uuid).unwrap().path, "office/sub/b.md");
        assert!(v.get(&s.uuid).unwrap().hlc > s.hlc, "moved note must enter sync deltas");
        assert!(g.0.join("office/a.md").exists());
        assert!(!g.0.join("work").exists());
    }

    #[test]
    fn rename_folder_moves_tombstones_too() {
        let (mut v, g) = mk_vault();
        let s = v.write("old/a.md", "A").unwrap();
        v.write("old/b.md", "B").unwrap();
        v.delete(&s.uuid).unwrap();
        // the folder survives (b.md inside) and its tombstone moves with it
        v.rename_folder("old", "new").unwrap();
        let ts = v.get(&s.uuid).unwrap();
        assert!(ts.deleted);
        assert_eq!(ts.path, "new/a.md");
        assert!(g.0.join("new/b.md").exists());
        assert!(!g.0.join("old").exists());
    }

    #[test]
    fn delete_folder_removes_all_notes() {
        let (mut v, g) = mk_vault();
        let a = v.write("f/a.md", "A").unwrap();
        let b = v.write("f/nest/b.md", "B").unwrap();
        v.write("root.md", "R").unwrap();
        let deleted = v.delete_folder("f").unwrap();
        assert_eq!(deleted.len(), 2);
        assert!(v.get(&a.uuid).unwrap().deleted);
        assert!(v.get(&b.uuid).unwrap().deleted);
        assert!(!g.0.join("f").exists());
        assert!(g.0.join("root.md").exists());
    }

    #[test]
    fn moving_or_deleting_last_note_keeps_empty_dir() {
        let (mut v, g) = mk_vault();
        let s = v.write("dir/a.md", "A").unwrap();
        v.rename(&s.uuid, "top.md", None).unwrap();
        assert!(g.0.join("dir").exists(), "empty folder must stay after a move");
        let t = v.write("dir2/b.md", "B").unwrap();
        v.delete(&t.uuid).unwrap();
        assert!(g.0.join("dir2").exists(), "empty folder must stay after a delete");
    }

    #[test]
    fn remote_move_removes_old_file() {
        // A moves a note into a folder; B applies the update. The old file
        // must vanish on B and a rescan must NOT resurrect it at the old path
        // (frontmatter id would otherwise re-index it with a fresh HLC).
        let (mut a, _ga) = mk_vault();
        let s = a.write("x.md", "v1").unwrap();
        let (mut b, _gb) = mk_vault();
        b.apply_update(&s.to_update(Some("v1".into())), "a").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let m = a.rename(&s.uuid, "dir/x.md", None).unwrap();
        b.apply_update(&m.to_update(Some("v1".into())), "a").unwrap();
        assert_eq!(b.get(&s.uuid).unwrap().path, "dir/x.md");
        let dir_b = b.root();
        assert!(!dir_b.join("x.md").exists(), "old file must be removed");
        assert!(dir_b.join("dir/x.md").exists());
        b.scan_and_repair().unwrap();
        assert_eq!(
            b.get(&s.uuid).unwrap().path,
            "dir/x.md",
            "rescan must not resurrect the old path"
        );
    }

    /// A "share" between two vaults: `a` sends the note at `path` to `b`
    /// (the way a sync would: a remembers the sent version as the merge
    /// base, b adopts it verbatim and stores it as its base too).
    fn share(a: &mut Vault, b: &mut Vault, path: &str) -> (Uuid, String) {
        let s = a
            .live_notes()
            .into_iter()
            .find(|n| n.path == path)
            .unwrap();
        let content = std::fs::read_to_string(a.root().join(path)).unwrap();
        a.set_base(&s.uuid, &content).unwrap();
        assert!(b.apply_update(&s.to_update(Some(content.clone())), "a").unwrap());
        (s.uuid, content)
    }

    #[test]
    fn disjoint_remote_edits_auto_merge() {
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "l1\nl2\nl3\nl4").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        // both edit disjoint lines (B later -> B's version is newer)
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "L1\nl2\nl3\nl4").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "l1\nl2\nl3\nL4").unwrap();

        // A receives B's newer version: both diverged from the base ->
        // disjoint edits are combined, nothing is dropped
        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(a
            .apply_update(&sb.to_update(Some(theirs.clone())), "b")
            .unwrap());
        let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(merged.contains("L1") && merged.contains("L4"), "{merged}");
        assert!(a.conflicts().is_empty());

        // B receives A's merged version and converges to the same content
        let sa = a.get(&s.uuid).unwrap();
        assert!(b
            .apply_update(&sa.to_update(Some(merged.clone())), "a")
            .unwrap());
        let merged_b = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(
            merged_b.contains("L1") && merged_b.contains("L4"),
            "{merged_b}"
        );
        assert_eq!(s.uuid, b.get(&s.uuid).unwrap().uuid);
    }

    #[test]
    fn stale_remote_version_with_disjoint_edit_is_merged_not_dropped() {
        let (mut a, ga) = mk_vault();
        a.write("n.md", "l1\nl2\nl3").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        // B edits line 3; A edits line 1 LATER (A's version is newer)
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "l1\nl2\nL3b").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "L1a\nl2\nl3").unwrap();

        // A receives B's OLDER version: it loses LWW, but its disjoint edit
        // must be merged in, not silently dropped
        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
        let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(merged.contains("L1a") && merged.contains("L3b"), "{merged}");
        assert!(a.conflicts().is_empty());
    }

    #[test]
    fn overlapping_edits_conflict_without_silent_loss() {
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "a\nb\nc").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        // both rewrite the same line differently (B later -> B is newer)
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "a\nB1\nc").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "a\nB2\nc").unwrap();

        // A receives B's overlapping version: OURS stays live, THEIRS is kept
        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(!a
            .apply_update(&sb.to_update(Some(theirs.clone())), "b")
            .unwrap());
        let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(ours.contains("B1"), "local version must stay live");
        let cs = a.conflicts();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].note_uuid, s.uuid);
        assert_eq!(cs[0].peer_name, "b");
        assert!(a.conflict_content(&cs[0].id).unwrap().contains("B2"));

        // re-syncing the same version does not stack duplicates
        assert!(!a
            .apply_update(&sb.to_update(Some(theirs.clone())), "b")
            .unwrap());
        assert_eq!(a.conflicts().len(), 1);

        // "keep ours": the note is unchanged, and the rejected version does
        // not come back as a new conflict on the next sync
        a.resolve_conflict_keep_ours(&cs[0].id).unwrap();
        assert!(a.conflicts().is_empty());
        assert!(!a
            .apply_update(&sb.to_update(Some(theirs)), "b")
            .unwrap());
        assert!(
            a.conflicts().is_empty(),
            "a rejected version must not come back"
        );
        assert!(std::fs::read_to_string(ga.0.join("n.md"))
            .unwrap()
            .contains("B1"));
    }

    #[test]
    fn unverified_base_never_silently_lwws() {
        // Regression for the v0.5.0 LWW gap: an older version of the app did
        // not advance the SENDER's merge base, so after A's version was
        // adopted by B, A's base (V0) lags behind B's base (A's edit V1).
        // In that state B edits the SAME line A edited: B's base equals A's
        // CURRENT CONTENT, so B's version is a VERIFIED descendant (B started
        // from exactly what A holds now — A's edit is inside the base, and
        // B's change deliberately supersedes it): A adopts it. That is not a
        // silent LWW — A has nothing unique to lose. (True concurrency — A
        // also editing after the desync — still conflicts: see
        // `unverified_base_with_local_edit_still_conflicts`.)
        let (mut a, ga) = mk_vault();
        let _s = a.write("n.md", "l1\nl2\nl3").unwrap();
        let (mut b, gb) = mk_vault();
        let (uuid, _v0_file) = share(&mut a, &mut b, "n.md");

        // A edits line 2; B adopts A's version (B's base becomes V1), while
        // A's base stays V0 — the state an older app version leaves behind.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sa = a.write("n.md", "l1\nA2\nl3").unwrap();
        let a_file = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(b.apply_update(&sa.to_update(Some(a_file)), "a").unwrap());
        let ha = a.get(&uuid).unwrap().base_hash.clone();
        let hb = b.get(&uuid).unwrap().base_hash.clone();
        assert_ne!(ha, hb, "precondition: the bases must disagree");

        // B edits the SAME line (differently) on top of A's version.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "l1\nB2\nl3").unwrap();

        // A receives B's version: B's base (V1) IS A's current content ->
        // verified descendant, adopted (A's content is B's base: A has no
        // unique edit since the shared version).
        let theirs_b = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(a.apply_update(&sb.to_update(Some(theirs_b)), "b").unwrap());
        assert!(
            std::fs::read_to_string(ga.0.join("n.md"))
                .unwrap()
                .contains("B2"),
            "B's verified descendant must be adopted"
        );
        assert!(a.conflicts().is_empty(), "nothing unique to lose: no conflict");

        // B receives A's version — after the adoption above it is the SAME
        // version B already holds (same content, same HLC): nothing to
        // decide, no conflict, both sides converged.
        let sa2 = a.get(&uuid).unwrap();
        let theirs_a = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(!b.apply_update(&sa2.to_update(Some(theirs_a)), "a").unwrap());
        assert!(
            std::fs::read_to_string(gb.0.join("n.md"))
                .unwrap()
                .contains("B2"),
            "B's version must stay live"
        );
        assert!(b.conflicts().is_empty(), "identical versions need no decision");
    }

    #[test]
    fn unverified_base_with_local_edit_still_conflicts() {
        // The true v0.5.0 gap, and the case the refinement above must NOT
        // relax: A's base lags AND A edited AFTER the desync. Then the
        // peer's base is neither A's base nor A's content — the common
        // ancestor is genuinely unverified, both sides edited the same
        // line concurrently: always ask, never silently pick a winner.
        let (mut a, ga) = mk_vault();
        let _s = a.write("n.md", "l1\nl2\nl3").unwrap();
        let (mut b, gb) = mk_vault();
        let (uuid, _v0) = share(&mut a, &mut b, "n.md");

        // A edits line 2; B adopts (B's base -> A's edit), A's base stays V0.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sa = a.write("n.md", "l1\nA2\nl3").unwrap();
        let a_file = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(b.apply_update(&sa.to_update(Some(a_file)), "a").unwrap());

        // TRUE concurrency: A and B now edit the SAME line, both on top of
        // A's edit.
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "l1\nA2x\nl3").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "l1\nB2\nl3").unwrap();

        // A: B's base (A2) is neither A's stale base (V0) nor A's content
        // (A2x) -> unverified -> conflict, ours stays live.
        let theirs_b = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(!a.apply_update(&sb.to_update(Some(theirs_b)), "b").unwrap());
        assert!(
            std::fs::read_to_string(ga.0.join("n.md"))
                .unwrap()
                .contains("A2x"),
            "A's version must stay live"
        );
        let ca = a.conflicts();
        assert_eq!(ca.len(), 1, "concurrent same-line edits must conflict");
        assert!(a.conflict_content(&ca[0].id).unwrap().contains("B2"));

        // B receives A's concurrent version: symmetric — conflict, ours stays live.
        let sa2 = a.get(&uuid).unwrap();
        let theirs_a = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(!b.apply_update(&sa2.to_update(Some(theirs_a)), "a").unwrap());
        assert!(
            std::fs::read_to_string(gb.0.join("n.md"))
                .unwrap()
                .contains("B2"),
            "B's version must stay live"
        );
        let cb = b.conflicts();
        assert_eq!(cb.len(), 1, "both sides must be asked");
        assert_eq!(cb[0].note_uuid, uuid);
        assert!(b.conflict_content(&cb[0].id).unwrap().contains("A2x"));
    }

    #[test]
    fn reconcile_bases_heals_stale_base_and_restores_auto_merge() {
        let (mut a, ga) = mk_vault();
        a.write("n.md", "l1\nl2\nl3\nl4").unwrap();
        let (mut b, gb) = mk_vault();
        let (uuid, _v0_file) = share(&mut a, &mut b, "n.md");

        // Simulate the old-binary desync: A's base points at an older version
        // than the one both sides actually hold (content is still identical).
        a.set_base(&uuid, "an older version").unwrap();
        let (ha, hb) = (a.notes(), b.notes());
        assert_ne!(
            ha.iter().find(|x| x.uuid == uuid).unwrap().base_hash,
            hb.iter().find(|x| x.uuid == uuid).unwrap().base_hash,
            "precondition: the bases must disagree"
        );

        // Byte-identical content IS the newest shared version: reconcile
        // advances the stale base.
        a.reconcile_bases(&hb);
        let (ha2, _hb2) = (a.notes(), b.notes());
        assert_eq!(
            ha2.iter().find(|x| x.uuid == uuid).unwrap().base_hash,
            hb.iter().find(|x| x.uuid == uuid).unwrap().base_hash,
            "the stale base must be healed to the shared content"
        );

        // With the base verified again, disjoint edits auto-merge as before.
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "L1\nl2\nl3\nl4").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "l1\nl2\nl3\nL4").unwrap();
        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
        let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(merged.contains("L1") && merged.contains("L4"), "{merged}");
        assert!(
            a.conflicts().is_empty(),
            "healed base: disjoint edits must auto-merge, not conflict"
        );
        let _ = gb;
    }

    #[test]
    fn crlf_vault_disjoint_edits_auto_merge() {
        // Cross-platform: the shared note was rewritten with CRLF endings on
        // a Windows device (external edit, picked up by the scan). Both sides
        // then edit DISJOINT lines through the app (which stores LF): the
        // merge must combine them cleanly — line endings are not a divergence.
        let (mut a, ga) = mk_vault();
        a.write("n.md", "l1\nl2\nl3\nl4").unwrap();
        let (mut b, gb) = mk_vault();
        let (_uuid, v0) = share(&mut a, &mut b, "n.md");

        // both copies gain CRLF endings externally (the text is unchanged)
        let crlf = v0.replace('\n', "\r\n");
        std::fs::write(ga.0.join("n.md"), &crlf).unwrap();
        std::fs::write(gb.0.join("n.md"), &crlf).unwrap();
        a.scan_and_repair().unwrap();
        b.scan_and_repair().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "L1\nl2\nl3\nl4").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "l1\nl2\nl3\nL4").unwrap();

        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
        let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(merged.contains("L1") && merged.contains("L4"), "{merged}");
        assert!(!merged.contains('\r'), "the merged file must be LF");
        assert!(a.conflicts().is_empty(), "line endings must not cause a conflict");
        let _ = gb;
    }

    #[test]
    fn crlf_file_adopts_remote_edit_without_conflict() {
        // A's copy was rewritten CRLF externally (text unchanged, base still
        // the LF version). B edits through the app. A must adopt B's edit
        // cleanly — the CRLF copy is textually the shared base, not a
        // divergence.
        let (mut a, ga) = mk_vault();
        a.write("n.md", "l1\nl2\nl3").unwrap();
        let (mut b, _gb) = mk_vault();
        let (_uuid, v0) = share(&mut a, &mut b, "n.md");

        let crlf = v0.replace('\n', "\r\n");
        std::fs::write(ga.0.join("n.md"), &crlf).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "l1\nB2\nl3").unwrap();

        let theirs = std::fs::read_to_string(b.root().join("n.md")).unwrap();
        assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
        let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(ours.contains("B2"), "B's edit must be adopted");
        assert!(!ours.contains('\r'), "the adopted file must be LF");
        assert!(a.conflicts().is_empty(), "no conflict for a line-ending-only difference");
    }

    #[test]
    fn resolve_keep_theirs_adopts_peer_version() {
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "a\nb\nc").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "a\nB1\nc").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "a\nB2\nc").unwrap();
        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(!a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
        let cs = a.conflicts();
        assert_eq!(cs.len(), 1);

        // "keep theirs": the peer's version becomes the note, under a fresh
        // HLC that beats the peer's (so it propagates on the next sync)
        a.resolve_conflict_keep_theirs(&cs[0].id).unwrap();
        assert!(std::fs::read_to_string(ga.0.join("n.md"))
            .unwrap()
            .contains("B2"));
        assert!(a.conflicts().is_empty());
        assert!(a.get(&s.uuid).unwrap().hlc > sb.hlc);
    }

    #[test]
    fn resolve_keep_ours_pushes_verbatim_and_suppresses_resend() {
        // The mirror of keep-theirs: "keep ours" must (1) never let the
        // peer's rejected version come back — not re-conflicted, not folded
        // back in by a later loser-path merge — and (2) be pushed verbatim
        // (forced), so the peer adopts OUR version instead of a merge.
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "a\nb\nc").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        // same-line edit on both sides -> a conflict on A
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "a\nA1\nc").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "a\nB1\nc").unwrap();
        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(!a.apply_update(&sb.to_update(Some(theirs.clone())), "b").unwrap());
        assert_eq!(a.conflicts().len(), 1);

        // "keep ours": fresh HLC that beats the peer, forced flag, and the
        // base advanced to our content (the shared version from now on)
        a.resolve_conflict_keep_ours(&a.conflicts()[0].id).unwrap();
        assert!(a.conflicts().is_empty());
        assert!(a.is_forced(&s.uuid));
        assert!(a.get(&s.uuid).unwrap().hlc > sb.hlc, "the resolution must beat the peer");
        assert_eq!(
            a.get(&s.uuid).unwrap().base_hash.as_deref(),
            Some(
                body_hash(&std::fs::read_to_string(ga.0.join("n.md")).unwrap())
                    .as_str()
            ),
            "the base must become our resolved content"
        );

        // a later DISJOINT local edit, then the peer re-sends its rejected
        // version: dropped, not merged back, not re-asked
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "L0\nA1\nc").unwrap();
        assert!(!a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
        let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(ours.contains("A1") && ours.contains("L0"), "{ours}");
        assert!(!ours.contains("B1"), "the rejected edit must not be merged back");
        assert!(a.conflicts().is_empty(), "a suppressed version must not re-ask");

        // our forced version is adopted VERBATIM by a diverged peer: no merge
        let mut c = b.clone();
        let mut forced = a
            .notes()
            .into_iter()
            .find(|n| n.uuid == s.uuid)
            .unwrap()
            .to_update(Some(
                std::fs::read_to_string(ga.0.join("n.md")).unwrap(),
            ));
        forced.forced = true;
        assert!(c.apply_update(&forced, "a").unwrap());
        let cfile = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(cfile.contains("A1"), "the peer must adopt our version: {cfile}");
        assert!(!cfile.contains("B1"), "the peer's rejected edit must not survive a merge");
        assert!(c.conflicts().is_empty());

        // once the peer holds our exact version, the flag clears
        let peer_summary = c.get(&s.uuid).unwrap().clone();
        a.clear_forced_adopted(&[peer_summary]);
        assert!(!a.is_forced(&s.uuid));
    }

    #[test]
    fn forced_adopt_then_descendant_edit_merges_cleanly() {
        // After a forced "keep ours" adoption the peer's base is OUR content.
        // The peer's later edit (on top of it) must merge/adopt cleanly on
        // our side — not conflict.
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "a\nb\nc\nd").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "a\nA\nc\nd").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "a\nB\nc\nd").unwrap();
        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
        a.resolve_conflict_keep_ours(&a.conflicts()[0].id).unwrap();

        // B adopts the forced version ...
        let mut forced = a
            .notes()
            .into_iter()
            .find(|n| n.uuid == s.uuid)
            .unwrap()
            .to_update(Some(
                std::fs::read_to_string(ga.0.join("n.md")).unwrap(),
            ));
        forced.forced = true;
        assert!(b.apply_update(&forced, "a").unwrap());
        assert!(b.conflicts().is_empty());
        // ... then edits a DIFFERENT line on top of it
        std::thread::sleep(std::time::Duration::from_millis(20));
        let s2 = b.write("n.md", "a\nA\nc\nD4").unwrap();
        let theirs2 = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(a.apply_update(&s2.to_update(Some(theirs2)), "b").unwrap());
        assert!(a.conflicts().is_empty(), "a descendant of our content is verified, not a conflict");
        let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(ours.contains("A") && ours.contains("D4"), "{ours}");
    }

    #[test]
    fn peer_base_equal_to_our_content_verifies_their_version() {
        // A's base sidecar lags (the state an older build leaves), but A's
        // CONTENT equals the peer's base: the peer's version is a proven
        // descendant of ours — adopt it, do not conflict.
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "a\nb\nc\nd").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");
        let v0_file = std::fs::read_to_string(ga.0.join("n.md")).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(20));
        let sa = a.write("n.md", "a\nA\nc\nd").unwrap();
        let theirs_a = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        // B adopts A's edit (B's base becomes A's edit) ...
        assert!(b.apply_update(&sa.to_update(Some(theirs_a)), "a").unwrap());
        // ... and A's base is rewound to the old state
        a.set_base(&s.uuid, &v0_file).unwrap();

        // B edits a DIFFERENT line on top of A's edit
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "a\nA\nc\nD4").unwrap();
        let theirs_b = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(a.apply_update(&sb.to_update(Some(theirs_b)), "b").unwrap());
        assert!(
            a.conflicts().is_empty(),
            "their base IS our content: a verified descendant"
        );
        let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(ours.contains("A") && ours.contains("D4"), "{ours}");
    }

    #[test]
    fn identical_remote_edit_is_not_a_conflict() {
        let (mut a, ga) = mk_vault();
        let _s = a.write("n.md", "a\nb\nc").unwrap();
        let (mut b, _gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        // both sides make the EXACT same edit -> identical hunks, no conflict
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "a\nB\nc").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "a\nB\nc").unwrap();
        let theirs = std::fs::read_to_string(_gb.0.join("n.md")).unwrap();
        assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
        assert!(a.conflicts().is_empty());
        assert!(std::fs::read_to_string(ga.0.join("n.md")).unwrap().contains("a\nB\nc"));
    }

    #[test]
    fn asset_report_and_guarded_delete() {
        let (mut v, g) = mk_vault();
        v.write("n.md", "# n\n![p](assets/p.png)\n").unwrap();
        std::fs::create_dir_all(g.0.join("assets")).unwrap();
        std::fs::write(g.0.join("assets/p.png"), b"12345").unwrap();
        std::fs::write(g.0.join("assets/old.png"), b"12").unwrap();
        // an encrypted note whose plaintext references ONLY the orphan
        let (file, _key) =
            crate::crypto::create("# s\n![old](assets/old.png)\n", "s", "pw").unwrap();
        v.write("s.md", &file).unwrap();

        // locked: the orphan is listed, the encrypted note is unchecked
        let r = v.asset_report(&[]);
        assert_eq!(r.files.len(), 2);
        assert_eq!(r.encrypted_unchecked, 1);
        assert_eq!(r.orphans, vec!["assets/old.png".to_string()]);
        assert_eq!(r.orphan_bytes, 2);

        // unlocked: its reference counts, nothing left orphaned
        let su = v.find_by_path("s.md").unwrap().uuid;
        let (plain, _key) =
            crate::crypto::unlock(&v.read(&su).unwrap().content, "pw").unwrap();
        let r2 = v.asset_report(&[(su, plain)]);
        assert_eq!(r2.encrypted_unchecked, 0);
        assert!(r2.orphans.is_empty());

        // deletion frees bytes and is guarded to assets/
        assert_eq!(v.delete_assets(&["assets/old.png".to_string()]).unwrap(), 2);
        assert!(!g.0.join("assets/old.png").exists());
        assert!(v.delete_assets(&["n.md".to_string()]).is_err());
        assert!(v.delete_assets(&["assets/../n.md".to_string()]).is_err());
        assert!(g.0.join("n.md").exists());
    }

    #[test]
    fn assets_dir_is_migrated_to_hidden_on_open() {
        let dir = tmpdir();
        let dev = DeviceIdentity::generate("test-device").unwrap();
        // the PRE-migration state: a visible assets/ dir, notes that
        // reference it (both `assets/` and `./assets/` spellings) and an
        // encrypted note whose ciphertext keeps the legacy reference
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/pic.png"), b"12345").unwrap();
        std::fs::write(dir.join("assets/deep.mp4"), b"1234567890").unwrap();
        let id = Uuid::new_v4();
        std::fs::write(
            dir.join("n.md"),
            format!("---\nspidernotes-id: {id}\n---\n\n# n\n![p](assets/pic.png)\n![d](./assets/deep.mp4)\n"),
        )
        .unwrap();
        let (file, _key) =
            crate::crypto::create("# s\n![p](assets/pic.png)\n", "s", "pw").unwrap();
        std::fs::write(dir.join("s.md"), &file).unwrap();

        let v = Vault::open(&dir, dev.clone()).unwrap();
        // the dir moved and the plaintext references were rewritten
        assert!(dir.join(".assets/pic.png").exists());
        assert!(dir.join(".assets/deep.mp4").exists());
        assert!(!dir.join("assets").exists());
        let content = std::fs::read_to_string(dir.join("n.md")).unwrap();
        assert!(content.contains("![p](.assets/pic.png)"));
        assert!(content.contains("![d](./.assets/deep.mp4)"));
        // the encrypted note is untouched (ciphertext is never rewritten)
        let raw_s = std::fs::read_to_string(dir.join("s.md")).unwrap();
        assert!(!raw_s.contains(".assets/"));
        // the rewritten note's index hash matches the new content
        assert_eq!(v.get(&id).unwrap().hash, crate::note::body_hash(&content));
        // the report sees the moved files; the LEGACY reference inside the
        // still-locked encrypted note counts as a use, so no orphans
        let r = v.asset_report(&[]);
        assert_eq!(r.files.len(), 2);
        assert_eq!(r.encrypted_unchecked, 1);
        assert!(r.orphans.is_empty(), "legacy refs must count as uses: {:?}", r.orphans);
        // opening again is a no-op
        let v2 = Vault::open(&dir, dev).unwrap();
        assert_eq!(v2.asset_report(&[]).files.len(), 2);
        assert!(!dir.join("assets").exists());
    }

    #[test]
    fn migration_is_skipped_when_assets_holds_a_note() {
        let dir = tmpdir();
        let dev = DeviceIdentity::generate("test-device").unwrap();
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/pic.png"), b"12345").unwrap();
        // a markdown file in the assets dir is a real note: renaming the
        // dir under the scan-skipped .assets would tombstone it
        let id = Uuid::new_v4();
        std::fs::write(
            dir.join("assets/notes.md"),
            format!("---\nspidernotes-id: {id}\n---\n\n# in assets\n"),
        )
        .unwrap();
        let v = Vault::open(&dir, dev).unwrap();
        // the dir was NOT renamed ...
        assert!(dir.join("assets").exists());
        assert!(!dir.join(".assets").exists());
        // ... and the note is still indexed and live
        assert!(!v.get(&id).unwrap().deleted);
        // the scanner still covers the legacy dir
        assert_eq!(v.asset_report(&[]).files.len(), 1);
    }

    /// Golden rule: a diverged local version must never be silently destroyed.
    /// True if `needle` is still recoverable — in a live note file or in a
    /// stored conflict version.
    fn recoverable(v: &Vault, needle: &str) -> bool {
        for n in v.live_notes() {
            if let Ok(c) = std::fs::read_to_string(v.root().join(&n.path)) {
                if c.contains(needle) {
                    return true;
                }
            }
        }
        for c in v.conflicts() {
            if let Ok(ct) = v.conflict_content(&c.id) {
                if ct.contains(needle) {
                    return true;
                }
            }
        }
        false
    }

    #[test]
    fn peer_reverting_to_base_must_not_erase_our_divergent_edit() {
        // P0-1: base=v0. A diverges to v1. B edits then reverts (content back
        // to v0) and its save mints a NEWER HLC. A's divergent edit must
        // survive: the three-way result of (base, ours=v1, theirs==base) is ours.
        let (mut a, ga) = mk_vault();
        let _s = a.write("n.md", "a\nb\nc").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "a\nB1\nc").unwrap(); // A diverges
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "a\nb\nc").unwrap(); // B reverts to base, newer HLC

        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        let _applied = a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
        let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(
            ours.contains("B1"),
            "A's divergent edit was silently erased by B's revert to base: {ours:?}"
        );
    }

    #[test]
    fn rename_must_not_erase_concurrent_edit() {
        // P0-2: base=v0 at x.md. B edits x.md. A renames x.md -> y.md with a
        // NEWER HLC. A move cannot be three-way-merged with an edit, so when B
        // applies the rename B's concurrent edit must be preserved (conflict),
        // not silently destroyed.
        let (mut a, _ga) = mk_vault();
        let s = a.write("x.md", "a\nb\nc").unwrap();
        let (mut b, _gb) = mk_vault();
        share(&mut a, &mut b, "x.md");

        std::thread::sleep(std::time::Duration::from_millis(20));
        b.write("x.md", "a\nBedit\nc").unwrap(); // B edits (older HLC)
        std::thread::sleep(std::time::Duration::from_millis(20));
        let ra = a.rename(&s.uuid, "y.md", None).unwrap(); // A renames (newer HLC)

        let a_content = std::fs::read_to_string(a.root().join("y.md")).unwrap();
        let _applied = b.apply_update(&ra.to_update(Some(a_content)), "a").unwrap();
        assert!(
            recoverable(&b, "Bedit"),
            "B's concurrent edit was silently destroyed by A's newer rename"
        );
    }

    #[test]
    fn delete_must_not_erase_concurrent_edit() {
        // P0-3: base=v0. A edits (older HLC). B deletes (newer HLC). When A
        // applies B's newer delete, A's concurrent edit must be preserved
        // (delete-vs-edit keeps the edit), not silently destroyed.
        let (mut a, _ga) = mk_vault();
        let s = a.write("x.md", "a\nb\nc").unwrap();
        let (mut b, _gb) = mk_vault();
        share(&mut a, &mut b, "x.md");

        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("x.md", "a\nAedit\nc").unwrap(); // A edits (older HLC)
        std::thread::sleep(std::time::Duration::from_millis(20));
        let db = b.delete(&s.uuid).unwrap(); // B deletes (newer HLC)

        let _applied = a.apply_update(&db.to_update(None), "b").unwrap();
        assert!(
            recoverable(&a, "Aedit"),
            "A's concurrent edit was silently destroyed by B's newer delete"
        );
    }

    #[test]
    fn rename_onto_occupied_path_must_not_destroy_victim() {
        // P0-4: B has a live note at work/ideas.md (uuid B). A renames its own
        // note onto that path with a NEWER HLC. When B applies the rename, B's
        // existing note (the victim) must not be silently destroyed.
        let (mut a, _ga) = mk_vault();
        let sa = a.write("old.md", "A content").unwrap();
        let (mut b, _gb) = mk_vault();
        let _sb = b.write("work/ideas.md", "B content").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let ra = a.rename(&sa.uuid, "work/ideas.md", None).unwrap(); // newer HLC

        let a_content = std::fs::read_to_string(a.root().join("work/ideas.md")).unwrap();
        let _applied = b.apply_update(&ra.to_update(Some(a_content)), "a").unwrap();
        assert!(
            recoverable(&b, "B content"),
            "B's note at the destination path was silently destroyed by A's rename"
        );
    }

    #[test]
    fn no_base_diverged_versions_become_conflict_not_silent_loss() {
        // P1-2: a note shared WITHOUT a recorded base (pre-base sync, or a
        // manually copied file). Both devices diverge. When the newer diverged
        // version arrives, the older one must NOT be silently overwritten —
        // it becomes a conflict (both preserved).
        let (mut a, _ga) = mk_vault();
        let sa = a.write("n.md", "line1\nline2\nline3").unwrap();
        let (mut b, gb) = mk_vault();
        b.apply_update(&sa.to_update(Some("line1\nline2\nline3".into())), "a").unwrap();
        // simulate "no base" (e.g. pre-base sync): remove b's base sidecar
        let base_path = gb.0.join(".spidernotes").join("base").join(sa.uuid.to_string());
        let _ = std::fs::remove_file(&base_path);

        // both diverge on different lines; b's edit is newer
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "Aline1\nline2\nline3").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "line1\nline2\nBline3").unwrap();

        // a receives b's newer diverged version: no base -> conflict, not a
        // silent LWW overwrite of a's edit
        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        let _applied = a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
        assert!(
            recoverable(&a, "Aline1"),
            "a's diverged edit was silently lost (no base -> LWW overwrite)"
        );
    }

    #[test]
    fn mass_file_disappearance_is_held_for_confirmation() {
        // the vault's files vanish out-of-band (folder moved outside,
        // cloud client, antivirus, partial restore) — this is NOT the user
        // deleting 50 notes. No tombstone (which would destroy the local
        // CRDT copies and propagate the loss to every peer) until the user
        // confirms; the scan returns an explicit "mass disappearance"
        // signal instead of silently deleting.
        let (mut v, _g) = mk_vault();
        for i in 0..50 {
            v.write(&format!("n{i}.md"), &format!("note {i}")).unwrap();
        }
        for i in 0..50 {
            std::fs::remove_file(v.root().join(format!("n{i}.md"))).unwrap();
        }
        let report = v.scan_and_repair().unwrap();
        assert_eq!(
            report.mass_disappeared, 50,
            "the scan must signal the mass disappearance"
        );
        assert_eq!(
            v.notes().iter().filter(|s| !s.deleted).count(),
            50,
            "no tombstone before the user confirms"
        );
        // the confirmation tombstones exactly the missing notes
        assert_eq!(v.tombstone_missing_notes().unwrap(), 50);
        assert!(
            v.notes().iter().all(|s| s.deleted),
            "after confirmation the missing notes are tombstoned"
        );
    }

    #[test]
    fn few_missing_files_still_tombstone_as_before() {
        // boundary: below the threshold (<= 5 notes or <= 20% of live
        // notes) the legacy behavior is kept — a missing file is a deletion.
        let (mut v, _g) = mk_vault();
        for i in 0..20 {
            v.write(&format!("n{i}.md"), &format!("note {i}")).unwrap();
        }
        for i in 0..3 {
            std::fs::remove_file(v.root().join(format!("n{i}.md"))).unwrap();
        }
        let report = v.scan_and_repair().unwrap();
        assert_eq!(report.mass_disappeared, 0, "3 of 20 is below the mass threshold");
        assert_eq!(
            v.notes().iter().filter(|s| !s.deleted).count(),
            17,
            "below the threshold, missing files are tombstoned as before"
        );
    }

    #[test]
    fn local_delete_without_base_keeps_file_in_trash() {
        // a local delete of a note with no base used to remove_file with
        // no preservation. The file must land in .spidernotes/trash/<uuid>/
        // (30-day retention) instead of vanishing.
        let (mut v, _g) = mk_vault();
        let s = v.write("note.md", "keep me").unwrap();
        assert!(v.read_base(&s.uuid).is_none(), "precondition: no base");
        v.delete(&s.uuid).unwrap();
        assert!(!v.root().join("note.md").exists(), "the file is deleted from the vault");
        let trash = v.root().join(".spidernotes").join("trash").join(s.uuid.to_string());
        let entries: Vec<PathBuf> =
            std::fs::read_dir(&trash).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(entries.len(), 1, "the deleted file must land in the trash");
        assert!(
            std::fs::read_to_string(&entries[0]).unwrap().contains("keep me"),
            "the trash copy must hold the file content"
        );
    }

    #[test]
    fn remote_delete_without_base_keeps_file_in_trash() {
        // a peer's delete arriving for a note with no base (pre-base
        // sync / manually copied file) used to remove_file the local copy
        // with no preservation — the conflict store only kept DIVERGED
        // edits. The file must land in the trash.
        let (mut a, _ga) = mk_vault();
        let s = a.write("n.md", "line1\nline2").unwrap();
        let (mut b, gb) = mk_vault();
        let _ = b.apply_update(&s.to_update(Some("line1\nline2".into())), "a").unwrap();
        // simulate "no base" (e.g. pre-base sync): remove b's base sidecar
        let base_path = gb.0.join(".spidernotes").join("base").join(s.uuid.to_string());
        let _ = std::fs::remove_file(&base_path);

        let db = b.delete(&s.uuid).unwrap(); // B deletes (newer)
        let _applied = a.apply_update(&db.to_update(None), "b").unwrap();

        assert!(!a.root().join("n.md").exists(), "the file is deleted from the vault");
        let trash = a.root().join(".spidernotes").join("trash").join(s.uuid.to_string());
        let entries: Vec<PathBuf> =
            std::fs::read_dir(&trash).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(entries.len(), 1, "the remotely deleted file must land in the trash");
        assert!(
            std::fs::read_to_string(&entries[0]).unwrap().contains("line1"),
            "the trash copy must hold the file content"
        );
    }

    #[test]
    fn crash_between_doc_save_and_file_write_keeps_the_merge() {
        // A applies B's disjoint edit. The merged CRDT doc is persisted
        // (save_crdt) and the process dies before the markdown file is
        // written. Reopening must roll the file FORWARD from the doc (the
        // intent journal) — the old behavior realigned the doc to the file,
        // rolling the merge back as fresh local ops that then propagated
        // the rollback to the peer.
        let (mut a, ga) = mk_vault();
        let _s = a.write("n.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10").unwrap();
        let (mut b, _gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        // one sync round: exchange the full CRDT states so both devices
        // hold the SAME history (the real sync loop does this — the
        // identical-content canonical adoption unifies the bootstraps)
        let sa = a.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
        let ca = std::fs::read_to_string(a.root().join("n.md")).unwrap();
        let mut ua = sa.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&sa.uuid);
        let _ = b.apply_update(&ua, "a").unwrap();
        let sb = b.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
        let cb = std::fs::read_to_string(b.root().join("n.md")).unwrap();
        let mut ub = sb.to_update(Some(cb));
        ub.crdt = b.crdt_full_state(&sb.uuid);
        let _ = a.apply_update(&ub, "b").unwrap();

        // both sides edit disjoint lines offline
        a.write("n.md", "l1\nl2\nA3\nl4\nl5\nl6\nl7\nl8\nl9\nl10").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        b.write("n.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nB9\nl10").unwrap();

        // A applies B's edit: the merge happens (Merged branch), the doc is
        // saved, then a crash before the file write (the update carries the
        // full CRDT state, as the real sync loop does)
        let sb = b.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
        let theirs = std::fs::read_to_string(b.root().join("n.md")).unwrap();
        let mut update = sb.to_update(Some(theirs));
        update.crdt = b.crdt_full_state(&sb.uuid);
        a.crdt_fault_after_doc_save = true;
        let res = a.apply_update(&update, "b");
        a.crdt_fault_after_doc_save = false;
        assert!(res.is_err(), "the injected crash must fire");
        assert!(
            !std::fs::read_to_string(a.root().join("n.md")).unwrap().contains("B9"),
            "precondition: the file was not written before the crash"
        );

        // reopen, then sync: the intent journal rolls the file forward
        // from the doc, and the merge reaches the peer
        let mut a =
            Vault::open(&ga.0, DeviceIdentity::generate("test-device").unwrap()).unwrap();
        let sb = b.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
        let theirs = std::fs::read_to_string(b.root().join("n.md")).unwrap();
        let mut update = sb.to_update(Some(theirs));
        update.crdt = b.crdt_full_state(&sb.uuid);
        let _ = a.apply_update(&update, "b").unwrap();

        let file = std::fs::read_to_string(a.root().join("n.md")).unwrap();
        assert!(
            file.contains("B9"),
            "B's edit must survive the crash (intent roll-forward): {file}"
        );
        assert!(
            file.contains("A3"),
            "A's edit must survive the crash (intent roll-forward): {file}"
        );
        assert!(
            file.contains("l1") && file.contains("l10"),
            "the rest of the content must be intact: {file}"
        );

        // and the peer holds the same merged content (no rollback ops)
        let sa = a.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
        let ca = std::fs::read_to_string(a.root().join("n.md")).unwrap();
        let mut update = sa.to_update(Some(ca));
        update.crdt = a.crdt_full_state(&sa.uuid);
        let _ = b.apply_update(&update, "a").unwrap();
        let fb = std::fs::read_to_string(b.root().join("n.md")).unwrap();
        assert_eq!(file, fb, "both sides must hold the merged content");
        assert!(a.conflicts().is_empty() && b.conflicts().is_empty());
    }

    #[test]
    fn truncated_seed_does_not_merge_cleanly_with_duplicated_tail() {
        // A's seed file is truncated (a crash mid-write / corruption).
        // Both devices edit the same line that lives in the truncated tail.
        // The merge must NOT run against the truncated seed — against it,
        // both sides "insert" the whole tail at the same position, the
        // three-way calls that clean, and the result carries the tail twice
        // (A6 and B6 side by side). The seed's hash mismatch means "no
        // verified base" = conflict (or the legacy sidecar decides), never
        // a fake clean merge.
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8").unwrap();
        let (mut b, _gb) = mk_vault();
        // B adopts A's history (unknown-note adoption — shared history)
        let mut ua = s.to_update(Some(std::fs::read_to_string(ga.0.join("n.md")).unwrap()));
        ua.crdt = a.crdt_full_state(&s.uuid);
        let _ = b.apply_update(&ua, "a").unwrap();
        // A keeps the legacy base sidecar (intact) for the fallback path
        a.set_base(&s.uuid, &std::fs::read_to_string(ga.0.join("n.md")).unwrap())
            .unwrap();

        // truncate A's seed file: everything from l5 on vanishes from the
        // base
        let seed = ga.0.join(".spidernotes").join("crdt").join(format!("{}.seed", s.uuid));
        let c = std::fs::read_to_string(&seed).unwrap();
        // cut at the end of the l4 line (no trailing newline): the truncated
        // base is a clean prefix, so both sides' tail edits look like
        // same-position inserts against it
        let cut = c.find("l5\n").expect("seed must contain l5") - 1;
        std::fs::write(&seed, &c[..cut]).unwrap();

        // both devices edit the same line in the truncated tail
        a.write("n.md", "l1\nl2\nl3\nl4\nl5\nA6\nl7\nl8").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        b.write("n.md", "l1\nl2\nl3\nl4\nl5\nB6\nl7\nl8").unwrap();

        // sync, both directions (with the CRDT state, as the real loop does)
        let sa = a.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
        let ca = std::fs::read_to_string(a.root().join("n.md")).unwrap();
        let mut ua = sa.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&sa.uuid);
        let sb = b.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
        let cb = std::fs::read_to_string(b.root().join("n.md")).unwrap();
        let mut ub = sb.to_update(Some(cb));
        ub.crdt = b.crdt_full_state(&sb.uuid);
        let _ = b.apply_update(&ua, "a").unwrap();
        let _ = a.apply_update(&ub, "b").unwrap();

        // no duplicated tail: A6 and B6 must not coexist in either file
        for (v, tag) in [(&a, "a"), (&b, "b")] {
            let c = std::fs::read_to_string(v.root().join("n.md")).unwrap();
            assert!(
                !(c.contains("A6") && c.contains("B6")),
                "{tag}: the truncated seed produced a fake clean merge with a duplicated tail: {c}"
            );
        }
        // the acceptable outcome is a conflict (the base cannot be verified)
        assert!(
            !a.conflicts().is_empty() || !b.conflicts().is_empty(),
            "a conflict must be recorded when the base cannot be verified"
        );
    }

    #[test]
    #[ignore = "benchmark: 3000-note first sync (run with --ignored --nocapture)"]
    fn bench_first_sync_3000_notes() {
        // the pre-0.5.4 manifest (JSON of ALL notes) was reloaded and
        // re-saved — 2 fsyncs per save — on EVERY note of a sync
        // (save_crdt, write_seed, record_shared, load_or_bootstrap_crdt):
        // O(N^2) manifest IO for the first sync of a big vault. This
        // benchmark measures the first sync (device B receives all N of
        // A's notes): wall time + fsync count. Run:
        //   cargo test -p spidernotes-core --release -- --ignored --nocapture
        const N: usize = 3000;
        let (mut a, _env_a) = mk_vault();
        for i in 0..N {
            a.write(&format!("n{i:04}.md"), &format!("line1\nline{i}\nline3"))
                .unwrap();
        }
        let (mut b, _env_b) = mk_vault();
        let updates: Vec<_> = a
            .live_notes()
            .into_iter()
            .map(|s| {
                let content = std::fs::read_to_string(a.root().join(&s.path)).unwrap();
                let mut u = s.to_update(Some(content));
                u.crdt = a.crdt_full_state(&s.uuid);
                u
            })
            .collect();

        crate::fsutil::test_reset_fsync_count();
        let start = std::time::Instant::now();
        for u in &updates {
            b.apply_update(u, "a").unwrap();
        }
        let elapsed = start.elapsed();
        let fsyncs = crate::fsutil::test_fsync_count();
        eprintln!("BENCH N={N} first-sync: time={elapsed:?} fsyncs={fsyncs}");
        assert_eq!(b.live_notes().len(), N, "all notes must arrive");
    }

    #[test]
    fn scan_refreshes_hash_of_externally_modified_file() {
        // P1-8: a note edited OUTSIDE the app (another editor / cloud sync)
        // must be detected by scan_and_repair: its hash must be refreshed so
        // the edit is pushed to peers instead of being silently lost.
        let (mut v, g) = mk_vault();
        let s = v.write("n.md", "original content").unwrap();
        let hash_before = s.hash.clone();
        // externally modify the file
        std::fs::write(g.0.join("n.md"), "externally modified content").unwrap();
        v.scan_and_repair().unwrap();
        let s2 = v.get(&s.uuid).unwrap();
        assert_ne!(
            s2.hash, hash_before,
            "scan must refresh the hash of an externally modified live note"
        );
    }

    #[test]
    fn overwrite_snapshots_previous_version_and_restores_it() {
        // P1-5: when a note is overwritten by a local save, the previous
        // version is kept as a local snapshot and restore_previous brings it
        // back (the safety net for "I pasted over the whole note").
        let (mut v, _g) = mk_vault();
        let s1 = v.write("n.md", "version one").unwrap();
        let s2 = v.write("n.md", "version two").unwrap();
        assert_eq!(s1.uuid, s2.uuid);
        let restored = v
            .restore_previous(&s2.uuid)
            .unwrap()
            .expect("a snapshot of the replaced version must exist");
        assert_eq!(
            restored.hash, s1.hash,
            "restore must bring back exactly the previous version"
        );
        let n = v.read(&s2.uuid).unwrap();
        assert!(
            n.content.contains("version one"),
            "restored content must be the previous one"
        );
    }

    #[test]
    fn new_note_has_nothing_to_restore() {
        let (mut v, _g) = mk_vault();
        let s = v.write("n.md", "first and only version").unwrap();
        assert!(
            v.restore_previous(&s.uuid)
                .unwrap()
                .is_none(),
            "a note that was never overwritten has no previous version"
        );
    }

    #[test]
    fn remote_adopt_snapshots_replaced_version() {
        // P1-5: a peer's version replacing our copy (adopt) must also leave
        // the replaced version restorable.
        let (mut a, _ga) = mk_vault();
        let s = a.write("n.md", "shared base version").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "peer's new version").unwrap();
        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        // A is still on the shared base -> it adopts B's version
        a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
        assert_ne!(
            a.get(&s.uuid).unwrap().hash, s.hash,
            "adopt must actually replace the content"
        );
        let restored = a
            .restore_previous(&s.uuid)
            .unwrap()
            .expect("adopt must snapshot the version it replaced");
        assert_eq!(restored.hash, s.hash);
    }

    #[test]
    fn merged_result_snapshots_pre_merge_version() {
        // P1-5: a clean three-way merge replaces our pre-merge version —
        // that version must be restorable.
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "l1\nl2\nl3").unwrap();
        let (mut b, gb) = mk_vault();
        share(&mut a, &mut b, "n.md");

        std::thread::sleep(std::time::Duration::from_millis(20));
        let sa2 = a.write("n.md", "A1\nl2\nl3").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let sb = b.write("n.md", "l1\nl2\nB3").unwrap();

        let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
        let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(merged.contains("A1") && merged.contains("B3"), "{merged}");
        let restored = a
            .restore_previous(&s.uuid)
            .unwrap()
            .expect("the merge must snapshot our pre-merge version");
        assert_eq!(restored.hash, sa2.hash);
    }

    #[test]
    fn reappeared_file_does_not_resurrect_deleted_note() {
        // P1-11: a deleted note's file reappears on disk (stale cloud copy,
        // backup restore, manual re-copy). Auto-resurrecting it with a fresh
        // (newest) HLC would override the delete and propagate that choice to
        // every peer. Instead (golden rule: keep both): the tombstone stays
        // (the delete wins) and the file is indexed as a NEW note — the
        // content is preserved, nothing is auto-chosen for the old identity.
        let (mut v, g) = mk_vault();
        let s = v.write("n.md", "deleted note content").unwrap();
        let file_before = std::fs::read_to_string(g.0.join("n.md")).unwrap();
        v.delete(&s.uuid).unwrap();
        assert!(v.get(&s.uuid).unwrap().deleted);

        // a stale copy of the deleted file (id in the frontmatter included)
        // reappears at the same path
        std::fs::write(g.0.join("n.md"), &file_before).unwrap();
        v.scan_and_repair().unwrap();

        assert!(
            v.get(&s.uuid).unwrap().deleted,
            "the tombstone must survive: the delete is not auto-overridden"
        );
        let live: Vec<_> = v
            .live_notes()
            .into_iter()
            .filter(|n| n.path == "n.md")
            .collect();
        assert_eq!(
            live.len(),
            1,
            "the reappeared file is kept — as a new note"
        );
        assert_ne!(live[0].uuid, s.uuid, "the dead identity is not reused");
        assert!(v
            .read(&live[0].uuid)
            .unwrap()
            .content
            .contains("deleted note content"));
    }

    #[test]
    fn copy_of_deleted_file_at_new_path_gets_fresh_identity() {
        // P1-11: a copy of a deleted note's file at a NEW path must not steal
        // the deleted note's uuid from the frontmatter either — that would
        // resurrect the delete with a fresh HLC under a different path.
        let (mut v, g) = mk_vault();
        let s = v.write("orig.md", "orig content").unwrap();
        let file = std::fs::read_to_string(g.0.join("orig.md")).unwrap();
        v.delete(&s.uuid).unwrap();

        std::fs::create_dir_all(g.0.join("sub")).unwrap();
        std::fs::write(g.0.join("sub/copy.md"), &file).unwrap();
        v.scan_and_repair().unwrap();

        assert!(v.get(&s.uuid).unwrap().deleted, "tombstone stays");
        let live: Vec<_> = v
            .live_notes()
            .into_iter()
            .filter(|n| n.path == "sub/copy.md")
            .collect();
        assert_eq!(live.len(), 1, "the copy is kept");
        assert_ne!(live[0].uuid, s.uuid, "the dead identity is not reused");
    }

    #[test]
    fn conflict_not_recorded_when_sidecar_cannot_be_written() {
        // P1-10: a conflict entry without its content is a silent loss — the
        // peer's version is marked "kept" but unreadable, and the dedup key
        // would block re-creating it. When the sidecar cannot be written the
        // conflict must NOT be recorded: the peer still holds the version and
        // re-sends it on the next sync, where storage is retried.
        let (mut a, ga) = mk_vault();
        let _sa = a.write("n.md", "A version").unwrap();
        let (mut b, _gb) = mk_vault();
        let sb = b.write("n.md", "B version").unwrap();

        // make the sidecar dir impossible to create (a file in the way)
        let conf_dir = ga.0.join(".spidernotes").join("conflicts");
        std::fs::write(&conf_dir, b"blocker").unwrap();

        a.apply_update(&sb.to_update(Some("B version".into())), "b")
            .unwrap();
        assert!(
            a.conflicts().is_empty(),
            "a conflict must not be recorded when its content cannot be stored"
        );
        assert!(
            std::fs::read_to_string(ga.0.join("n.md"))
                .unwrap()
                .contains("A version"),
            "our live version must stay"
        );

        // the obstacle is gone: the next sync records the conflict normally
        std::fs::remove_file(&conf_dir).unwrap();
        a.apply_update(&sb.to_update(Some("B version".into())), "b")
            .unwrap();
        assert_eq!(
            a.conflicts().len(),
            1,
            "the version is picked up when storage works again"
        );
        assert!(a
            .conflict_content(&a.conflicts()[0].id)
            .unwrap()
            .contains("B version"));
    }

    #[test]
    fn conflict_not_recorded_when_list_cannot_be_saved() {
        // P1-10: if conflicts.json cannot be persisted, the in-memory entry
        // would be lost on the next open (a half-recorded conflict). Roll it
        // back — list entry AND sidecar — so the next sync retries cleanly.
        let (mut a, ga) = mk_vault();
        let _sa = a.write("n.md", "A version").unwrap();
        let (mut b, _gb) = mk_vault();
        let sb = b.write("n.md", "B version").unwrap();

        // make conflicts.json impossible to write (a directory in the way)
        std::fs::create_dir_all(ga.0.join(".spidernotes").join("conflicts.json"))
            .unwrap();

        a.apply_update(&sb.to_update(Some("B version".into())), "b")
            .unwrap();
        assert!(
            a.conflicts().is_empty(),
            "the conflict must be rolled back when the list cannot be saved"
        );
        let sidecars = std::fs::read_dir(ga.0.join(".spidernotes").join("conflicts"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(sidecars, 0, "no orphaned sidecar left behind");
    }

    #[test]
    fn stale_base_anchor_does_not_conflict_when_we_hold_no_unique_ops() {
        // Regression (the field incident): a passive device holds the
        // peer's LATEST content, but its base anchor is STALE (a shared
        // record whose state vector was lost — a pre-0.5.4 record, or a
        // sync that died between the doc save and the shared-record
        // write). It holds NO unique ops, so the peer's newer history is
        // a strict superset of its own: adopt it as-is. Previously the
        // three-way ran against the stale seed and every peer edit on a
        // line touched since the anchor became a spurious conflict
        // (two peer edits -> two conflicts on a device that never wrote).
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "l1\nl2\nl3").unwrap();
        let (mut b, _gb) = mk_vault();

        // one exchange: b (unknown to the note) adopts a's full state
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = s.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();

        // a edits line 3 (a long session); b adopts it cleanly
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "l1\nl2\nL3a").unwrap();
        let sa = a.get(&s.uuid).unwrap();
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = sa.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();
        assert!(
            std::fs::read_to_string(_gb.0.join("n.md"))
                .unwrap()
                .contains("L3a")
        );
        assert!(b.conflicts().is_empty());

        // stale b's anchor: the shared record loses its state vector
        // (crdt_base_for now falls back to the ORIGINAL seed — the
        // bootstrap content "l1\nl2\nl3", not b's current file)
        let dev_a = a.index.device.as_ref().unwrap().id.clone();
        b.manifest
            .notes
            .get_mut(&s.uuid)
            .unwrap()
            .shared_sv
            .remove(&dev_a);
        b.manifest_mutated();

        // a edits the SAME line again; b holds no unique ops -> adopt
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "l1\nl2\nL3b").unwrap();
        let sa = a.get(&s.uuid).unwrap();
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = sa.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();
        assert!(
            b.conflicts().is_empty(),
            "a device with no unique ops must not conflict: {:?}",
            b.conflicts()
        );
        assert!(
            std::fs::read_to_string(_gb.0.join("n.md"))
                .unwrap()
                .contains("L3b")
        );

        // and the next edit of the session: still no second conflict
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "l1\nl2\nL3c").unwrap();
        let sa = a.get(&s.uuid).unwrap();
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = sa.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();
        assert_eq!(
            b.conflicts().len(),
            0,
            "every version must not pile up a new conflict"
        );
        assert!(
            std::fs::read_to_string(_gb.0.join("n.md"))
                .unwrap()
                .contains("L3c")
        );
    }

    #[test]
    fn colliding_peer_state_is_not_persisted_and_our_edits_survive() {
        // A well-behaved peer cannot send items under OUR session client id
        // — the only sources are another session that drew the same random
        // 32-bit id (birthday collision) or a corrupt state. When such a
        // state arrives on the MERGE path (both sides diverged, the doc is
        // KEPT, not replaced), integrating it mixes two histories under one
        // writer: same (client, clock) items resolve to the first-integrated
        // one and edits are dropped silently. The three-way content decision
        // still stands (it is derived from the FILES, not the doc), but the
        // colliding STATE must never be persisted or recorded as shared —
        // otherwise the corruption is durable and re-broadcast to every
        // other peer.
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "l1\nl2\nl3").unwrap();
        let (mut b, _gb) = mk_vault();

        // shared CRDT history: b adopts a's state
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = s.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();

        // both sides diverge: a appends A4, b rewrites line 2
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write("n.md", "l1\nl2\nl3\nA4").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        b.write("n.md", "l1\nL2b\nl3").unwrap();

        let sa = a.get(&s.uuid).unwrap();
        let a_state = a.crdt_full_state(&s.uuid).unwrap();
        let client_b = b.crdt_client();
        let before_state = b.crdt_full_state(&s.uuid).unwrap();
        let before_sv = b.manifest.notes.get(&s.uuid).unwrap().sv.clone();

        // forge what a birthday-colliding session would send: items under
        // b's OWN client id (a long text so their clock passes b's), plus
        // a's history
        let extra: String = (0..50).map(|i| format!("EXTRA{}\n", i)).collect();
        let fake_dir = tmpdir();
        let fake_path = fake_dir.join("fake.crdt");
        let mut fake =
            crate::crdt::NoteDoc::bootstrap(&fake_path, client_b, &extra).unwrap();
        fake.apply_remote(&a_state).unwrap();
        let forged = fake.full_state();
        let forged_text = fake.content();

        // b applies it: b's HLC is newer (!winning), both diverged -> the
        // merge path keeps b's doc (unlike a full adopt, which is safe by
        // construction: it replaces the history under a fresh client)
        let mut ua = sa.to_update(Some(forged_text.clone()));
        ua.crdt = Some(forged);
        b.apply_update(&ua, "a").unwrap();

        // the content decision stands: the three-way combines everything —
        // b's edit, a's edit, and the peer's lines; nothing is dropped
        let file = std::fs::read_to_string(_gb.0.join("n.md")).unwrap();
        assert!(file.contains("L2b"), "b's edit must survive: {file}");
        assert!(file.contains("A4"), "a's edit must survive: {file}");
        assert!(file.contains("EXTRA49"), "the peer's lines must be present: {file}");
        // the colliding state was NOT persisted: the doc on disk is the
        // pre-update one, and the manifest SV did not advance our client
        let after_state = b.crdt_full_state(&s.uuid).unwrap();
        assert_eq!(
            before_state, after_state,
            "the colliding state must not be persisted to the doc"
        );
        let e = b.manifest.notes.get(&s.uuid).unwrap();
        assert_eq!(
            e.sv, before_sv,
            "the manifest SV must not change: a colliding state was not applied"
        );
    }

    #[test]
    fn stale_editor_autosave_does_not_clobber_peer_edit() {
        // Field report: two devices, one note, edits in two different places.
        // Device A has the note OPEN in the editor: its buffer holds the
        // pre-sync text. A sync pulls B's line-10 edit into A's file while
        // the buffer is dirty (the editor reload skips dirty notes, by
        // design — to protect in-flight input). A's pending autosave then
        // writes the STALE buffer: `write` diffs it against the POST-sync
        // file, so the diff is a silent DELETE of B's line, recorded as A's
        // CRDT op and propagated to B. Result: B's edit vanishes from BOTH
        // devices — "the last sent version wins", no conflict.
        let base = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10";
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", base).unwrap();
        let (mut b, gb) = mk_vault();

        // A opens the note in the editor: the base the editor will pass on
        // save is the file content it was loaded from (frontmatter included)
        let editor_base = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(editor_base.contains(base));

        // one exchange: b adopts a's state (shared history from then on)
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = s.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();

        // a edits line 1 (autosaved), b edits line 10 (different places)
        std::thread::sleep(std::time::Duration::from_millis(20));
        let a_edit = editor_base.replace("l1\n", "L1\n");
        a.write("n.md", &a_edit).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let cb = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        b.write("n.md", &cb.replace("l10", "L10b")).unwrap();

        // full exchange both ways -> both files hold both edits
        let sa = a.get(&s.uuid).unwrap();
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = sa.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();
        let sb = b.get(&s.uuid).unwrap();
        let cb = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        let mut ub = sb.to_update(Some(cb));
        ub.crdt = b.crdt_full_state(&s.uuid);
        a.apply_update(&ub, "b").unwrap();
        let fa = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let fb = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        assert!(fa.contains("L1") && fa.contains("L10b"), "a: {fa}");
        assert!(fb.contains("L1") && fb.contains("L10b"), "b: {fb}");

        // A's editor buffer = the PRE-sync text (a's own edit, no L10b):
        // it survived the sync (dirty notes are not reloaded) and its
        // autosave fires now. The editor passes the content it was loaded
        // from — the save merges against it instead of replacing the
        // post-sync file.
        let out = a
            .write_with_base("n.md", &a_edit, Some(&editor_base))
            .unwrap();
        match &out {
            WriteOutcome::Merged { content, .. } => {
                assert!(
                    content.contains("L1") && content.contains("L10b"),
                    "the merge must keep both edits: {content}"
                );
            }
            other => panic!("expected a clean merge, got {other:?}"),
        }
        let fa = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(
            fa.contains("L1") && fa.contains("L10b"),
            "a's file must hold both edits: {fa}"
        );

        // the next exchange propagates the merged save
        let sa = a.get(&s.uuid).unwrap();
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = sa.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();

        // the peer's edit must survive the stale autosave on BOTH devices
        assert!(
            std::fs::read_to_string(gb.0.join("n.md"))
                .unwrap()
                .contains("L10b"),
            "b's edit must survive a's stale autosave: {}",
            std::fs::read_to_string(gb.0.join("n.md")).unwrap()
        );
    }

    #[test]
    fn write_with_base_overlapping_edits_writes_nothing_and_asks() {
        // The editor and the file changed the SAME lines since the editor
        // loaded the note: the merge is impossible, so nothing is written
        // and the outcome carries the disk version — the caller asks the
        // user which version to keep (never a silent overwrite either way).
        let base = "l1\nl2\nl3";
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", base).unwrap();
        let (mut b, gb) = mk_vault();
        // the editor loaded the note before b's edit arrived
        let editor_base = std::fs::read_to_string(ga.0.join("n.md")).unwrap();

        // shared history: b adopts a's state
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = s.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();

        // b rewrites line 1 and it reaches a (a's file now holds B1)
        std::thread::sleep(std::time::Duration::from_millis(20));
        b.write("n.md", "B1\nl2\nl3").unwrap();
        let sb = b.get(&s.uuid).unwrap();
        let cb = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
        let mut ub = sb.to_update(Some(cb));
        ub.crdt = b.crdt_full_state(&s.uuid);
        a.apply_update(&ub, "b").unwrap();
        let before = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(before.contains("B1"));

        // a's editor (still on the loaded base) rewrote line 1 its own way
        let a_edit = editor_base.replace("l1\n", "A1\n");
        let out = a
            .write_with_base("n.md", &a_edit, Some(&editor_base))
            .unwrap();
        match out {
            WriteOutcome::Conflict { disk } => {
                assert_eq!(disk, before, "the disk version must be returned as-is");
            }
            other => panic!("expected a conflict, got {other:?}"),
        }
        // nothing was written: the file still holds b's version
        assert_eq!(
            std::fs::read_to_string(ga.0.join("n.md")).unwrap(),
            before,
            "a conflicting save must not touch the file"
        );
        assert!(a.conflicts().is_empty(), "this is a save conflict, not a sync conflict");
    }

    #[test]
    fn write_with_base_unchanged_file_keeps_plain_write() {
        // base == current file (no concurrent change): a plain write,
        // outcome Saved, nothing merged.
        let (mut a, ga) = mk_vault();
        a.write("n.md", "l1\nl2").unwrap();
        let base = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let out = a
            .write_with_base("n.md", &base.replace("l1\n", "L1\n"), Some(&base))
            .unwrap();
        match out {
            WriteOutcome::Saved(_) => {}
            other => panic!("expected a plain save, got {other:?}"),
        }
        let after = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        assert!(
            after.contains("L1\nl2"),
            "the plain write must land: {after}"
        );
    }

    #[test]
    fn write_with_base_none_base_replaces_even_when_file_changed() {
        // No base (the caller does not know what it started from): the old
        // unconditional write semantics — used for the explicit
        // "keep my version" resolution and for programmatic writes.
        let (mut a, ga) = mk_vault();
        a.write("n.md", "l1\nl2").unwrap();
        // the file changes out-of-band
        let p = ga.0.join("n.md");
        let c = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, c.replace("l2", "external\nl2")).unwrap();
        let out = a.write_with_base("n.md", "L1\nl2", None).unwrap();
        match out {
            WriteOutcome::Saved(_) => {}
            other => panic!("expected a plain save, got {other:?}"),
        }
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(after.contains("L1") && after.contains("l2"));
        assert!(!after.contains("external"), "no base: the write replaces");
    }

    #[test]
    fn record_shared_write_failure_keeps_manifest_consistent() {
        // A failed shared-record write must not leave the manifest claiming
        // a record the file does not hold: read_shared would then reject it
        // on every sync (hash mismatch) and crdt_base_for would fall back
        // to the stale seed — a silent, permanent anchor degradation.
        let (mut a, ga) = mk_vault();
        let s = a.write("n.md", "l1\nl2").unwrap();
        let (mut b, _gb) = mk_vault();
        let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
        let mut ua = s.to_update(Some(ca));
        ua.crdt = a.crdt_full_state(&s.uuid);
        b.apply_update(&ua, "a").unwrap();
        let dev_a = a.index.device.as_ref().unwrap().id.clone();
        let before = b.manifest.notes.get(&s.uuid).unwrap().shared.clone();
        assert!(!before.is_empty(), "precondition: a shared record exists");
        // make the record path unwritable: a directory in the way
        let p = b.crdt_shared_path(&s.uuid, &dev_a);
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir_all(&p).unwrap();
        b.record_shared(&s.uuid, &dev_a, "NEW CONTENT", &[]);
        let after = b.manifest.notes.get(&s.uuid).unwrap().shared.clone();
        assert_eq!(
            before, after,
            "a failed record write must not update the manifest"
        );
    }

    // --- 0.5.9: peer input validation (path traversal / device format) ---
    // A peer's NoteUpdate.path and hlc.device become FILE PATHS (note
    // writes, remote deletes, shared-record keys). An honest peer only ever
    // sends vault-relative `.md` paths and 16/64-hex device ids; anything
    // else must be rejected wholesale — no file operation, no index entry,
    // no clock absorption.

    fn peer_update_with(path: &str, device: &str) -> NoteUpdate {
        NoteUpdate {
            uuid: Uuid::new_v4(),
            path: path.into(),
            hlc: Hlc::from_parts(crate::hlc::now_ms().saturating_add(1000), 0, device.into()),
            hash: None,
            deleted: false,
            content: Some("# Evil\n".into()),
            assets: None,
            base_hash: None,
            forced: false,
            crdt: None,
        }
    }

    const VALID_SHORT_DEV: &str = "a1b2c3d4e5f60718";

    #[test]
    fn peer_path_validator_rules() {
        assert!(is_valid_peer_note_path("a.md"));
        assert!(is_valid_peer_note_path("a/b/c.md"));
        assert!(is_valid_peer_note_path(".hidden/n.md"));
        assert!(!is_valid_peer_note_path(""));
        assert!(!is_valid_peer_note_path("  "));
        assert!(!is_valid_peer_note_path("/abs.md"));
        assert!(!is_valid_peer_note_path("../x.md"));
        assert!(!is_valid_peer_note_path("a/../b.md"));
        assert!(!is_valid_peer_note_path("a/./b.md"));
        assert!(!is_valid_peer_note_path("a//b.md"));
        assert!(!is_valid_peer_note_path("a/b.md/"));
        assert!(!is_valid_peer_note_path(".spidernotes/x.md"));
        assert!(!is_valid_peer_note_path("a/.assets/x.md"));
        assert!(!is_valid_peer_note_path("C:/x.md"));
        assert!(!is_valid_peer_note_path("C:x.md"));
        assert!(!is_valid_peer_note_path("\\\\share/x.md"));
        assert!(!is_valid_peer_note_path("a/b.txt"));
        assert!(!is_valid_peer_note_path("a\0b.md"));
        assert!(!is_valid_peer_note_path(&"a".repeat(4097)));
        assert!(is_valid_peer_note_path(&format!("a/{}.md", "b".repeat(4090))));

        // --- 0.5.10 (P1): the validator must behave identically on every OS.
        // On Windows '\' is a separator and device names are reserved, so the
        // rules below reject inputs that the old '/'-only split let through.
        // R1: any backslash (honest peers always send '/')
        assert!(!is_valid_peer_note_path("a\\..\\..\\x.md"));
        assert!(!is_valid_peer_note_path("\\x.md"));
        assert!(!is_valid_peer_note_path("a\\b.md"));
        // R2: any ':' in any component (not just a leading drive letter)
        assert!(!is_valid_peer_note_path("x/a:b.md"));
        assert!(!is_valid_peer_note_path("a/b:c.md"));
        // R3: Windows reserved device names, with or without extension,
        // case-insensitive (a substring is NOT reserved)
        assert!(!is_valid_peer_note_path("CON/b.md"));
        assert!(!is_valid_peer_note_path("con.md"));
        assert!(!is_valid_peer_note_path("Nul.md"));
        assert!(!is_valid_peer_note_path("COM1/b.md"));
        assert!(!is_valid_peer_note_path("lpt9.md"));
        assert!(!is_valid_peer_note_path("prn/b.md"));
        assert!(is_valid_peer_note_path("connect/b.md")); // not a reserved stem
        assert!(is_valid_peer_note_path("console.md"));
        // R4: a component ending in '.' or ' ' (Windows strips them)
        assert!(!is_valid_peer_note_path("a ./b.md"));
        assert!(!is_valid_peer_note_path("a./b.md"));
        // R5: reserved dirs, case-insensitive
        assert!(!is_valid_peer_note_path(".SPIDERNOTES/x.md"));
        assert!(!is_valid_peer_note_path("a/.Assets/x.md"));
        // R6: control characters U+0000-U+001F
        assert!(!is_valid_peer_note_path("a\tb.md"));
        assert!(!is_valid_peer_note_path("a\nb.md"));
        assert!(!is_valid_peer_note_path("a\x1fb.md"));
    }

    #[test]
    fn device_id_format_rules() {
        assert!(is_valid_device_id(&"a1b2c3d4".repeat(8)));
        assert!(is_valid_device_id(&"0123456789abcdef".repeat(4)));
        assert!(!is_valid_device_id(&"a1b2c3d4".repeat(7))); // 56
        assert!(!is_valid_device_id(&"a1b2c3d4e".repeat(7))); // 63
        assert!(!is_valid_device_id(&"g1b2c3d4".repeat(8))); // 'g' not hex
        assert!(!is_valid_device_id(&"A1B2C3D4".repeat(8))); // uppercase
        assert!(!is_valid_device_id(&"a1b2 c3d4".repeat(8))); // space
        assert!(is_valid_short_device_id("a1b2c3d4e5f60718"));
        assert!(!is_valid_short_device_id("a1b2c3d4e5f6071")); // 15
        assert!(!is_valid_short_device_id("a1b2c3d4e5f607189")); // 17
        assert!(!is_valid_short_device_id("A1B2C3D4E5F60718")); // uppercase
        assert!(is_valid_hlc_device("a1b2c3d4e5f60718"));
        assert!(is_valid_hlc_device(&"a1b2c3d4".repeat(8)));
        assert!(!is_valid_hlc_device("evil"));
    }

    #[test]
    fn peer_update_with_absolute_path_cannot_write_outside_vault() {
        let (mut v, _g) = mk_vault();
        let target = std::env::temp_dir().join(format!("sn-traversal-abs-{}", Uuid::new_v4()));
        let u = peer_update_with(&target.display().to_string(), VALID_SHORT_DEV);
        let applied = v.apply_update_peer(&u, "evil", None).unwrap();
        assert!(!applied, "an absolute peer path must be rejected");
        assert!(
            !target.exists(),
            "peer update wrote OUTSIDE the vault: {}",
            target.display()
        );
        assert_eq!(v.notes().len(), 0, "a rejected update must not enter the index");
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn peer_update_with_dotdot_path_cannot_escape_vault() {
        let (mut v, g) = mk_vault();
        let outside_name = format!("sn-traversal-dd-{}.md", Uuid::new_v4());
        let outside = g.0.parent().unwrap().join(&outside_name);
        let u = peer_update_with(&format!("../{outside_name}"), VALID_SHORT_DEV);
        let applied = v.apply_update_peer(&u, "evil", None).unwrap();
        assert!(!applied, "a '..' peer path must be rejected");
        assert!(!outside.exists(), "peer update escaped the vault: {}", outside.display());
        assert_eq!(v.notes().len(), 0);
    }

    #[test]
    fn peer_update_with_traversal_hlc_device_is_rejected() {
        // hlc.device becomes the shared-record file key
        // (crdt/shared/<uuid>-<device>): a traversal there reaches
        // .spidernotes/index.json (vault bricked) or any sibling file.
        let (mut v, g) = mk_vault();
        let u = peer_update_with("note.md", "../../../../index.json");
        let applied = v.apply_update_peer(&u, "evil", None).unwrap();
        assert!(!applied, "a non-hex hlc.device must be rejected");
        assert_eq!(v.notes().len(), 0, "a rejected update must not enter the index");
        // nothing may have been written outside the crdt/shared dir
        let shared_dir = crate::crdt::Manifest::dir(&g.0).join("shared");
        if shared_dir.exists() {
            for e in std::fs::read_dir(&shared_dir).unwrap().flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                assert!(!name.contains(".."), "stray shared record escaped: {name}");
            }
        }
    }

    #[test]
    fn peer_update_with_nonhex_hlc_device_is_rejected() {
        let (mut v, _g) = mk_vault();
        let u = peer_update_with("note.md", "evil-device-name");
        let applied = v.apply_update_peer(&u, "evil", None).unwrap();
        assert!(!applied, "a non-hex hlc.device must be rejected");
        assert_eq!(v.notes().len(), 0);
    }

    #[test]
    fn peer_update_with_overlong_path_is_rejected() {
        let (mut v, _g) = mk_vault();
        let u = peer_update_with(&"a".repeat(5000), VALID_SHORT_DEV);
        let applied = v.apply_update_peer(&u, "evil", None).unwrap();
        assert!(!applied, "an overlong peer path must be rejected");
        assert_eq!(v.notes().len(), 0);
    }

    // --- 0.5.9: H4 — a peer's pathological HLC must not poison the clock ---

    #[test]
    fn peer_update_with_max_ms_cannot_poison_device_clock() {
        // hlc.ms = u64::MAX used to be absorbed into the persisted device
        // clock verbatim (never self-healing): every later local note
        // became a permanent LWW winner, and the poison propagated to
        // every peer syncing the affected note.
        let (mut v, _g) = mk_vault();
        let mut u = peer_update_with("n.md", VALID_SHORT_DEV);
        u.hlc.ms = u64::MAX;
        v.apply_update_peer(&u, "evil", None).unwrap();
        let now = crate::hlc::now_ms() as u128;
        let clock = v.index.device_clock.clone().unwrap();
        assert!(
            clock.ms as u128 <= now + Hlc::MAX_FUTURE_MS,
            "the persisted device clock must stay within now+24h, got {}",
            clock.ms
        );
        // the next local note gets a sane timestamp too
        let s = v.write("m.md", "local").unwrap();
        assert!(
            s.hlc.ms as u128 <= now + Hlc::MAX_FUTURE_MS + 10_000,
            "local notes must not carry the poisoned timestamp"
        );
    }

    // --- 0.5.9: M10 — a peer's declared hash must match the content ---

    #[test]
    fn peer_update_with_mismatched_hash_stores_the_content_hash() {
        // The sender always sets the declared hash to body_hash of the exact
        // bytes it sends. A peer that declares a hash that does NOT match its
        // content is lying (or corrupted). The index must store the CONTENT
        // hash: a stored declared hash lets the peer make a Noop match
        // different content, or collide with a suppressed version's key.
        let (mut v, _g) = mk_vault();
        let content = "# T\npeer content A\n";
        let lying = body_hash("totally different content");
        assert_ne!(lying, body_hash(content), "test sanity: the lie must differ");
        let u = NoteUpdate {
            uuid: Uuid::new_v4(),
            path: "n.md".into(),
            hlc: Hlc::from_parts(crate::hlc::now_ms().saturating_add(1000), 0, VALID_SHORT_DEV.into()),
            hash: Some(lying.clone()),
            deleted: false,
            content: Some(content.into()),
            assets: None,
            base_hash: None,
            forced: false,
            crdt: None,
        };
        let applied = v.apply_update_peer(&u, "liar", None).unwrap();
        assert!(applied, "a new note from a peer must be applied");
        let stored = v.get(&u.uuid).unwrap().hash.clone();
        assert_eq!(
            stored,
            body_hash(content),
            "the index must store the CONTENT hash, not the peer's declared hash"
        );
        assert_ne!(stored, lying, "the lying declared hash must not be stored");
    }

    // --- 0.5.9: M12 — the trash must not grow without bound ---

    #[test]
    fn trash_respects_the_byte_budget() {
        let (mut v, _g) = mk_vault();
        assert_eq!(v.trash_bytes(), 0);
        // deleting a note lands its file in the trash (30-day retention)
        let s = v.write("n.md", "x").unwrap();
        v.delete(&s.uuid).unwrap();
        let used = v.trash_bytes();
        assert!(used > 0, "the deleted file must be in the trash");
        // the gate: a file that just fits the remaining budget is allowed,
        // one byte over is rejected (against the real 1 GiB budget)
        assert!(v.fits_in_trash(MAX_TRASH_BYTES - used, MAX_TRASH_BYTES), "just fits");
        assert!(
            !v.fits_in_trash(MAX_TRASH_BYTES - used + 1, MAX_TRASH_BYTES),
            "one byte over the budget must be rejected"
        );
    }

    // 0.5.9 (L1): a trashed file is the user's content — owner read/write only
    #[cfg(unix)]
    #[test]
    fn trashed_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let (mut v, g) = mk_vault();
        let s = v.write("n.md", "secret").unwrap();
        v.delete(&s.uuid).unwrap();
        let dir = g.0.join(crate::index::Index::DIR).join("trash").join(s.uuid.to_string());
        let entry = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .next()
            .expect("the deleted file must be in the trash");
        let mode = entry.metadata().unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "trashed files must be 0600, got {:03o}",
            mode & 0o777
        );
    }

    // 0.5.9 (L3): a symlinked directory inside the vault must not be walked.
    // Following it would index (and sync to peers) `.md` files that live
    // OUTSIDE the vault (an untrusted archive or a local attacker plants the
    // link; the target is arbitrary).
    #[cfg(unix)]
    #[test]
    fn walk_does_not_follow_symlinked_dirs() {
        use std::os::unix::fs::symlink;
        let (mut v, g) = mk_vault();
        v.write("real.md", "real note").unwrap();
        // a sensitive note OUTSIDE the vault
        let outside =
            std::env::temp_dir().join(format!("sn-outside-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.md"), b"secret external note").unwrap();
        // a symlink inside the vault pointing at it
        let link = g.0.join("link");
        symlink(&outside, &link).unwrap();
        let _report = v.scan_and_repair().unwrap();
        let paths: Vec<String> = v.live_notes().iter().map(|n| n.path.clone()).collect();
        assert!(
            paths.iter().any(|p| p == "real.md"),
            "the real note must be indexed"
        );
        assert!(
            !paths.iter().any(|p| p.starts_with("link/")),
            "a symlinked dir must not be walked into: {paths:?}"
        );
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
