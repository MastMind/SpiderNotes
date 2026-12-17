//! Vault asset storage: per-note asset report, write and refresh.

use super::*;

use crate::frontmatter;
use anyhow::Result;
use uuid::Uuid;
impl Vault {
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

    /// Resolve a media reference from a note body to an existing file under
    /// the vault root — the "Download…" item of the editor's media menu.
    /// Guarded in `crate::assets::resolve_media` (must stay inside the vault;
    /// a symlink escaping it is rejected).
    pub fn resolve_media(&self, src: &str) -> anyhow::Result<std::path::PathBuf> {
        crate::assets::resolve_media(&self.root, src)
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

}
