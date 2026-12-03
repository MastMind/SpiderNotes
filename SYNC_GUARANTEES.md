# Sync guarantees

Invariants every sync change must preserve. Invariant ids (I1..I5) are the
audit invariants; version references mark when each guarantee was added.

- **I1** — Convergence under any sync order.
- **I2** — No edit is ever lost silently: it ends up in the text, or in the
  conflict store, or in a snapshot/trash.
- **I3** — Idempotency: re-delivering the same state changes nothing.
- **I4** — A process crash at any point leaves no corrupt or lost data.
- **I5** — Every CRDT writer has a unique identity.

## G1 — Writer identity (I5)

Two lineages can never emit ops under the same `(client, clock)` space: yrs
resolves a same-id collision by keeping the first-integrated item, so a
shared writer id silently drops one side's edits (divergence without a
conflict).

- The CRDT client id rotates on every `Vault::open` (0.5.4): one writer
  identity per app session, never per vault file. A copy to another device,
  a VM clone, a backup restore on the SAME device (the discarded "future"
  ops may still live on peers under the old id), and two live copies of one
  vault each get a fresh id.
- The index stores the `(device, client)` pair of the last writer session
  (`Index.crdt_device` + `Index.crdt_client`); opening on a different device
  than the index records is logged.
- A full-replacement adopt (forced resolution, canonical disjoint adoption,
  new-note/move adoption) rotates the writer id FIRST: the post-adopt
  history starts under a fresh client, so it cannot collide on
  `(client, clock)` with a peer's copy of the discarded ops (0.5.4).
- The identical-content exchange never replaces the document: the peer's
  history is merged into the local one and the text is corrected to the
  shared content, so a writer's clock only moves forward (0.5.4).
- Consequence: a note's history accumulates one client per editing session
  and per adopt that touched it (bounded by actual edits — a client appears
  in the state vector only once it has ops).
- The 32-bit bound is a WIRE-FORMAT limit, not the type's (`ClientID` is
  u64): the yrs 0.21.x v1 decoder reads client ids as 32-bit varints while
  the encoder writes the full 64-bit value, so a wider id reaches every
  0.21.x peer (0.5.3 and 0.5.4 alike) mangled into a garbage 32-bit id —
  widening needs a yrs upgrade to a 64-bit client codec (0.28.x reads u64),
  a wire-format change that must be re-audited before mixed-mesh use
  (0.5.5, regression-tested).
- Because the id rotates per session, the realistic risk is the BIRTHDAY
  one over ALL sessions of the mesh, not the per-pair 2^-32: with ~6,000
  sessions over ~2 years the odds that some pair shares an id are ~0.5%,
  and a shared id between two sessions that edited the same note can
  silently drop an edit (0.5.5).
- A collision is no longer silent: a peer update that advances the
  state-vector clock of OUR OWN session id (impossible for a well-behaved
  peer) is reported (`RemoteApply.writer_id_collision`) and logged at ERROR
  level, on the apply path and the adopt path; the device that integrates
  the other side's items as new always notices (0.5.5).
- And it is REFUSED, not just reported: the colliding state is treated as
  an apply failure — the doc on disk is left as it was, no shared record is
  written with the mixed state (so the corruption is never persisted or
  re-broadcast), while the content decision still stands (it is derived
  from the files, never from the doc). A full adopt was already safe by
  construction: it rebuilds the history under a freshly rotated client, so
  the peer's items under the shared id simply become "another writer's"
  history (0.5.6). Refusals are counted per session
  (`SyncReport.crdt_collisions`).

## G2 — Verified merge bases (I1, I2)

A three-way merge runs only against a base provably contained in BOTH
histories — an unverified ancestor never auto-resolves (the v0.5.1 rule,
extended to the CRDT layer):

- Base priority: (1) the last content both devices held, only when
  VERIFIED — the state vector recorded with it (`shared_sv`) must be a
  subset of both current state vectors; (2) the bootstrap seed, when the
  peer's history provably extends it; (3) the seed, when both devices
  advertise the same seed hash. No verified base → the legacy base-sidecar
  path (verification + ask).
- The last-shared base is checked BEFORE the seed: it is newer, so a
  re-edit of already-synced content merges against the version the peer
  actually holds, not against the bootstrap seed (0.5.4).
- Records are written on BOTH sides: the receiver records what it adopted
  or merged; the sender records (its content, its state vector) whenever
  it streams its full state to a peer whose advertised state vector is a
  strict subset of its own (that peer adopts the state the same session).
  A sender-only device therefore has a convergence point too (0.5.4).
- Verification happens at USE time, not write time: a full-replacement
  adopt on either side orphans an old record, and the record simply fails
  the subset check and the seed checks take over (0.5.4). Pre-0.5.4
  records carry no state vector and are never used as a base.
- The shared-history merge RESULT is the CRDT union — computed
  identically on every device, so it converges by construction. The
  three-way merge is a conflict detector only; forcing each side's own
  three-way text (which orders same-position concurrent inserts by "ours
  first") made the files diverge and the correction's diff ops
  propagated as new history (0.5.4).
- The one correction kept on top of the union: concurrent IDENTICAL
  edits double on a raw union; when the union differs from the three-way
  text only by duplicated lines, the text is the deduplicated union and
  is taken (0.5.4).
- The recorded shared content is always what the doc actually holds at
  the recorded state (union or deduplicated text), never a side-local
  three-way variant (0.5.4).
- Stored anchors are FALLBACKS, not the primary: when our state vector is
  contained in the peer's (we hold no unique ops) AND the peer's state does
  not advance the clock of our own client (it is not another writer under
  our session id — the collision case, where the "superset" premise stops
  holding), the peer's version is a strict superset of our history and is
  adopted as-is BEFORE any base lookup — no shared record, no seed, no
  sidecar, no clock comparison. A stale or missing anchor (a pre-0.5.4
  record without a vector, a sync that died between the doc save and the
  shared-record write, a lost sidecar) can therefore no longer turn a
  passive device into a conflict machine: the field incident where one
  device's long editing session produced a conflict on the idle device for
  every version (0.5.6).
- A failed shared-record write never desynchronizes the manifest: the
  manifest entry is written only after the file write succeeds, so a
  manifest entry without its file (rejected on every read, demoting the
  anchor to the stale seed permanently) cannot occur (0.5.6).

## G3 — Deletion safety (I2)

A file deletion is recoverable and never silent:

- A local delete or a peer's delete moves the file to
  `.spidernotes/trash/<uuid>/<ts>` before removal, kept for 30 days
  (retention pruning on vault open) — including deletes with no merge
  base, which the conflict store did not preserve (it only kept DIVERGED
  edits) (0.5.4).
- A MASS file disappearance (more than 5 live notes AND more than 20% of
  them missing at scan) is not treated as deletions: no tombstones are
  created, the scan returns an explicit signal
  (`ScanReport.mass_disappeared`, surfaced in the app), and the notes
  are tombstoned only after the user confirms
  (`Vault::tombstone_missing_notes`). While held, the notes stay live,
  so a sync with a peer that still has the files restores them. Below
  the threshold a missing file is a deletion, as before (0.5.4).

## G4 — Crash-safe merge persistence (I2, I4)

A crash at any point of a merge/adopt leaves a state that converges on
the next sync — never a state that silently reverts the merge on every
device:

- The merged/adopted CRDT doc is persisted before the markdown file is
  written. `save_crdt` records an INTENT (`.spidernotes/crdt/intent/
  <uuid>`) whenever the doc is ahead of the file: the exact file text the
  doc holds plus the hash of the file as it was. If the process dies
  before the file write, the next doc load rolls the FILE forward from
  the doc (roll-forward) instead of realigning the doc to the file —
  the old realign created local ops that deleted the peer's merged-in
  lines and propagated the rollback to every peer (0.5.4). The
  roll-forward only fires while doc and file are exactly where the crash
  left them; anything else touching the file in the meantime (an
  external edit while the app was dead) drops the stale intent and the
  file wins, as before. The intent is cleared wherever the file is
  written to hold the merged/adopted content (0.5.4).
- Seed and shared-record writes are atomic (temp + fsync + rename): a
  crash mid-write leaves the previous file intact (0.5.4).
- `read_seed` verifies the seed content against the manifest's
  `seed_hash` (the same check `read_shared` applies): a truncated or
  corrupt seed means "no verified base" — the note falls back to the
  legacy path or a conflict, never a fake clean merge with a duplicated
  tail (0.5.4).
- A poisoned vault lock (a panic ran under it) is recovered by DISCARDING
  the possibly half-updated in-memory state and re-reading the vault from
  disk, never by continuing on the poisoned memory; if the root is gone or
  the re-open fails, the vault is closed rather than trusted (0.5.5).
- The sync manifest is an in-memory cache flushed at most every 128
  mutations, at session end and on vault drop. Losing a flush to a crash
  can only make the cached state vectors stale or missing: peers
  re-send, and applying an already-held state is an idempotent no-op.
  Never a data loss — the `.crdt` files, intent journal and markdown
  keep their per-operation durability (0.5.4).

## G5 — Convergence silence (I1, I3)

A mesh that has converged is QUIET: a note whose content is identical on
two devices is re-exchanged only when something actually changes.

- "Newer HLC" alone never triggers a note re-send: when path,
  deleted-state and content hash are equal, the newer HLC carries no
  content. State-vector divergence is a separate session term and is
  unaffected (0.5.4).
- A merge that resolves to a Noop (peer content already held) adopts the
  peer's HLC when the content is identical: both sides keep the max HLC,
  so the pre-0.5.4 churn — one full CRDT state per note per session,
  forever, after concurrent identical edits — is gone (0.5.4).

## G6 — Hostile-input robustness (I4)

Corrupt or malicious CRDT input degrades to a clean error — it never
aborts, panics down or wedges the process.

- Every decode (peer state, peer delta, local state file) first passes a
  wire-format guard: a note vault is text-only, so only
  GC/skip/deleted/string/type-branch blocks are admissible v1 update
  content; any other content type — exactly the class that reaches yrs
  0.21's infallible allocation paths (`HashMap::with_capacity` /
  `Vec::with_capacity` sized by attacker varints, a 15-byte abort) — is
  rejected before decode. The guard mirrors the yrs 0.21.3 decoder
  byte-for-byte, is bounded, and must never reject a real text payload
  (regression-tested) (0.5.4). yrs is pinned to `=0.21.3` so the mirror
  cannot silently drift on a minor update (0.5.5).
- Decode+integrate runs under `catch_unwind`: a decoder/integrator panic
  is an Err like any other decode failure (0.5.4).
- The Tauri layer recovers poisoned mutex guards instead of unwrapping:
  a panic inside a lock no longer kills the app on the next lock
  (0.5.4).
- Fuzz targets (`fuzz/`, libfuzzer-sys): `fuzz_crdt_update` feeds every
  byte pattern through `NoteDoc::from_state`; `fuzz_note_update` feeds the
  JSON note-update frame. The 15-byte abort bombs are pinned by a
  regression test (pre-fix: SIGABRT of the test binary) (0.5.4).

## G7 — Editor-save merge (I2)

A save from the editor never silently overwrites a CONCURRENT change —
a peer sync that landed while the buffer was dirty, or an external editor
on the same file:

- The editor passes the content it was last loaded from as the save's
  merge base (`save_note` `base`, 0.5.7). When the file differs from the
  base, the save is a three-way merge of (base, buffer, file): disjoint
  edits combine and the MERGED text is written — both sides' edits
  survive, and the editor switches to the merged result (`merged`
  response). Pre-0.5.7 the pending autosave of a dirty buffer was diffed
  against the post-sync file, recording the peer's lines as LOCAL
  deletions (a legitimate CRDT op, accepted by the peer as a descendant
  of the verified shared base) and propagating the loss to every peer —
  "the last sent version wins", with no conflict (the field report that
  motivated 0.5.7).
- Overlapping edits write NOTHING and surface as an explicit ask:
  `save_note` answers `conflict` with the version the file holds, and the
  app shows both versions. "Keep my version" is an EXPLICIT overwrite
  (`base = null` forces the plain replace; the file's previous bytes stay
  in the local P1-5 snapshot); "Keep the on-disk version" adopts the file
  and drops the unsaved editor edits. The user always decides; the app
  never picks (0.5.7).
- The guarantee is at the VAULT level (`Vault::write_with_base`), so it
  covers external editors and any caller, not just the GUI: a base that
  drifted from the file merges or asks; a `None` base keeps the
  unconditional replace semantics (explicit resolutions, note creation)
  (0.5.7).
- Encrypted notes: the merge runs on the PLAINTEXT — the current version
  is decrypted with the held key, the three-way combines the editor's
  plaintext with it, and the result is re-encrypted with a fresh nonce.
  The conflict ask shows the two plaintext versions (0.5.7).
