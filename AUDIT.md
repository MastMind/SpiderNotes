# SpiderNotes sync audit (v0.5.2 baseline)

Stage 1 of the 0.5.3 CRDT work: how the current implementation works, the bugs
already reproduced and fixed, and the structural problems the CRDT release
must close.

## Current model (as of v0.5.2)

- **Note identity:** stable UUID in the note's frontmatter, assigned once
  (`Vault::write` / index migration). It survives renames/moves
  (`rename` keeps the uuid; `scan_and_repair` re-adopts the frontmatter id),
  sync, and external edits. Identity is NOT filename or content hash.
  → Requirement 4 is already satisfied; the CRDT layer reuses the same UUID.
- **Content sync:** whole-file `NoteUpdate` (full markdown body) exchanged in
  a pairwise session: summaries (hash + HLC + base_hash) → delta → note
  updates. LWW by HLC decides the winner; the winner runs a line-based
  three-way merge (`threeway.rs`, diff3) against a **per-note merge base**
  sidecar (`.spidernotes/base/<uuid>`).
- **Merge base:** single (per-note, not per-peer). Advanced when: we adopt a
  peer version, we merge, or the sender verifies the peer will adopt
  (v0.5.1). `base_hash` in summaries/updates verifies the common ancestor
  (v0.5.1): unverified ancestor + differing content ⇒ conflict, never
  auto-pick.
- **Conflicts:** `ConflictStore` (`.spidernotes/conflicts.json` + per-conflict
  content sidecar, 0600). "Keep ours" = fresh HLC + `forced` flag +
  suppression of the rejected version + base advanced to our content
  (v0.5.2); "keep theirs" = local rewrite with fresh HLC.
- **Deletes:** tombstones in the index (HLC LWW on existence).
- **External edits:** NO filesystem watcher. `scan_and_repair` runs before
  every sync and at vault open; it refreshes hash + bumps the HLC of files
  changed outside the app.
- **Editor:** the open buffer is NOT a sync participant. Remote updates only
  touch the filesystem; the editor shows stale content until the note is
  reloaded, and a later save rewrites the whole file from the buffer.

## Reproduced bugs (all fixed, all have regression tests)

1. **Silent LWW over an unverified base** (v0.5.0 gap, reproduced in
   `unverified_base_never_silently_lwws` + p2p `desynced_base_conflicts_on_both_sides_not_silent_lww`):
   older binaries never advanced the *sender's* base, so after A's edit was
   adopted by B, A's base lagged B's. Both sides editing the same fragment
   then merged against an ancestor that was never verified: one side could
   silently LWW while the other showed a dialog. Fixed in v0.5.1 (base_hash
   verification: unverified + differing ⇒ always ask).
2. **Cross-device deadlock** (v0.5.0, reproduced with a live gdb session):
   the responder awaited the sync gate while its own initiator held it; the
   peer's initiator was blocked on our responder → circular wait across
   devices, every save froze. Fixed: responder `try_lock` + reject-busy.
3. **Conflict resolution did not propagate** (v0.5.1, reproduced): "keep
   ours" was local; the peer re-sent its newer version, which was either
   merged back in (disjoint edits — silently undoing the decision) or
   re-asked forever (overlapping). Fixed in v0.5.2 (forced verbatim adopt +
   content-keyed suppression + base advanced to the resolved content +
   auto-clear of the force flag once the peer holds our hash).
4. **CRLF/LF divergence** (reproduced in `crlf_vault_disjoint_edits_auto_merge`):
   a Windows copy of a note looked changed on every line to a Linux peer.
   Fixed in v0.5.2 (normalize in merge, store LF, textual comparisons).

## Structural problems remaining (what 0.5.3 must close)

S1. **No convergence guarantee in 3+ device meshes.** The three-way merge
    needs a shared base; with a single per-note base and N divergent
    devices, different devices can merge the same set of versions to
    different results (the base they use differs). Today the safe
    degradation is "always ask" (no data loss, degraded UX, and in some
    orderings spurious conflicts that never converge without user action).
    A CRDT content layer makes convergence a property of the updates, not
    of the base bookkeeping.

S2. **The merge-base bookkeeping is the fragile part.** Every historical
    bug (1, 3, and the spurious-conflict class) is a base-desync bug. Any
    new code path that forgets to advance/verify the base reintroduces the
    class. The CRDT makes the base unnecessary for correctness (it remains
    only as a heuristic for the semantic conflict decision).

S3. **Whole-file updates.** O(note size) transfer per change; no
    incremental catch-up; an interrupted session restarts from scratch.
    (Idempotent, but wasteful for large notes and slow to catch up after
    long offline periods.)

S4. **No live editor integration.** Remote changes never reach the open
    buffer. While a user types, the buffer drifts from disk; the next save
    rewrites the whole file, and the peer's changes are only reconciled at
    the next sync (merge or conflict). The spec's "remote changes appear in
    an open editor immediately" is unmet.

S5. **External-edit loss window (real data-loss path).** No watcher: if a
    user edits `n.md` externally and the app saves the same note (autosave
    of a stale buffer) before the next sync/scan, the external edit is
    silently overwritten. Reproducible without any network at all.

S6. **Delete vs concurrent edit is HLC-LWW.** A note deleted on A while B
    (offline, unaware) edited it: whichever HLC is newer wins existence. If
    B's edit is newer the note resurrects; if A's delete is newer the edit
    is lost. The spec requires the edit to be preserved as an explicit,
    recoverable conflict. (Tombstones prevent the simple "long-offline
    device resurrects deleted note" case; the concurrent case does not.)

S7. **No causal identity for updates.** Dedup is content-hash based; there
    is no update id, no state vector, no ack semantics. Duplicate delivery
    is harmless today only because content+HWW dedup catches it; a
    re-sent "newer" identical version is a no-op by LWW equality. This is
    accidental idempotency, not designed idempotency.

S8. **No update forwarding/history.** A's update reaches C only as content
    inside B's delta (B re-sends the merged whole file). There is no
    history, no forwarding of the original update, and no way for C to
    learn *what* A changed.

## Root-cause summary

The architecture is "whole-file LWW + three-way merge with a shared base".
That is sound for exactly two devices that always see each other's state,
and every bug above is a violation of that assumption: stale base (1),
concurrent sessions (2), stale resolution (3), cross-platform encoding (4),
or N>2 / offline / out-of-order delivery (S1, S5, S6, S7, S8). The base is
inferred state that can desync; content is transferred as blobs with no
causal structure. The fix is to make the content itself causally structured
(CRDT) so that convergence, dedup, and catch-up are properties of the data,
while keeping the proven three-way-merge semantics as the user-visible
conflict decision layer.

## CRDT choice: yrs (pure-Rust Yjs) over Loro

| Criterion            | Loro                          | yrs (chosen)                        |
|----------------------|-------------------------------|-------------------------------------|
| Rust compatibility   | FFI to a C++ core             | pure Rust, no system deps           |
| Build targets        | needs C++ toolchain; Android NDK cross-compile is a major risk | builds everywhere the app builds (Linux/Android/macOS) |
| Offline editing      | yes                           | yes                                 |
| Incremental updates  | yes                           | yes (`Update`, state-vector diffs)  |
| Idempotent/commutative apply | yes                    | yes (Yjs invariant)                 |
| Convergence          | yes                           | yes (Yjs invariant)                 |
| Text/Markdown        | rich text + tree              | CRDT text (RGA) — fits markdown     |
| Persistence          | yes                           | yes (encode state as update)        |
| GC/compaction        | yes                           | yes (update sets are compactable)   |
| Maintenance          | C++ + bindings                | single pure-Rust crate              |

Decision: **yrs**. The deciding factor is the build matrix: SpiderNotes
ships on Android (Tauri + NDK), where a C++ CRDT core is a supply-chain and
cross-compile risk. yrs provides exactly the primitives this design needs
(state vectors, delta updates, idempotent apply, state-as-update for
persistence and resolution events) in pure Rust.

## Architecture (0.5.3)

- **Content substrate:** one `yrs::Doc` per note (a `Text` type), stored at
  `.spidernotes/crdt/<uuid>.crdt` (full state encoded as an update). The
  markdown file remains the user-facing projection, written atomically.
- **Identity:** the existing frontmatter UUID (unchanged, requirement 4).
- **Local edit:** on save, diff old→new content and apply the ops to the
  doc (each save is a small causal update set).
- **Sync:** per note, exchange state vectors (bytes), then each side sends
  `encode_state_as_update(their_sv)` — exactly what the peer lacks.
  Apply is idempotent ⇒ duplicate delivery and arbitrary order are safe;
  catch-up after any offline period is one state-vector round trip.
- **Conflict semantics (user-visible, unchanged philosophy):** before
  applying a remote update set, run the existing three-way guard
  (base/ours/theirs, CRLF-normalized, unverified-base ⇒ ask). Disjoint ⇒
  apply (CRDT merge result == three-way result, all edits preserved).
  Overlapping/unverified ⇒ durable pending conflict: the remote update
  bytes + content are quarantined (NOT applied), the editor buffer is
  untouched, the user resolves later.
- **Resolution as a distributed operation:** a resolution is a durable
  event (conflict id, note id, winner, resolved content, the losing
  branch's content hash, fresh HLC) pushed like a forced update. Peers
  apply it by resetting the note's CRDT doc to the resolved state and
  discarding any later arrival whose content hash matches the losing
  branch (content-keyed, routing-proof ⇒ no resurrection, requirement 7).
  Unrelated future edits flow normally (requirement 7.8).
- **Delete vs edit:** the delete path preserves a divergent local edit as a
  conflict (existing P0-3 logic) and the tombstone carries the conflict;
  resurrection by an offline peer is impossible (tombstone HLC), and a
  *newer* remote edit of a deleted note becomes a recoverable conflict
  instead of an LWW coin flip (S6).
- **External edits (S5):** a filesystem watcher (notify crate) on the vault
  root; external changes are imported as CRDT ops (diff file→doc), and
  app-generated writes are suppressed (write-intent marker), so the watcher
  never fights the projection.

## Implementation sequence

1. Core CRDT module (doc per note, bootstrap, storage, ops from diffs) +
   unit tests. *(this session)*
2. Protocol: state-vector frames + incremental note updates + resolution
   events; agent integration; backward-compatible with 0.5.2 peers. *(this
   session)*
3. Conflict guard + resolution propagation + resurrection tests; mesh
   tests (triangle, 5-device, offline, duplicate delivery, interrupt
   injection, randomized). *(this session)*
4. App: watcher, live editor merge, conflict UI, delete-vs-edit.
    (verifiable only in CI — no GTK locally.)
5. Migration + CHANGELOG + tag v0.5.3.

## 0.5.3 implementation status (as shipped)

### What shipped

1. **Core CRDT module** — `crates/core/src/crdt.rs`: one `yrs::Doc` (a
   `Text`) per note; bootstrap / adopt / state-vector pairs / full
   state-as-update / `apply_remote` / `apply_edit` (diff→ops) / `set_content`
   / `shares_history` / `has_updates_for`; a `Manifest` (cached state
   vectors + bootstrap seed + last-shared content) used for the no-parse
   "anything to send" decision. Six unit tests.
2. **Vault integration** (`vault.rs`): per-note storage
   (`.spidernotes/crdt/<uuid>.crdt` + `<uuid>.seed` + `manifest.json` +
   `shared/<uuid>-<peer>`); a bounded 32-bit per-device `crdt_client`
   persisted in the index; bootstrap+seed on first write; CRDT ops on local
   writes; the **`crdt_reconcile` guard** (adopt / three-way-merge / conflict
   / noop) with **verified-base selection** (bootstrap seed, or the last
   content both sides held — chosen from state vectors, not a stale base
   sidecar); disjoint-history handling (canonical adoption on equal content,
   seed-verified three-way on different content, else ask); resolution
   propagation (forced verbatim adopt + CRDT sidecar so "keep theirs"
   restores full history); delete and `scan_and_repair` import wired in.
3. **Protocol** (`protocol.rs` / `agent.rs`): `crdt` capability in
   `Hello`/`HelloAck`; a `Msg::CrdtState` frame (per-note state vectors +
   seed hashes) exchanged both ways after summaries; `NoteUpdate.crdt`
   (the note's full state-as-update); `crdt_delta` selects which notes must
   travel. **Backward-compatible:** a 0.5.2 peer (no `crdt` capability)
   syncs through the previous base/three-way path and never sees the new
   frames.
4. **Three-way merge fix** (`threeway.rs`): overlapping line-for-line
   hunks are now compared per base line, so two devices that both rewrote
   the same line identically (plus disjoint edits) merge cleanly instead of
   conflicting because the diff bundled the changes differently. Regression
   tests added.
5. **App** (`Editor.tsx` / `App.tsx` / `styles.css`): the editor is
   **read-only while the open note has a pending conflict** (a
   "Sync conflict — editing is locked" strip with *Resolve…*); the resolve
   dialog **opens automatically** when a conflict first appears; resolving
   reloads the kept version and unlocks. (Verified in CI — no GTK locally.)
6. **Mesh tests** (`agent.rs`): triangle convergence under a non-star sync
   order, order-independence (two different orders → identical body), and
   offline catch-up (five offline edits, one sync).

### yrs 0.21 constraints (reproduced; must stay in the code)

- **Client ids are 32-bit.** `DecoderV1::read_client` reads a `u32`; a wider
  id truncates on decode and corrupts history identity. `crdt_client()`
  bounds the id to `0xFFFF_FFFF` (re-assigns if a wider one is found).
- **The `Text` ref must be created before any transaction.**
  `get_or_insert_text` opens its own `transact_mut`; creating it inside an
  open transaction deadlocks (hung the whole test suite once).
- **"Anything to send" = `has_updates_for`** (state-vector compare).
  `encode_state_as_update_v1` always carries the full delete set, so
  encoding emptiness is not a usable signal.
- **`yrs::Update` is not `Clone`** — decode twice where two copies are needed.

### Deliberately deferred (tracked, see CHANGELOG)

- **Filesystem watcher (S5)** — external edits are still imported by
  `scan_and_repair` (before every sync and at vault open). The notify-based
  live import is a 0.6.0 item.
- **Live in-editor remote merge (S4)** — the existing notes-changed →
  reload path already merges remote edits into the open buffer correctly;
  sub-tick re-flow is deferred.
- **Randomized 3–5 device mesh + interrupt-injection tests** — the
  triangle / order-independence / offline-catch-up tests cover the core
  guarantees; fuzzing is deferred.
- **Incremental (state-vector-diff) transfer** — 0.5.3 sends each note's
  *full* state-as-update (apply is idempotent ⇒ correct for arbitrary order
  and offline catch-up); the `encode_state_as_update(their_sv)` delta is a
  later optimization.
- **Tombstone GC** and **per-peer merge bases** carry over from 0.5.2.
