# Changelog

All notable changes to SpiderNotes are documented here. The format is grouped
by release; within a release, items are grouped by theme.

## [0.7.4] — Ctrl+A that works in any layout, and a drag that can no longer duplicate your note

### Fixed

- **Ctrl+A selects all in the editor regardless of keyboard layout.** The
  select-all shortcut is matched against the key's label, so with a Cyrillic
  (or other non-Latin) layout active Ctrl+A arrived as "Ctrl-ф" and the
  binding never fired — in the desktop app there is no native select-all to
  fall back on, so the shortcut looked dead. Select-all is now also caught by
  the physical key, so it works in every layout; dialog fields keep their
  native Ctrl+A. Browser-level check: `app/scripts/check-editor-input.mjs`.
- **Dragging text inside the editor can no longer duplicate your note.** A
  dragged selection used to be re-inserted at the drop point while the
  original stayed in place, splicing the note and leaving a copy behind — the
  "note started over from the fragment" corruption. The editor now blocks
  in-editor text drags outright (the drag never starts, and any stray text
  drop is ignored before the built-in handler can touch the document), so the
  note can't be corrupted this way. Dragging files and URLs in from outside is
  unaffected. Browser-level check: `app/scripts/check-editor-input.mjs`.

## [0.7.3] — Autosave that never drops an edit, no phantom save conflicts, a clearer panel rail

### Fixed

- **Switching notes no longer loses unsaved text** (external audit, P1).
  Moving on — a tree click, a wikilink jump, closing the note — now flushes
  the pending autosave edit first and switches only once the save landed. A
  save conflict or an error keeps you on the note: the buffer stays for a
  retry (the dialog / error strip is on screen). The encrypted-note flow is
  covered too: the note you leave is saved before the password dialog
  appears, and the dialog is modal, so nothing can dirty the buffer while
  it is up. Browser-level check: `app/scripts/check-autosave.mjs`.
- **The phantom "Save conflict — pick a version" dialog while typing is
  gone** (the "device vs disk" conflict on a single-device vault). When
  keystrokes landed while an autosave was in flight, the merge base was
  re-based on the NEWER buffer instead of what the disk actually held — the
  next save compared a base ahead of the disk, reported a conflict, and the
  mid-flight keystrokes were silently dropped. Saves now snapshot the exact
  bytes they send and re-base on that snapshot; keystrokes that land
  mid-flight stay dirty and the next autosave saves them.
- **Closing an encrypted note no longer fails with "note is locked".** The
  save is now awaited before the held key is dropped: locking is a sync
  command and used to win the race, failing the in-flight save and losing
  the edit.

### Changed

- **The full-height rail that toggles the notes list (desktop) shows a
  bidirectional arrow (⇄)** instead of a single chevron — it reads as "move
  the panel there and back" rather than a bare direction. Asserted in
  `app/scripts/check-tree-browser.mjs`.

## [0.7.2] — The notes tree remembers which folders you folded

### Fixed

- **Collapsed folders now actually survive an app restart.** The toggle
  guard was inverted: the tree folded natively (so it looked like it
  worked), but the folded state never reached state or localStorage — and
  a restart re-expanded everything. Folding and unfolding are now
  recorded, and the tree restores your layout on startup. (A folder that
  contains the last-opened note still auto-expands, so the selection stays
  visible.) Browser-level check: phase 8 of
  `app/scripts/check-tree-browser.mjs` (fold → reload → still folded →
  unfold → removed from the set).

## [0.7.1] — Phone layout: a long pdf name no longer stretches the note, the settings panel's close button clears the rename pencil

### Fixed

- **A pdf with a long file name no longer stretches the whole note.** The
  file name renders unwrapped, and its full width fed the editor's minimum
  width: every line of the note ran past the screen and the editor grew a
  horizontal scroll — unusable on a phone. The pdf card is now capped at
  the text width and the name ellipsizes. Browser-level check:
  `app/scripts/check-phone-layout.mjs`.
- **The settings panel's close (X) button no longer overlaps the rename
  pencil on phones.** Since the 44px touch targets (0.7.0) the button
  reached into the panel's first row; the panel content now starts below
  it.

## [0.7.0] — Bigger touch targets on phones, the app remembers where you left off, PDF cards that open, media you can save from a note

### Added

- **Any media in a note can be saved with one click.** Right-click (or
  long-press on a phone) an image, video, audio or PDF in the note editor —
  a small menu offers "Download…": the native save dialog picks the
  destination and the file is copied as-is. On Android the copy is written
  to the chosen `content://` location; on desktop to the chosen path. The
  core resolves the reference inside the vault and rejects anything that
  escapes it (traversal, absolute paths, symlink tricks), so a hand-written
  reference can never smuggle a file out. Remote (http) references get no
  menu — the native one stays. A cancelled dialog is silent; a failed copy
  shows in the error strip. Browser-level check:
  `app/scripts/check-download-menu.mjs`.

### Changed

- **The phone UI is sized for fingers.** Buttons, inputs, icon buttons and
  the note/folder rows grow ~1.4–1.5x with a 44px minimum tap size (the
  platform guideline floor), and the UI text steps up a notch. Tablets and
  touch laptops get the same 44px floor for tappable controls. The desktop
  layout is unchanged.
- **The app remembers where you left off.** Collapsed folders stay
  collapsed across restarts, and the note that was open at quit reopens
  with the vault. Close the note before quitting and the editor stays
  empty — only notes you left open come back.

### Fixed

- **The PDF card no longer dies on click.** On Windows and Android,
  clicking a PDF card opens the document in the system browser, whose PDF
  viewer renders it and offers save/share. The old click asked the OS to
  open a local file — a permission the app does not hold — and the failure
  was swallowed, so nothing happened. A PDF that lives outside the vault's
  hidden `.assets` folder has no direct link; the card now says so visibly
  instead of failing silently. On WebKit (macOS / Linux desktop) PDFs keep
  rendering inline as before. Browser-level check:
  `app/scripts/check-pdf-card.mjs`.

## [0.6.1] — Desktop relay sync fixed: the pin store creates its own directory

### Fixed

- **Relay sync on desktop no longer fails on the first connection** with
  "relay: No such file or directory". The pin store TOFU-pins the relay
  server's key into `<app_data>/spidernotes/`, but on desktop nothing
  created that directory (mobile creates it at startup with the device
  identity), so the first pin could not be persisted and sync retried
  forever. The store now creates its parent directory before writing —
  relay sync works out of the box on every platform. Regression test:
  `pin_store_save_creates_a_missing_parent_directory`.

## [0.6.0] — Security audit closure: signed identities, a pinned Noise_XX relay tunnel, bounded sync, strict CSP

> **Security advisory — please update every device and the relay server.**
> 0.6 changes the wire protocol on both paths. On the LAN a peer must now
> *prove* the device id it
> claims: `Hello`/`HelloAck` carry an ed25519 signature over the whole claim,
> bound to the x25519 transport key the Noise handshake authenticated, and the
> receiver checks it against the trust store — a poisoned mDNS entry or roster
> can no longer redirect your vault to an impostor. Through the relay, the
> whole client connection is wrapped in Noise_XX and the client TOFU-pins the
> relay's key. 0.5.x and 0.6 cannot mix on either path: on the LAN a pre-0.6
> peer is refused **by name** ("update it to sync"); through the relay a 0.5.x
> client never completes the Noise_XX handshake the 0.6 server requires — both
> directions fail closed, never a partial sync. **Update every device and the
> relay server together.** The 0.5.10 "trusted networks only" caveat is
> lifted: both holes it named (device impersonation, unencrypted relay) are
> closed.

### Signed identities

- `Hello`/`HelloAck` carry `assets`, `crdt`, `x25519_pub` and an ed25519
  `sig` over the whole claim. The receiver verifies the signature under the
  claimed id, requires the device to be trusted, and requires the proved
  transport key to equal the one the Noise handshake authenticated
  (`verify_hello`).
- A pre-0.6 peer (empty signature) is refused by name — "update it to sync" —
  not streamed a vault.

### Relay hardening

- **Noise_XX wraps the whole client↔relay connection** (prologue
  `SpiderNotes/relay/v1`): room metadata, the HMAC proof material and the
  end-to-end sync frames inside it never cross the wire in the clear — an
  observer sees one encrypted tunnel per client.
- The relay persists its x25519 identity (`--key-file`, default
  `spidernotes-relay.key`, mode 0600) and logs its fingerprint at start for
  out-of-band comparison. Clients TOFU-pin the relay key
  (`<app_data>/spidernotes/relay_pins`): a relay that changes its key later
  looks like the spoofed endpoint it would be.
- `Join` must claim the x25519 key the handshake proved: a device id
  already online with a different key is refused, and the Join claim is
  cross-checked against the proved key before the room is entered.
- `Join` carries the protocol version: a different major is refused by
  name — "protocol version mismatch: server speaks …, client sent … — update
  both sides" — instead of failing obscurely. A 0.5.x client never reaches
  `Join`: it cannot speak the tunnel the server requires first (fail-closed).
- The room secret must clear a strength floor (≥16 chars, not one
  repeated character, no trivial words): the server refuses to start and the
  app refuses to save a weak one.

### Sync integrity

- A "keep ours" resolution (`forced`) is honored only against a conflict that
  is actually pending on the receiver; a stale forced flag can no longer
  override an independent newer edit.
- A three-way merge whose common ancestor cannot be verified (`base_hash`
  disagreement or absence) never silently merges — it becomes a conflict.

### Bounded sync

- Received sync metadata is capped at 200 000 entries (`Summaries`,
  `CrdtState`); a peer over the cap is refused by name instead of burning
  tens of seconds of CPU per frame. The cap sits at the boundary of a
  legitimately framed peer: the transport's 64 MiB frame admits ~200k minimal
  summaries, and a vault that large is already at the single-frame limit
  (see Known limitations).
- The receive side now mirrors the sender's 16 MiB per-session payload
  budget: a peer cannot push unbounded note content into one session, and the
  budget is checked **before** applying, so a flood never reaches the disk.
  The first note always lands (the sender's progress guarantee).

### App hardening

- The webview runs under a strict Content-Security-Policy (was: none):
  `script-src 'self'` (no inline scripts, no eval), restricted
  `img`/`media`/`object`/`frame`/`font`/`connect` sources for the asset
  protocol, blob media and the loopback media server, `base-uri` and
  `form-action 'none'`.
- The dead `marked`/`dompurify` frontend dependencies are removed — declared
  but never imported; the live preview is a hand-rolled CodeMirror renderer
  on `createElement`/`textContent`.
- New gates: `app/scripts/check-security.mjs` (CI job `security-check`, also
  gating the release build) and `app/scripts/check-csp.mjs` (headless
  Chromium runs the real bundle under the real policy and fails on any CSP
  violation).

### Known limitations (carried forward)

- The whole summary list still travels in **one** frame; a vault beyond
  ~200k notes is refused by name. Splitting `Summaries` into chunks is
  planned (carried from 0.5.4-era limitations).
- **Per-peer merge bases** and **live in-editor remote merge** were tracked
  for 0.6.0 by earlier sections but are carried forward again: this release
  spent its scope on the security audit. Both remain conflict-safe as-is
  (unverified bases always ask; the notes-changed path already merges
  correctly). Re-tracked.
- The filesystem watcher and tombstone GC remain planned.

## [0.5.10] — Windows peer-path hardening + release hygiene

> **Security advisory — please update.** Versions **≤ 0.5.8 are vulnerable**:
> a peer on your network could write or delete files *outside* your vault. A
> peer's note path reached the filesystem after being split on `/` only, so on
> Windows — where `\` is the separator — `a\..\..\x.md` and a leading `\x.md`
> were real traversal/absolute paths, and the reserved dirs (`.spidernotes`,
> `.assets`) were compared case-sensitively. **0.5.9** closes the vault escape
> on every OS, but its path validator still let these Windows backslash forms
> through, so 0.5.9's protection is **incomplete on Windows**. Update to
> **0.5.10** (or later). Until 0.6 the app is for trusted networks only — a
> device on the same network can impersonate a trusted device; do not use on
> shared or public Wi-Fi.

### What changed

- **The peer-path validator is now OS-agnostic.** It rejects, on
  every OS, any backslash, any `:` in a component, Windows reserved
  device names with or without extension, case-insensitively, a component
  ending in `.` or ` `, the reserved dirs case-insensitively, and
  control characters U+0000–U+001F. The asset write/delete guards get the
  same rules. Every network-path → file-op site (note writes,
  move/rename, delete, asset paths) is validated before any filesystem call.
- **Release hygiene.** `scripts/check-version.sh` fails the release build if
  the app version drifts between the workspace manifest, `package.json`,
  `tauri.conf.json`, the lock file, and (on a tag) the tag name. A
  `windows-latest` CI job runs the core + p2p test suite as a baseline.

## [0.5.9] — Security hardening: a hostile peer can no longer escape the vault, poison the clock, lie about hashes, or fill the disk

This release closes the fs-critical findings from the independent security
audit. Threat model: a LAN/relay peer is untrusted, a paired peer is
trusted but can be compromised. There are NO protocol changes — existing 0.5.x
devices keep syncing; the hardening is in how peer-controlled input is
validated and stored.

### Peer-controlled paths can no longer escape the vault

A peer's `NoteUpdate.path` becomes a real file path (note writes, remote
deletes, moves) and `hlc.device` becomes the shared-record key
(`crdt/shared/<uuid>-<device>`). Both were used verbatim, so a trusted peer
could write or delete arbitrary files (absolute path / `..`) or brick the
vault (the index). They are now validated BEFORE any file operation — a
violation rejects the whole update (no file op, no index entry, no clock
absorption): paths must be vault-relative `.md` (no `..`/`.`, no absolute, no
hidden reserved dirs, ≤4096 bytes) and device ids must be 16/64 lowercase hex.

### A hostile HLC can no longer poison the clock

`hlc.ms` was absorbed into the persisted device clock verbatim; a peer sending
`u64::MAX` made every later local note a permanent LWW winner and propagated
the poison to every peer syncing the affected note. Remote timestamps are now
clamped to `now + 24h` on absorption (`Hlc::receive`), the one chokepoint
every peer HLC passes through.

### The declared content hash is verified, not trusted

- The index now stores the hash of the BYTES the peer sent (`body_hash`),
  never the peer's declared hash. A mismatched declared hash used to be stored
  as-is, letting the peer make a Noop match different content or collide a
  "keep ours" suppression key. A mismatch is logged and the content wins.
- `referenced_assets` no longer follows an absolute asset reference: a synced
  note carrying `![x](.assets//<absolute path>)` used to read that file and
  leak its sha256 to the peer (a hash oracle over the local filesystem).
  Absolute / drive-letter / escaping references are rejected, with a
  containment check as the backstop.

### Bounded growth: a peer cannot fill the disk

- The conflict store is capped at 10 000 entries and 256 MiB of sidecar bytes;
  past the budget a conflicting version is not stored (it stays on the peer).
- The trash (30-day retention) is capped at 1 GiB; past the budget a deleted
  file is removed without the retention net instead of growing forever via
  create/delete cycles.
- A CRDT update naming more than 10 000 clients is rejected before decode (a
  64 MiB frame could carry ~12M of them and blow the sync state into hundreds
  of MB — a permanent sync break).
- Asset receive enforces the sender's budgets (24 MiB/file, 36 MiB/update), and
  `same_version` now requires the peer to send content whose body hash matches
  what we hold, not just the declared hash.

### Filesystem hardening

- Durable writes use an unpredictable temp name (`path` + 16 random bytes) and
  `O_EXCL` (`create_new`). The old predictable `.tmp-<pid>` name let a local
  attacker pre-create it as a symlink and have the write follow it to a
  sensitive file. Every writer (notes, index, conflicts, trust, identity,
  assets, CRDT) shares the hardened path.
- Note files (and snapshots) and trashed files are created `0600` — the
  user's content is no longer group/world-readable.
- The vault walk never follows a symlink (dir or file): a planted link to an
  external directory no longer gets its `.md` files indexed and synced to
  peers.
- The MP4 faststart box walk is depth-capped (32). A malicious MP4 can nest
  container boxes (each as small as 8 bytes) to ~33M levels under the 256 MiB
  moov cap — an unbounded recursion, a guaranteed stack overflow. A too-deep
  tree is rejected and the file left unchanged.

### Relay server hardening

The relay treats every client as untrusted: per-IP auth rate limiting
(10 failures / 60 s), a connection cap (128), an auth timeout (30 s) and an
idle timeout (30 min), and bounded fan-out channels (cap 64, non-blocking send)
so one hostile or stalled client cannot exhaust memory. `Join` validates the
64-hex device id and caps room/name lengths (≤128). The relay secret resolves
from `--secret` or the `SPIDERNOTES_SECRET` env. Full relay encryption and
relay-side device-pubkey pinning are deferred to 0.6.0 (protocol changes).

### Misc hardening

- Encrypted-note KDF cost parameters in the frontmatter are ignored (clamped to
  sane bounds): a malicious note can no longer force an expensive KDF to DoS
  the unlock, nor an absurdly cheap one to weaken it.
- `local_refs` is a single O(n) forward pass; the old backward re-scan was
  O(n²) on one long line with many `](` (a 64 MiB note = a multi-hour hang for
  a hostile peer).

An end-to-end adversarial harness (`core/tests/adversarial_peer.rs`) drives the
public `apply_update_peer` surface with the audit's worst-case inputs and
asserts the vault stays intact.

## [0.5.8] — A crashed WebKit renderer restarts itself (Linux); independently bootstrapped copies of a note no longer duplicate lines; the Android APK is named and versioned 0.5.8

### Linux: a crashed renderer process restarts automatically

Field incident: the window froze on a blank page — the backend process was
alive (all threads idle), but the WebKitWebProcess had died: a SIGABRT
inside the system `libwebkit2gtk-4.1` (2.52.6-1), the failing check
reproducible on a specific note (two core dumps a week apart, the same
instruction; 33 cores from a month of such deaths). Nothing in the app
noticed: the renderer is a separate process, and WebKitGTK leaves the
window blank instead of recovering.

The app now watches the renderer (`webkit_guard`, Linux only — Android
runs a Chromium webview, Windows WebView2 and macOS Apple WebKit do not
share this code path):

- the `web-process-terminated` signal (Crashed / ExceededMemoryLimit)
  restarts it immediately (`reload()` spawns a fresh web process);
- a 10-second watchdog pings `is_web_process_responsive()` — a missed
  signal and a process that hangs instead of dying are caught the same
  way (skipped while the page has not loaded yet);
- anti-loop: at most 3 restarts per 60 seconds — a deterministic crash
  (a library bug triggered by a specific note) would otherwise
  reload-crash forever; at the limit the guard gives up and a NATIVE
  dialog (the webview is dead, a page toast cannot be shown) asks the
  user to restart the app.

The reloaded frontend queries `webview_status` and shows a dismissible
banner: the display crashed and was restarted automatically, the notes
are safe.

### Independently bootstrapped copies of a note no longer duplicate lines

A note that predates the CRDT layer (or whose history was lost on both
sides) is bootstrapped independently on each device: disjoint histories
with the SAME seed. When both devices then edit offline, the
disjoint-history branch three-way-merged against the seed — and that
merge is side-LOCAL (same-position concurrent inserts are ordered "ours
first"), so the two sides computed DIFFERENT merge texts. The histories
stay disjoint after the merge (no common client), so the next exchange
merged the two different texts against the same seed — duplicating the
concurrent lines on every round (4 copies of each line after 3 syncs;
unbounded growth). Found by the v0.5.7 sync audit.

Both sides now compute BOTH merge orders and keep the lexicographically
smaller text: the choice is identical on every device, the content
converges in ONE exchange, the histories converge on the next (the
canonical adoption of the equal result). The conflict verdict is
unchanged (the overlap test is symmetric). Regression test:
`independently_bootstrapped_vaults_converge_on_concurrent_appends`.

### The Android APK is named and versioned 0.5.8

The version bump updated `Cargo.toml`, `Cargo.lock` and `app/package.json`
but left `app/src-tauri/tauri.conf.json` at 0.5.7 — and the Android build
takes its version from there: the first v0.5.8 release APK came out as
`spidernotes-v0.5.7-universal-release.apk` with a 0.5.7
versionName/versionCode, so a device that had the genuine 0.5.7 installed
could refuse it as a same-version "update". The code in that APK was
already the v0.5.8 one; only the version metadata was stale.

### Deferred (tracked, not shipped)

- The legacy whole-file `threeway()` path has the same side-local
  merge-order asymmetry as the fixed disjoint branch — but it is
  reachable only against pre-0.5.3 peers (no CRDT state vectors). A
  0.5.8↔pre-0.5.3 mesh can still duplicate lines on concurrent edits of
  an independently bootstrapped note; deferred because changing the
  legacy path must not disturb the whole-file behavior older binaries
  rely on.
- A sync exchange still sends the FULL CRDT state of a changed note;
  `encode_for(their_sv)` (a state-vector-scoped delta) exists in the CRDT
  layer but is not wired into the sync path yet — a bandwidth
  optimization, not a correctness issue.
- A peer that cannot be connected to leaves no entry in
  `.spidernotes/sync.log` (only the events of an actual session are
  recorded).

## [0.5.7] — Saves no longer clobber concurrent edits: the editor's save merges against the version it loaded; when the merge is impossible, the app asks

### An editor save merges against the version the editor loaded

Field report: two devices, one note, edits in two different places — and
sometimes "the last sent version wins": the other side's edit silently
vanished from BOTH devices. Root cause: the editor keeps its own buffer
with a debounced autosave. When a sync updates the note on disk while the
buffer is dirty, the editor deliberately does not reload it (to protect
in-flight input) — and the pending autosave then wrote the STALE buffer.
The write was diffed against the POST-sync file, so the diff was a silent
DELETE of the peer's lines, recorded as this device's own CRDT op and
propagated to the peer, where it was accepted as a legitimate descendant
(the local content equaled the verified shared base). No conflict, no
trace — the peer's edit was gone.

Saves now carry an explicit merge base: the editor passes the content it
last loaded (`save_note` gains `base`), and the backend
(`Vault::write_with_base`) compares the file with it:

- the file is unchanged → the plain write, as before;
- the file changed since (a peer sync, an external editor) → a three-way
  merge of (base, buffer, file): disjoint edits are combined and the
  MERGED text is written, so both sides' edits survive. The editor
  switches to the merged result (`merged` response);
- the edits overlap → NOTHING is written. The response is a `conflict`
  carrying the version the file holds, and the app ASKS which version to
  keep: "Keep my version" is an explicit overwrite (the file's previous
  bytes stay recoverable from the local snapshot), "Keep the on-disk
  version" takes the synced text and drops the unsaved editor edits.

The same guarantee covers external editors and any other caller: a save
whose base has drifted from the file merges or asks — it never blindly
replaces. A `null` base keeps the unconditional replace (an explicit
resolution, creating a note).

### Encrypted notes get the same treatment on the plaintext

The merge runs on the plaintext: the current version is decrypted with the
held key, the three-way merge combines the editor's plaintext with it, and
the result is re-encrypted with a fresh nonce. Overlapping edits on an
encrypted note ask the same way (the conflict shows the two plaintext
versions).

## [0.5.6] — Passive devices no longer get spurious conflicts; writer-id collisions are refused, not just logged

### A passive device adopts the peer's newer history instead of conflicting

Field incident: one device edited a note for a long session while the other
sat idle — and the idle device collected a conflict for EVERY edited
version. Root cause: the merge base is a STORED artifact (the per-peer
shared record, the seed, the base sidecar), and any of them can be stale or
missing relative to the actual history — a pre-0.5.4 shared record carries
no state vector, a sync that died between the CRDT doc save and the
shared-record write leaves the record behind, a lost sidecar removes the
anchor entirely. With a stale anchor, the three-way runs against the wrong
ancestor, and every peer edit on a line touched since the anchor becomes a
spurious conflict — even though the "diverged" device holds no unique ops
at all.

The fix anchors on the history itself: when our state vector is contained in
the peer's (we hold no ops the peer lacks) AND the peer's state does not
advance the clock of our own client (it is not another writer under our
session id), the peer's version is a strict superset of our history and is
adopted as-is — no stored base, no three-way, no clock comparison. This
applies to encrypted notes too, without the key: a passive device simply
takes the peer's newer ciphertext.

### A writer-id collision is now refused, not just logged

0.5.5 detected a peer state carrying items under OUR session client id
(birthday collision or corrupt state) and logged it at ERROR — but the
vault still integrated, persisted and re-broadcast the mixed state. Now the
collision is treated as an apply failure: the doc on disk is left as it
was, no shared record is written with the mixed state, and the content
decision still stands (it is derived from the FILES — the three-way or the
peer's text — never from the doc). A full ADOPT was already safe by
construction (it rebuilds the history under a freshly rotated client);
the merge path, which KEEPS the local doc, is where the mixing was real,
and it is where the refusal matters. The sync report surfaces the count
(`crdt_collisions`).

### A failed shared-record write no longer desynchronizes the manifest

The record's manifest entry was written unconditionally; when the file
write failed, every later read rejected the record on the hash mismatch and
the peer's anchor silently degraded to the stale seed — permanently. Now a
failed write logs and keeps the PREVIOUS record authoritative.

### Sync observability

The sync log/report now records, per session: a `legacy peer` marker
(the peer speaks no CRDT state vectors — whole-file mode, where merge
decisions rest on the stored sidecars only), the number of note histories
rebuilt locally (`rebootstraps` — the CRDT state file was missing or
corrupt; the peer's full state heals it on a later exchange), and refused
writer-id collisions.

### Deferred (tracked, not shipped)

- Plaintext-level merging of encrypted notes (0.5.5 rule stands: diverged
  encrypted versions still conflict; the descendant fast path above already
  removes the passive-device case, which was the incident).
- A lossless line-containment fast path (`change_contained`) for
  no/stale-base three-way conflicts: analysis showed it rarely fires
  alongside an actual three-way conflict, and the no-base legacy variant is
  unsafe without an anchor (it would resurrect peer-deleted lines).

## [0.5.5] — Review fixes: pinned yrs, detected writer-id collisions, honest collision odds, vault re-read on a poisoned lock

### yrs is pinned to the exact audited version

`yrs = "=0.21.3"` (was `0.21.1`, i.e. any 0.21.x): the v1 wire-format guard
(`validate_v1_update`) mirrors the 0.21.3 decoder byte-for-byte, so any
update of yrs has to re-pass the guard's soundness test
(`validator_accepts_all_real_text_payloads`) before it is acceptable. The
pin makes that a build requirement instead of a hope.

### A writer-id collision is now reported instead of silent

The per-open 32-bit writer id (0.5.4) can, by the birthday paradox, match
another session's id: with ~6,000 sessions accumulated over ~2 years the
odds that some two sessions in a mesh share an id are ~0.5%. Where the two
sessions edited the same note, same-`(client, clock)` items resolve to the
first-integrated one and the other side's edit is dropped without a
conflict. The 0.5.4 entry understated this by quoting the per-pair 2^-32
figure instead of the accumulated one (corrected in the 0.5.4 entry).

The id CANNOT be widened inside yrs 0.21.x: the v1 decoder reads client ids
as 32-bit varints (`read_client`/`read_id`) while the encoder writes the
full 64-bit value — a wider id would reach every 0.21.x peer (0.5.3 and
0.5.4 alike) mangled into a garbage 32-bit id, so the 32-bit cap in
`crdt_client()` is a wire-format requirement, not a choice (pinned by a
regression test). The real fix — a 64-bit client codec — ships with a yrs
upgrade (0.28.x reads u64 client ids) and is tracked for a future release:
it changes the wire format and must be re-audited before mixed-mesh use.

Until then the collision is no longer silent: a peer update that advances
the state-vector clock of OUR OWN session id is impossible for a
well-behaved peer (our id is a fresh random draw) and is reported
(`NoteDoc::apply_remote` returns `RemoteApply { writer_id_collision }`)
and logged at ERROR level; the adopt path checks the same. The device that
integrates the other side's items as new always notices; the one case
state vectors cannot distinguish is two sessions with exactly equal item
counts under the shared id.

### A poisoned vault lock re-reads the vault from disk

A panic inside a vault lock poisoned the mutex, and the next
`unwrap_or_else(|e| e.into_inner())` continued working on the possibly
half-updated in-memory state. The vault lock now recovers by DISCARDING the
in-memory state and re-reading the vault from disk (the on-disk state is
always crash-safe and convergent); if the root is gone or the re-open
fails, the vault is closed rather than trusted — the app surfaces
"no vault open" and the user re-opens it.

### Known limitation (unchanged): first-sync fsync count on phone storage

The first sync of N notes issues ~18 fsyncs per note (per-operation
durability of the `.crdt`/markdown/seed/shared writes). The 0.5.4
benchmark (4.7 s for 3,000 notes) is an SSD number; on phone storage
(eMMC/UFS) a single fsync is an order of magnitude more expensive. Reducing
the count (e.g. batching directory fsyncs) trades crash durability and
is deferred until measured on a real Android device.

## [0.5.4] — Sync audit fixes: hostile-input safety, crash-safe merge persistence, verified merge bases, quiet convergence, ~9× faster first sync

### Identical edits no longer drop one side's history; adopts rotate the writer id

When two devices held identical content with different histories (for
example, both made the same edit offline), the identical-content branch
replaced the local document with the peer's state. That silently discarded
the local ops and restarted the writer's clock at a position the peer
already held with other content — the device's next edit collided with the
peer's copy of its own earlier edit on `(client, clock)`, and yrs resolved
the collision by keeping the first-integrated item: the new edit was dropped
without a conflict, and the state vectors never converged.

- The identical-content branch now merges the peer's history into the local
  document and corrects the text to the shared content (concurrent
  identical edits double on a raw CRDT merge — the correction is
  deterministic, the same pattern as the auto-merge branch). Local ops are
  kept, and a writer's clock only moves forward.
- Full-replacement adopts (forced "keep ours" propagation, canonical
  disjoint-history adoption, new-note and move adoption) rotate the writer
  id first: the adopted history is a different lineage, so the post-adopt
  history starts under a fresh client and cannot collide with a peer's copy
  of the discarded ops.

### A copied or restored vault no longer reuses the CRDT writer id

0.5.3 stored the per-device CRDT writer id in the vault index and reused it
forever. Copying the vault directory to another machine, cloning a VM,
restoring a backup (even on the SAME device — the discarded "future" edits
may still live on peers under the old id), or keeping two live copies of one
vault meant two independent lineages emitting edits under one writer id. Yrs
resolves a same `(client, clock)` collision by keeping the first-integrated
item — the other side's edit is dropped silently, without a conflict, and
the state vectors never converge.

- **The writer id rotates on every vault open** (`Vault::open`): one writer
  identity per app session, never per vault file. Copies, clones, restores
  and duplicate instances each get a fresh id, so two lineages can no
  longer share a writer.
- The index now records the `(device, client)` pair of the last writer
  session; opening the vault on a different device than the index records
  is logged.
- Trade-off: every editing session adds one client to a note's state vector
  (bounded by actual edits — a client appears only once it has ops), so a
  long-lived vault pays a few KB per sync frame. In exchange the invariant
  "every writer has a unique identity" holds by construction — no
  out-of-vault state and no regression detection needed (a same-device
  restore is indistinguishable from the original using the vault's own
  contents).
- Supersedes the 0.5.3 compatibility note "reused across restarts": a
  0.5.3↔0.5.4 mesh stays safe — the bug was that a copy INHERITED the
  other lineage's id; a 0.5.4 session's id is always a fresh random draw.
  (The per-pair collision odds are 2^-32, but per-open rotation means the
  MESH accumulates one fresh draw per session, so the relevant figure is
  the birthday one over ALL sessions — with ~6,000 sessions over ~2 years,
  ~0.5% that some pair shares an id; a shared id between two sessions that
  edited the same note can silently drop an edit. Corrected and mitigated
  in 0.5.5 — see that entry.)

### Re-edits of already-synced content merge against the last shared version

Merge-base selection consulted the note's bootstrap seed BEFORE the last
content both devices held. A re-edit of an already-synced line was merged
against the stale seed: relative to the seed, BOTH sides had changed the
line (one to the earlier edit, one to the new one), and a clean disjoint
merge became a conflict. A device that only ever SENT the note (never
received it) had no shared record at all, so even the record it did have
on the other side could not help.

- The last content shared with a peer is now checked FIRST, and only when
  VERIFIED: the state vector recorded with it (new `shared_sv` manifest
  field) must still be a subset of BOTH devices' current state vectors.
  An unverified record — orphaned by a full-replacement adopt on either
  side, or written before the peer actually received it (interrupted
  session) — is never used as a base. This is the first half of the
  shared-history union fix; the second half (merge results must be the
  CRDT union, not forced three-way text) is in the entry below.
- When a device streams its full state to a peer whose advertised state
  vector is a strict subset of its own (the peer adopts it that session),
  it records (its content, its state vector) as the shared version — a
  sender-only device now has a verified convergence point for the next
  exchange.
- Records written before 0.5.4 carry no state vector and are never used
  as a merge base (they fall through to the seed checks); a 0.5.3↔0.5.4
  mesh is safe in both directions (unknown manifest fields are ignored).

### Shared-history merge results are the CRDT union, not forced three-way text

In the shared-history merge branch, the local three-way result was
forced into the CRDT whenever it differed from the raw union
(`set_content(&m)`). Two failure modes: (1) each side's three-way text
orders concurrent same-position inserts by "ours first", so the two
sides' forced texts DIFFER — the files diverge, and the forced
correction's diff ops become new history items that propagate and
duplicate the inserted lines on every further sync; (2) the merge result
was recorded as "shared with the peer" before the peer received it —
after an interrupted session that stale record could be used as a base
that is not an ancestor of the peer's content, and the three-way diff
saw the peer's version as having deleted our lines, rolling them back
and propagating the rollback.

- For shared histories the three-way merge is now a CONFLICT DETECTOR
  only: the content result is the CRDT union itself — computed
  identically on every device, so it converges by construction.
- The identical-edit duplicate protection is kept: concurrent IDENTICAL edits double
  on a raw union (yrs keeps both inserts). When the union differs from
  the three-way text only by duplicated lines (the text is an
  order-preserving subsequence of the union and contains no foreign
  lines), that text IS the deduplicated union and is taken.
- The recorded shared version is what the doc ACTUALLY holds at that
  state (union or deduplicated text), never a side-local three-way
  variant.
- The interrupted-session rollback path is additionally closed by the
  state-vector verification of the last-shared base (the entry above): a
  record whose vector is not a subset of the peer's current vector is
  never used as a base.

### Mass file disappearance no longer deletes the vault; deletes go to a trash

`scan_and_repair` tombstoned every indexed note whose file was missing —
with no threshold. When the vault's files vanished out-of-band (folder
moved outside the app, cloud client, antivirus, partial restore), EVERY
note was tombstoned: the local CRDT copies were destroyed and the
deletion propagated to every peer. And a delete without a merge base
(local or a peer's) ran `remove_file` with no preservation — the
conflict store only kept DIVERGED edits.

- **Mass-disappearance threshold:** more than 5 missing files AND more
  than 20% of the live notes → no tombstones are created. The scan
  returns an explicit signal (`ScanReport.mass_disappeared`), the app
  shows a banner, and the notes are tombstoned only after the user
  confirms (new `Vault::tombstone_missing_notes` / Tauri
  `confirm_missing_notes`). While held, a sync with a peer that still
  has the files RESTORES them (the notes stay live). Below the threshold
  a missing file is still a deletion (legacy behavior).
- **Trash:** local and remote deletes move the file to
  `.spidernotes/trash/<uuid>/<ts>` instead of `remove_file`, kept for 30
  days (pruned on vault open) — including deletes with no merge base.
- Confirmation tombstones exactly the notes whose files are missing, so
  the deletion then propagates to the peers.

### A crash between the doc save and the file write no longer rolls the merge back

`crdt_reconcile` persists the merged CRDT document (`save_crdt`) before
the caller writes the markdown file (`write_merged` / the Adopt arm). A
process crash in that window left the doc ahead of the file; on the next
open `load_or_bootstrap_crdt` realigned the doc to the file with
`set_content` — fresh LOCAL ops that deleted the peer's merged-in lines.
Those rollback ops then propagated to the peers, rolling the merge back
on every device.

- **Intent journal** (`.spidernotes/crdt/intent/<uuid>`): `save_crdt`
  records an intent whenever the doc's content differs from the file —
  the exact file text the doc holds plus the hash of the file as it was.
  When the doc and file disagree and a valid intent exists (both sides
  exactly where the crash left them), the FILE is rewritten from the doc
  (roll-forward) instead of the doc being realigned to the file. A stale
  intent (doc or file changed meanwhile — e.g. an external edit while the
  app was dead) is dropped and the file wins, as before.
- The intent is cleared wherever the file is written to hold the merged
  / adopted content (`write_merged`, the Adopt and Merged arms, conflict
  resolution) and when the note's CRDT state is removed.

### Seed and shared records are written atomically, and the seed is hash-verified

`write_seed` / `record_shared` / the bootstrap seed write used
`create_synced` — a direct `File::create` on the target path. A crash
mid-write truncated the file; a truncated seed was then read as a merge
base (unlike shared records, `read_seed` never checked the recorded
hash). Against a truncated base both sides' tail edits look like
same-position inserts, the three-way calls that clean, and the merged
file carries the tail twice — a fake clean merge with a duplicated tail
and no conflict.

- **`read_seed` verifies the content against the manifest's `seed_hash`**
  (the same check `read_shared` applies): a truncated or corrupt seed
  means "no verified base" — the note falls back to the legacy path
  (base sidecar + verification) or a conflict, never a fake clean merge.
- Seed and shared-record writes are atomic (`atomic_write`: temp + fsync
  + rename): a crash mid-write leaves the previous file intact.

### First sync no longer fsyncs the manifest once per note

Every CRDT operation (doc save/load, seed, shared record) re-read the
whole sync manifest from disk and re-wrote it with an fsync. A first sync
of 3000 notes cost 78 000 fsyncs and ~43 s, almost all of it the
manifest.

- The vault now keeps the manifest in memory: loaded once at open,
  flushed at most every 128 mutations, plus at the end of a sync session
  (both directions) and when the vault is dropped.
- The manifest is a SELF-HEALING CACHE, not a log: if a crash loses a
  flush, the cached state vectors are stale or missing, so peers simply
  re-send notes they think we lack — and applying a state we already
  hold is an idempotent no-op. No data loss: the `.crdt` files, the
  intent journal and the markdown files keep their per-operation
  durability unchanged.
- Measured (first sync of 3000 notes, release build): 42.8 s / 78 000
  fsyncs → 4.7 s / 54 186 fsyncs. The numbers are pinned by the
  `bench_first_sync_3000_notes` benchmark (`#[ignore]`, run with
  `cargo test -p spidernotes-core --release -- --ignored --nocapture`),
  backed by a test-only fsync counter in `fsutil`.

### Converged vaults stop re-sending identical notes

When two devices made the SAME edit to a note concurrently, each side's
merge came out as a Noop (peer content already equals local content) —
but a Noop did not adopt the peer's HLC. The side that ended up with the
higher HLC then re-advertised the note as "newer" in every subsequent
state-vector frame, so the mesh re-exchanged the note's full CRDT state
on every session, forever: a converged vault never went quiet.

- "My HLC is newer" no longer counts as "I have something to send" when
  path, deleted-state and content hash are all equal — the newer HLC
  carries no content. (State-vector divergence is still covered: it is a
  separate `crdt_delta` term of the session.)
- A Noop now adopts the peer's HLC when the content is already identical
  (same content, same deleted-state, peer HLC newer): both sides keep the
  max HLC, so neither re-advertises the note. A converged mesh is silent
  about it again — until something actually changes.

### A corrupt or malicious CRDT frame can no longer kill the process

The audit's assumed failure class was a decoder PANIC; fuzzing found a
worse one. yrs 0.21's v1 update decoder performs INFALLIBLE allocations
sized by attacker-controlled varints — `HashMap::with_capacity` /
`Vec::with_capacity` in `Any::decode`'s Map/Array cases (reachable from
ANY and DOC content blocks), in `Options::decode` and in the delete-set
`IdRange`. A 15-byte crafted payload makes it attempt a multi-GB to
multi-TiB allocation; when that fails the process ABORTS (SIGABRT —
unlike a panic, it cannot be caught). A hostile peer frame or a corrupt
`.crdt` file killed the whole app. (Fixed upstream in yrs 0.28 via
`try_reserve`; we stay on 0.21.)

- A wire-format guard (`validate_v1_update`) runs before EVERY decode
  (peer states, deltas and local state files): a note vault is a
  text-only document, so only GC/skip/deleted/string/type-branch blocks
  can ever legitimately occur — any other content type is foreign or
  corrupt and is rejected before it reaches the decoder. The walk also
  bounds the delete-set range count by the remaining bytes (the second
  allocation-bomb site) and mirrors the yrs 0.21.3 decoder
  byte-for-byte; it is bounded (every loop iteration consumes a byte),
  so hostile counts cannot make it spin.
- The decode+integrate additionally runs under `catch_unwind`: a decoder
  or integrator panic becomes an Err like any other decode failure —
  degrade to the legacy path, a conflict or a re-bootstrap, never die.
- New `fuzz/` crate (libfuzzer-sys, standalone from the workspace):
  `fuzz_crdt_update` (every byte pattern through `NoteDoc::from_state`)
  and `fuzz_note_update` (the JSON note-update frame). The 15-byte bombs
  are pinned by the `hostile_crdt_payloads_are_rejected_not_fatal`
  regression test, and the guard's soundness (it must never reject a
  real text payload) by `validator_accepts_all_real_text_payloads`.
- App hardening: 52 `Mutex::lock().unwrap()` sites in the Tauri layer now
  recover the guard on poison (`unwrap_or_else(|e| e.into_inner())`): a
  panic inside a lock no longer takes down the app on the next lock.

### Compatibility

- **0.5.3 ↔ 0.5.4 mesh: fully interoperable.** The sync protocol is
  unchanged in 0.5.4 — every fix is in merge, persistence and decode
  behavior — so older and newer devices exchange the same frames and
  converge as before. The new per-device state (intent journal, `shared_sv`
  manifest records, in-memory manifest cache) is local and additive.
- **No data migration.** The vault layout is unchanged; 0.5.3 vaults open
  directly, pre-0.5.4 shared records simply stay unverified until
  re-recorded by a 0.5.4 session.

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

- **Chunked sync:** a single session no longer streams the whole
  delta. Each side sends notes only up to a per-session payload budget
  (16 MiB) and stops; the delta is recomputed from the exchanged summaries
  each session, so a large vault syncs in chunks across auto-sync rounds and
  always converges instead of hitting the 30 s protocol timeout and being
  discarded forever.
- **Re-scan after a failed sync:** a sync works on a clone that shares
  the same on-disk root, so a failed sync can leave the disk half-updated
  while the in-memory vault rolls back. Every sync path now re-scans the kept
  vault on failure so the in-memory index matches the disk again. Combined
  with chunking, progress is durable even when a session times out on a slow
  link — no starvation.
- **Detect external edits:** a note edited outside the app (another
  editor / cloud sync) is now picked up by the scan — its hash is refreshed
  and its clock bumped so the edit enters the sync delta instead of being
  silently lost to a peer's newer version.
- **Atomic writes:** note files, merge bases, conflict sidecars and the
  conflict list are written via temp-file + rename, so a crash or power loss
  mid-write leaves the previous file intact instead of a truncated one.

### Conflict store integrity

- **Atomic conflict recording:** a conflict's content is stored first;
  only then is the list entry added and persisted. Any failure rolls back
  (entry + sidecar), so a peer version is never marked "kept" but actually
  lost/unreadable. A version that can't be stored is simply not recorded — it
  stays on the peer and is re-requested on the next sync.
- **Reappeared files never resurrect a delete:** a deleted note's file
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
- **Merge base is per-note, not per-peer:** in a mesh of 3+ devices the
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
