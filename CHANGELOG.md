# Changelog

All notable changes to SpiderNotes are documented here. The format is grouped
by release; within a release, items are grouped by theme.

## [0.5.1] — Same-fragment edits always ask

Fixes a gap in the v0.5.0 conflict logic: when the two devices' merge bases
disagreed (older app versions never advanced the sender's base), the
three-way merge ran against an unverified common ancestor — two devices
editing the same fragment could silently let last-writer-wins pick a winner
on one side while the other side showed a conflict dialog. When
auto-resolution is impossible, it now always asks.

- **Unverified common ancestor never auto-resolves:** sync summaries and
  updates now carry the sha256 of each side's merge-base sidecar
  (`base_hash`; older peers simply omit the field). When the two bases
  disagree and the contents differ, the merge becomes a conflict the user
  resolves (keep mine / keep theirs) instead of silently picking a winner.
  Identical content is a no-op.
- **Stale bases self-heal:** when both sides hold byte-identical content,
  that content is the newest shared version by definition — the base is
  advanced on the next sync, so the always-ask state does not persist for
  notes that are actually in sync.
- **Sender-side base only moves when adopted:** the sender advances its own
  base only when the peer will actually adopt the sent version (no peer
  record, tombstone resurrection, or the peer holds exactly its own base and
  we win LWW), so normal flows no longer drift out of sync.
- **Merge results carry the pre-merge base hash:** a merged version sent to a
  peer whose base is still the pre-merge one verifies cleanly instead of
  looking like an unverified ancestor.
- **Disjoint auto-merge is unchanged:** verified bases still merge different
  parts automatically; same-line edits still conflict.

## [0.5.0] — Sync data-integrity release

This release is focused on one goal: **the app must never silently lose a
note or an edit.** Every known silent-data-loss path found in the audit was
closed, and the sync engine now upholds a golden rule: *when the app is not
sure which version to keep, it keeps both* instead of auto-picking one.

### Never a silent loss (core merge)

- **Peer reverts to the shared base:** when a peer's newer version is actually
  the base content (it edited then reverted), our divergent edit is no longer
  erased by last-write-wins — the three-way result keeps ours and the peer
  converges to it on the next sync.
- **Rename + concurrent edit:** a remote move of a note we also edited can no
  longer be resolved by LWW (which would drop one side). It now becomes a
  conflict — both versions are kept.
- **Delete + concurrent edit:** a remote delete can no longer silently destroy
  a local divergent edit. The edit is preserved in the conflict store before
  the note is removed.
- **Rename onto an occupied path / two offline notes with the same name**
  (the "split path"): the victim note is no longer destroyed. Each device
  keeps its own live note and records the peer's version as a conflict. Local
  renames onto an occupied path are rejected outright.
- **No common base + diverged versions:** when there is no recorded merge base
  and both sides changed, the result is a conflict (both kept), not a silent
  LWW overwrite.
- **Merge result equals our version:** the merge is still written under a
  fresh HLC so the peer converges to it (no permanent subset loss).

### Restore the previous version (local undo)

- Every replacement of an existing note — a local save, a remote adopt, a
  three-way merge result, or a "keep theirs" conflict resolution — now saves
  the replaced version to a local snapshot (`.spidernotes/snapshots/<uuid>`).
  Snapshots are local-only and never synced.
- **Restore previous version** (note context menu) brings the previous version
  back as a regular local edit: fresh HLC, pushed to peers like any save. The
  just-replaced version becomes the new snapshot, so you can flip back and
  forth.

### Robust sync for large / flaky setups

- **Chunked sync (P1-7):** a single session no longer streams the whole
  delta. Each side sends notes only up to a per-session payload budget
  (16 MiB) and stops; the delta is recomputed from the exchanged summaries
  each session, so a large vault syncs in chunks across auto-sync rounds and
  always converges instead of hitting the 30 s protocol timeout and being
  discarded forever.
- **Re-scan after a failed sync (P1-6):** a sync works on a clone that shares
  the same on-disk root, so a failed sync can leave the disk half-updated
  while the in-memory vault rolls back. Every sync path now re-scans the kept
  vault on failure so the in-memory index matches the disk again. Combined
  with chunking, progress is durable even when a session times out on a slow
  link — no starvation.
- **Detect external edits (P1-8):** a note edited outside the app (another
  editor / cloud sync) is now picked up by the scan — its hash is refreshed
  and its clock bumped so the edit enters the sync delta instead of being
  silently lost to a peer's newer version.
- **Atomic writes (P1-8):** note files, merge bases, conflict sidecars and the
  conflict list are written via temp-file + rename, so a crash or power loss
  mid-write leaves the previous file intact instead of a truncated one.

### Conflict store integrity

- **Atomic conflict recording (P1-10):** a conflict's content is stored first;
  only then is the list entry added and persisted. Any failure rolls back
  (entry + sidecar), so a peer version is never marked "kept" but actually
  lost/unreadable. A version that can't be stored is simply not recorded — it
  stays on the peer and is re-requested on the next sync.
- **Reappeared files never resurrect a delete (P1-11):** a deleted note's file
  reappearing on disk (stale cloud copy, backup restore, re-copy) no longer
  un-tombstones it with a fresh (newest) HLC and overrides the delete on every
  peer. The tombstone stays (the delete wins) and the file is indexed as a NEW
  note with a fresh identity — content preserved, nothing auto-chosen.
- **Corrupted / missing `conflicts.json`** degrades to "no conflicts" instead
  of blocking the vault open (now covered by a regression test).

### Known limitations / future work

These were identified in the audit but intentionally left for a later release
(either higher risk or lower value at this stage):

- **CRLF/LF in merges:** a Windows (CRLF) and a Linux (LF) device editing the
  same note can see spurious line differences. Line-ending normalization in the
  three-way merge is planned.
- **Merge base is per-note, not per-peer (P1-3):** in a mesh of 3+ devices the
  base may not be the true common ancestor, degrading merge quality to
  additional conflicts (never a loss). Kept as-is by decision.
- **Single `Summaries` frame:** the whole summary list travels in one frame
  (64 MiB transport cap). Only a very large vault (~hundreds of thousands of
  notes) would hit this; splitting it into multiple frames is planned.
- **"Keep ours" is local:** resolving a conflict with "keep ours" stops the
  conflict locally and discards the peer's version here, but does not push our
  version to the peer (which keeps its own). Propagating the resolution is a
  semantics decision for later.
- **Tombstone GC:** deleted-note tombstones accumulate in the index; a
  grace-period garbage collector is planned (must not run before a tombstone
  has propagated to all peers).
- **fsync on writes:** durability is currently temp-file + rename (no
  corruption), but a power loss in the narrow write→rename window is not
  covered; an explicit fsync is a possible hardening.

## [0.4.0]

- Per-note encryption (lock/unlock, key held in memory only).
- Rich media editor: images / audio / video with drag-and-drop import, served
  over a loopback HTTP server for reliable playback.
- Media sync between devices (opt-in per device).
- Mobile (Android/iOS-style) polish: swipe actions, long-press menus.

## [0.3.1]

- Live preview fix: the first line right after a hidden frontmatter block was
  rendered as plain text; now rendered correctly.
- CI: cheaper arm64 apt retry (no full index wipe between attempts).

## [0.3.0]

- Three-way merge + conflict panel.
- Apple Notes visual pass, save-on-exit, rich note rows, sync status,
  device comparison codes, draggable sidebar.
