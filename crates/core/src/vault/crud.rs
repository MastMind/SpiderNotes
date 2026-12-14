//! Note and folder CRUD: read, write, delete, rename, search.

use super::*;

use crate::frontmatter;
use crate::note::{body_hash, rewrite_title, Note, NoteSummary};
use anyhow::{bail, Context, Result};
use uuid::Uuid;
use super::paths::{atomic_write, is_hidden, textually_equal, walk_dirs};

impl Vault {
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

}
