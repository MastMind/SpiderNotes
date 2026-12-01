# Changelog

All notable changes to SpiderNotes are documented here. The format is grouped
by release; within a release, items are grouped by theme.

## [0.5.3] — CRDT mesh sync: order-independent convergence

### How sync now works

Each note carries, alongside its Markdown (still the user-facing format,
unchanged), a CRDT history (yrs — pure-Rust Yjs) in
`<vault>/.spidernotes/crdt/<uuid>.crdt`. The CRDT is the *convergence* layer;
a *guard* (a verified common base, chosen from the note's bootstrap seed or
the last content both devices actually held) still decides whether a change
is accepted or turned into a conflict. Markdown is never parsed for meaning —
the CRDT and the line-based three-way merge operate on the text.

- **Convergence is order-independent.** The same set of edits, synced in any
  order (A↔B, B↔C, A↔C — star or path, two or five devices), always produces
  the byte-identical result on every device. New mesh tests cover the
  triangle, two different sync orders, and offline catch-up.
- **Offline catch-up is complete.** A device that edits many times while
  offline sends its whole history, not just its latest version; one sync
  replays every edit on the other side.
- **Identity is created once per note** (bootstrap from the current file, or
  adoption of a peer's history). Two *independent* bootstraps of the same
  file are treated as disjoint histories and never raw-merged (identical text
  with different item identities would corrupt); equal content converges on a
  single canonical history, different content merges against the seeds only
  when they verifiably match, otherwise it asks.

### Fewer false conflicts

- **Verified bases instead of a stale base sidecar.** The merge base is the
  note's bootstrap seed or the last content both sides held — both
  verifiable from the CRDT state vectors — so a desynced/old-binary base no
  longer turns a clean disjoint merge into a conflict.
- **Bundled changes no longer read as an overlap.** The line-based three-way
  merge now compares overlapping line-for-line changes per line: two devices
  that both rewrote the same line identically (plus disjoint edits around it)
  merge cleanly instead of conflicting because the diff bundled the changes
  differently on each side.

### Conflicts lock the note

- **Editing is blocked while a note has a pending conflict.** The editor
  becomes read-only (a "Sync conflict — editing is locked" strip with a
  *Resolve…* button appears above it) until the conflict is resolved — an
  edit made mid-conflict would either be clobbered or re-conflict.
- **The resolve dialog opens automatically** when a conflict first appears
  (after a sync); conflicts already present at launch are not re-shown.
- Resolving reloads the kept version into the open editor and unlocks it.

### Compatibility

- **Backward-compatible with 0.5.2 peers.** The CRDT state is a new optional
  field, capability-gated in the handshake; a 0.5.2 peer (no CRDT) still
  syncs through the previous base/three-way path. Newer↔older meshes never
  lose data; the older side simply does not send CRDT state.
- A per-device 32-bit CRDT client id is stored in the index
  (`Index.crdt_client`) and reused across restarts, so a device's history
  keeps its identity.

### Deferred (deliberately)

- **Tombstone GC** and **per-peer merge bases** carry over from 0.5.2.
- **Live in-editor remote merge** (re-flowing the open document as a remote
  edit lands, rather than on the next sync tick) — the existing
  notes-changed → reload path already merges correctly, this would only make
  it smoother; tracked for 0.6.0.

## [0.5.2] — Sync diagnostics, "keep ours" propagation, durable writes

### Sync is now observable

The app's tracing goes nowhere user-visible, so a failed sync was invisible
until the notes stopped appearing. Now every sync event (started / ok /
failed / busy / conflict) is recorded with the peer name and a detail line:

- **In-app "Sync log" panel** (settings, below the app log) with per-event
  coloring — failures and conflicts are impossible to miss.
- **`<vault>/.spidernotes/sync.log`** — JSON-lines file (capped at 512 KB)
  inside the vault, the artifact to attach to a bug report.
- New conflicts are surfaced as their own log events ("version from X kept
  in the conflict list"), on the initiator, the responder and the relay.

### "Keep ours" now propagates

Resolving a conflict with "keep ours" used to be local-only: the peer kept
holding its (newer) version, and on the next sync its edit was either merged
back in (disjoint edits — silently undoing the decision) or re-asked
(overlapping edits — the same question forever; only the overlapping case
was suppressed).

- **The resolution becomes a new event:** our version gets a fresh HLC that
  beats the peer's, is marked *forced*, and the merge base advances to our
  content (the shared version from that point on).
- **The peer adopts the forced version verbatim** — no three-way merge, so
  their edit is dropped by the decision instead of being folded back in —
  and any conflict of theirs whose peer side is exactly that version is
  closed (the question is moot).
- **A suppressed version is never applied again** — not re-conflicted, not
  merged back in via the loser path after a later local edit.
- **The flag clears automatically** once the peer's summary shows our exact
  hash; the note then returns to normal merging (a leftover flag would make
  our later plain edits overwrite the peer's verbatim).

### Fewer false conflicts in multi-device meshes

- **A peer's base equal to our current content verifies their version:**
  after one side resolves a conflict and the other edits on top of it, the
  descendant is adopted/merged cleanly instead of conflicting against our
  (older) base sidecar.

### Cross-platform line endings

CRLF (Windows) and LF copies of the same note no longer look "changed on
every line": the three-way merge normalizes line endings, local writes are
stored LF, and a line-ending-only difference is never a divergence or a
conflict. (A CRLF note converges to LF on the next save or sync.)

### Durable writes (power loss)

Temp-file + rename left a gap: without fsync the data could still be in the
page cache when the rename became visible. Note files, the index, the
conflict list and sidecars, media assets, the trust list, device identity
and peer names are now fsync'd before the rename (plus a directory fsync on
Unix), so a power loss leaves the previous file intact and the new one
durable.

### Deferred (deliberately)

- **Tombstone GC** — without a roster of "all devices" an automatic purge
  risks resurrecting a note deleted while a device was offline longer than
  the grace period. Tombstones are a few bytes each; revisit once there is
  a way to verify propagation to all peers.
- **Per-peer merge bases** — the remaining cost of the per-note base is an
  occasional extra conflict dialog in 3+ device meshes (never data loss:
  unverified bases always ask). A protocol-level change; tracked for 0.6.0.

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
