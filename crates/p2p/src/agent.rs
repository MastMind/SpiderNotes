//! Sync session driver: initiator (connects to peer) and responder (accepts).
//!
//! Flow over one Noise-encrypted connection:
//!   I -> Hello, R -> HelloAck
//!   I -> Summaries(mine), R -> Summaries(theirs)
//!   I -> Note* + Done (its delta)
//!   R -> Note* + Done (its delta)
//! Both sides apply received notes with LWW and are converged afterwards.

use base64::Engine as _;
use crate::protocol::{my_delta, Msg};
use crate::transport::SecureStream;
use spidernotes_core::note::AssetBlob;
use spidernotes_core::{DeviceIdentity, NoteSummary, TrustStore, Vault};
use std::marker::Unpin;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SyncReport {
    pub peer_name: String,
    pub sent: usize,
    pub applied: usize,
    pub skipped: usize,
    /// Media files stored on this side because the peer sent them.
    pub assets: usize,
    /// The peer does not speak the CRDT state-vector protocol (a pre-0.5.3
    /// app): the session ran in whole-file mode, where merge decisions rest
    /// on the stored base sidecars only (more conflicts possible).
    pub peer_legacy: bool,
    /// Notes whose CRDT state was missing or corrupt on this side and had
    /// to be re-bootstrapped from the file (history rebuilt locally; the
    /// peer's full state heals it on a later exchange).
    pub rebootstraps: usize,
    /// Peer states that carried items under OUR session client id (a
    /// writer-id collision) and were refused — the history was not
    /// persisted, the content decision stood.
    pub crdt_collisions: usize,
}

/// A single Note frame must fit the transport's 64 MiB cap together with
/// the note content: base64 inflates 4/3, so the raw-byte budget below
/// leaves ~16 MiB of headroom for content + JSON overhead.
const MAX_ASSET_FILE: u64 = 24 * 1024 * 1024;
const MAX_ASSET_TOTAL: u64 = 36 * 1024 * 1024;

/// 0.6.0 (M3/M4): cap on received sync-metadata entries. The transport frame
/// cap is 64 MiB and the smallest possible summary is ~300 bytes of JSON, so
/// a frame at the cap carries at most ~200k entries — more than that is a
/// protocol violation, refused by name (never a silent truncation). A
/// legitimate vault never reaches it: the single-frame summaries hit the 64
/// MiB transport cap first (chunked frames are planned work).
const MAX_META_ENTRIES: usize = 200_000;

/// Cap on the total payload (note contents + attached asset bytes) that ONE
/// side streams in a single sync session. A large vault is thus split across
/// several sessions: auto-sync re-runs on its interval and recomputes the
/// delta from the exchanged summaries, so each completed session makes
/// durable progress and a big vault always converges — instead of one
/// oversized session hitting the protocol timeout and being discarded
/// (which would starve the sync forever). (P1-7)
pub const DEFAULT_MAX_SESSION_PAYLOAD: u64 = 16 * 1024 * 1024;

/// Should this note (with the given wire size) be streamed in the current
/// session, given how many notes/bytes were already sent? Always true for the
/// first note — progress is guaranteed even when a single note alone exceeds
/// the budget (that note still has to fit the transport's per-frame cap);
/// afterwards the note must fit in the remaining budget.
fn fits_in_session(sent: usize, sent_bytes: u64, payload: u64, budget: u64) -> bool {
    sent == 0 || sent_bytes + payload <= budget
}

/// Will the peer adopt the version we are about to send (making it the
/// newest version BOTH sides share — the new merge base)? Adopted when the
/// peer has no record yet, resurrects a tombstone, or holds exactly its own
/// base (the `ours == base` fast path) — in each case only when our version
/// wins LWW. A forced diverged send is NOT adopted: the peer keeps its own
/// version, and the old base stays the correct common ancestor. Without the
/// sender-side base, the device that created a note would keep no base and a
/// first divergent edit could be silently lost to LWW.
fn peer_will_adopt(
    s: &NoteSummary,
    t: Option<&NoteSummary>,
    diverged: &[spidernotes_core::Uuid],
) -> bool {
    match t {
        None => true, // no peer record: it will adopt ours
        Some(t) => {
            if !spidernotes_core::merge::a_beats_b(s, t) {
                return false; // the peer's copy wins LWW: it keeps its own
            }
            if t.deleted {
                return true; // resurrection adopts our live version
            }
            match &t.base_hash {
                // The peer holds exactly its base: the fast path adopts ours.
                Some(bh) => t.hash == *bh,
                // An older peer carries no base hash: fall back to the
                // legacy heuristic (a forced diverged send is not adopted).
                None => !diverged.contains(&s.uuid),
            }
        }
    }
}

/// The media files a note should carry in its update: everything the note's
/// summary lists (cached at write time, so no re-hashing here) that the
/// peer's summary does not already claim with the same bytes (missing or
/// stale). Over-budget files are skipped (the summary keeps listing them, so
/// the note stays in future deltas and the skip is visible in the log).
fn attach_assets(
    vault: &Vault,
    refs: &[spidernotes_core::note::AssetRef],
    their: Option<&NoteSummary>,
) -> Vec<AssetBlob> {
    if refs.is_empty() {
        return Vec::new();
    }
    let mut blobs = Vec::new();
    let mut total = 0u64;
    for r in refs {
        if their.is_some_and(|t| {
            t.assets
                .iter()
                .any(|a| a.path == r.path && a.hash == r.hash)
        }) {
            continue; // the peer already has the identical bytes
        }
        let Ok(data) = std::fs::read(vault.root().join(&r.path)) else {
            continue; // vanished since the summary was computed
        };
        let len = data.len() as u64;
        if len > MAX_ASSET_FILE || total + len > MAX_ASSET_TOTAL {
            tracing::warn!(
                "asset {} is {len} bytes — too large to sync in one note frame; the note will keep re-sending it",
                r.path
            );
            continue;
        }
        total += len;
        blobs.push(AssetBlob {
            path: r.path.clone(),
            b64: base64::engine::general_purpose::STANDARD.encode(&data),
        });
    }
    blobs
}

/// Store the media files an update carries. Only when this side will have
/// (or just got) the same note version: `applied` covers the LWW win,
/// `same_version` the tie where both sides hold identical content but this
/// side is missing the files (it downloaded the note with media disabled).
fn receive_assets(
    vault: &mut Vault,
    update: &spidernotes_core::NoteUpdate,
    applied: bool,
    download_media: bool,
) -> anyhow::Result<usize> {
    let blobs = match &update.assets {
        Some(b) if !b.is_empty() => b,
        _ => return Ok(0),
    };
    if !download_media || update.deleted {
        return Ok(0);
    }
    // 0.5.9: `same_version` is VERIFIED by content, not declared. The old
    // check compared the PEER-DECLARED hash to our summary hash — a peer
    // that knows our hash (the summaries exchange tells it) could attach
    // arbitrary files to our note. Now the peer must actually SEND the
    // content, and its computed hash must equal the hash of the content
    // WE hold: a peer that knows the hash but not the content cannot
    // trigger this path. (Summary hashes are declarations propagated from
    // the original writer — not recomputable from the file — so the
    // content-vs-content comparison is the honest one.)
    let same_version = update
        .content
        .as_deref()
        .and_then(|theirs| {
            vault
                .read(&update.uuid)
                .ok()
                .and_then(|n| {
                    (spidernotes_core::note::body_hash(theirs)
                        == spidernotes_core::note::body_hash(&n.content))
                        .then_some(())
                })
        })
        .is_some();
    if !applied && !same_version {
        return Ok(0); // this side holds a DIFFERENT, newer note — its assets, not theirs
    }
    // 0.5.9: the receive side mirrors the SENDER's budget — a peer cannot
    // force disk writes bigger than a legitimate note carries (24 MiB per
    // file, 36 MiB per update). Base64 inflates 4/3, so the raw size is
    // ~3/4 of the b64 length (checked before decoding, exact after).
    let mut stored = 0usize;
    let mut total: u64 = 0;
    for b in blobs {
        let est = (b.b64.len() as u64) * 3 / 4;
        if est > MAX_ASSET_FILE || total + est > MAX_ASSET_TOTAL {
            tracing::warn!(
                "asset {} is too large to store ({} b64 bytes, {} stored so far); skipped",
                b.path,
                b.b64.len(),
                total
            );
            continue;
        }
        let data = match base64::engine::general_purpose::STANDARD.decode(&b.b64) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("bad base64 in asset {}: {e}", b.path);
                continue;
            }
        };
        total += data.len() as u64;
        if let Err(e) = vault.write_asset(&b.path, &data) {
            tracing::warn!("cannot store asset {}: {e}", b.path);
            continue;
        }
        stored += 1;
    }
    if stored > 0 {
        vault.refresh_assets(&update.uuid)?;
    }
    Ok(stored)
}

fn hello_hlc(vault: &Vault) -> spidernotes_core::Hlc {
    vault
        .index()
        .device_clock
        .clone()
        .unwrap_or_else(|| spidernotes_core::Hlc::now(vault.device().short_id()))
}

/// LWW is decided by HLC timestamps, whose ms part is the local wall clock.
/// If the peer's clock is far off, "newer" edits may lose to older ones —
/// surface it instead of failing silently.
fn warn_clock_skew(peer: &str, remote: &spidernotes_core::Hlc) {
    let now = spidernotes_core::hlc::now_ms();
    let drift = now.abs_diff(remote.ms);
    if drift > 60_000 {
        tracing::warn!(
            "clock skew with {peer}: ~{} min — conflicting edits may resolve against you",
            drift / 60_000
        );
    }
}

/// The 16-char short device id used as HLC tiebreak and shared-record key
/// (first 16 chars of the full id — DeviceIdentity::short_id).
fn short_device_id(device: &str) -> String {
    device.get(..16).unwrap_or(device).to_string()
}

/// 0.6 (C1): verify a Hello / HelloAck identity claim. The checks, in
/// order: the claimed id is a real device id (shape); the claim is SIGNED —
/// a pre-0.6 peer is refused by name ("update it to sync"), its unsigned
/// claim is exactly the hole; the claimed transport key is well-formed; the
/// device is trusted; the signature verifies under the claimed id's OWN
/// ed25519 key (the id IS the public key, so only the device can sign its
/// claim); and TOFU — a device already pinned to a key may not present a
/// different one (impostor, or a re-generated identity behind a kept id):
/// `bind_x25519_pub` refuses and the session dies. Returns the claimed
/// x25519 key (the initiator compares it to the transport key the
/// handshake authenticated).
fn verify_hello(trust: &TrustStore, hello: &Msg) -> anyhow::Result<[u8; 32]> {
    let (device, name, hlc, assets, crdt, claimed_key_hex, sig_hex) = match hello {
        Msg::Hello {
            device,
            name,
            hlc,
            assets,
            crdt,
            x25519_pub,
            sig,
        }
        | Msg::HelloAck {
            device,
            name,
            hlc,
            assets,
            crdt,
            x25519_pub,
            sig,
        } => (device, name, hlc, *assets, *crdt, x25519_pub, sig),
        other => anyhow::bail!("expected Hello or HelloAck, got {other:?}"),
    };
    if !spidernotes_core::vault::is_valid_device_id(device) {
        anyhow::bail!("invalid device id {device:?} in Hello");
    }
    if claimed_key_hex.is_empty() || sig_hex.is_empty() {
        anyhow::bail!(
            "peer {name} runs SpiderNotes older than 0.6 — update it to sync \
             (signed Hello required)"
        );
    }
    let claimed: [u8; 32] = hex::decode(claimed_key_hex)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| anyhow::anyhow!("peer {name} sent a malformed x25519_pub"))?;
    let sig: [u8; 64] = hex::decode(sig_hex)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| anyhow::anyhow!("peer {name} sent a malformed signature"))?;
    if !trust.is_trusted(device) {
        anyhow::bail!("device {device} is not trusted; approve it in settings first");
    }
    let payload = spidernotes_core::identity::hello_sig_payload(
        device, name, hlc, &claimed, assets, crdt,
    );
    if !spidernotes_core::identity::verify_hello_sig(device, &payload, &sig) {
        anyhow::bail!(
            "peer {name} claims device {device} but the Hello signature does not \
             verify — possible impersonation"
        );
    }
    trust.bind_x25519_pub(device, claimed_key_hex)?;
    Ok(claimed)
}

/// Build the signed identity binding for an outgoing Hello / HelloAck: the
/// sender's id, name, clock and transport key, signed under its own device
/// key (0.6 C1).
fn signed_hello_fields(
    identity: &DeviceIdentity,
    hlc: &spidernotes_core::Hlc,
    assets: bool,
    crdt: bool,
) -> (String, String) {
    let payload = spidernotes_core::identity::hello_sig_payload(
        &identity.id,
        &identity.name,
        hlc,
        &identity.x25519_public,
        assets,
        crdt,
    );
    let sig = identity.sign(&payload);
    (hex::encode(identity.x25519_public), hex::encode(sig))
}

pub async fn sync_initiator<S>(
    stream: S,
    identity: &DeviceIdentity,
    trust: &TrustStore,
    remote_pub: [u8; 32],
    vault: &mut Vault,
    download_media: bool,
    max_payload: u64,
) -> anyhow::Result<SyncReport>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut ss = SecureStream::initiator(stream, identity, remote_pub).await?;
    let mut report = SyncReport::default();

    let my_hlc = hello_hlc(vault);
    let (my_key_hex, my_sig_hex) = signed_hello_fields(identity, &my_hlc, download_media, true);
    ss.send_frame(
        &Msg::Hello {
            device: identity.id.clone(),
            name: identity.name.clone(),
            hlc: my_hlc,
            // advertising the flag (not just "I understand the field") lets
            // the peer skip attaching blobs this side would refuse to store
            assets: download_media,
            crdt: true,
            // 0.6 (C1): the signed identity binding
            x25519_pub: my_key_hex,
            sig: my_sig_hex,
        }
        .encode(),
    )
    .await?;
    let ack = Msg::decode(&ss.recv_frame().await?)?;
    // 0.6 (C1): the ack must PROVE the claimed id — signed under it, from
    // a trusted device, and the transport key it proved must be the one the
    // handshake authenticated. A poisoned mDNS / roster entry can no longer
    // redirect this vault to an impostor: the impostor cannot sign the
    // trusted device's claim.
    let claimed = verify_hello(trust, &ack)?;
    let (peer_assets, peer_crdt, peer_device) = match ack {
        Msg::HelloAck { device, name, hlc, assets, crdt, .. } => {
            if claimed != remote_pub {
                anyhow::bail!(
                    "peer {name} proved a transport key different from the one \
                     this session connected to — refusing"
                );
            }
            warn_clock_skew(&name, &hlc);
            report.peer_name = name;
            (assets, crdt, device)
        }
        other => anyhow::bail!("expected HelloAck, got {other:?}"),
    };
    // shared-record key: the peer's 16-char short id (HLC.device)
    let peer_short = short_device_id(&peer_device);

    let my_summaries = vault.notes();
    // 0.6.0 (M3/M4): our own frame must fit the cap we enforce on peers —
    // fail here with a clear local error instead of letting the peer refuse
    // the session.
    if my_summaries.len() > MAX_META_ENTRIES {
        anyhow::bail!(
            "vault holds {} notes — over the {MAX_META_ENTRIES} entry sync cap",
            my_summaries.len()
        );
    }
    ss.send_frame(
        &Msg::Summaries {
            summaries: my_summaries.clone(),
        }
        .encode(),
    )
    .await?;
    let their_summaries = match Msg::decode(&ss.recv_frame().await?)? {
        Msg::Summaries { summaries } => {
            // 0.6.0 (M3/M4): a named refusal, never a silent truncation
            if summaries.len() > MAX_META_ENTRIES {
                anyhow::bail!(
                    "peer sent {} summaries — over the {MAX_META_ENTRIES} entry cap; refusing",
                    summaries.len()
                );
            }
            summaries
        }
        other => anyhow::bail!("expected Summaries, got {other:?}"),
    };

    // 0.5.3: exchange CRDT state vectors (only between capable peers — a
    // 0.5.2 peer would read this frame as a protocol error).
    let peer_states: std::collections::HashMap<spidernotes_core::Uuid, spidernotes_core::crdt::NoteState> =
        if peer_crdt {
            ss.send_frame(
                &Msg::CrdtState {
                    notes: vault.crdt_state_frame(),
                }
                .encode(),
            )
            .await?;
        match Msg::decode(&ss.recv_frame().await?)? {
            Msg::CrdtState { notes } => {
                // 0.6.0 (M3/M4): a named refusal, never a silent truncation
                if notes.len() > MAX_META_ENTRIES {
                    anyhow::bail!(
                        "peer sent {} CRDT states — over the {MAX_META_ENTRIES} entry cap; refusing",
                        notes.len()
                    );
                }
                notes.into_iter().map(|n| (n.uuid, n)).collect()
            }
            other => anyhow::bail!("expected CrdtState, got {other:?}"),
        }
        } else {
            std::collections::HashMap::new()
        };

    // heal stale merge bases before anything else: byte-identical content on
    // both sides is the newest shared version by definition
    vault.reconcile_bases(&their_summaries);
    // a "keep ours" resolution is propagated once the peer holds our exact
    // version — from then on the note merges normally again
    vault.clear_forced_adopted(&their_summaries);
    // re-read after the heal: the summaries we stream below must carry the
    // corrected base hashes
    let my_summaries = vault.notes();

    // stream my delta
    // Both sides diverged from the shared base -> send even the OLDER copy,
    // so the peer records the conflict (with content) instead of silently
    // letting its own version win.
    let diverged = vault.diverged_from_base(&their_summaries);
    // asset_delta only when the peer can receive media: to an older peer
    // re-sending a note for missing files would change nothing
    let my_crdt_states = vault.crdt_states();
    let crdt_delta = if peer_crdt {
        crate::protocol::crdt_delta(&my_crdt_states, &peer_states.iter().map(|(u, s)| (*u, s.sv.clone())).collect::<Vec<_>>())
    } else {
        Vec::new()
    };
    let delta = my_delta(&my_summaries, &their_summaries, &diverged, peer_assets, &crdt_delta);
    // P1-7: bound this session's payload. Notes are sent in delta order until
    // the budget is reached (always at least one, so progress is guaranteed);
    // the remainder is sent in a later session, which recomputes the delta
    // from the freshly exchanged summaries.
    let mut sent = 0usize;
    let mut sent_bytes: u64 = 0;
    for s in &delta {
        let (content, assets) = if s.deleted {
            (None, Vec::new())
        } else {
            let c = vault.read(&s.uuid)?.content;
            let a = if peer_assets {
                attach_assets(
                    vault,
                    &s.assets,
                    their_summaries.iter().find(|t| t.uuid == s.uuid),
                )
            } else {
                Vec::new()
            };
            (Some(c), a)
        };
        // 0.5.3: the note's full CRDT state travels with it (the receiver
        // applies it as the content substrate; the markdown `content` stays
        // the conflict-guard input and the 0.5.2 fallback)
        let crdt_state = if peer_crdt && !s.deleted {
            vault.crdt_full_state(&s.uuid)
        } else {
            None
        };
        let crdt_len: u64 = crdt_state.as_ref().map(|c| c.len() as u64).unwrap_or(0);
        let payload: u64 = content
            .as_ref()
            .map(|c| c.len() as u64)
            .unwrap_or(0)
            + crdt_len
            + assets.iter().map(|a| a.b64.len() as u64).sum::<u64>();
        if !fits_in_session(sent, sent_bytes, payload, max_payload) {
            break; // budget reached: the rest goes in the next session
        }
        if let Some(c) = &content {
            if peer_will_adopt(s, their_summaries.iter().find(|t| t.uuid == s.uuid), &diverged) {
                vault.set_base(&s.uuid, c)?;
            }
            // 0.5.4: the peer's advertised state vector is a STRICT
            // subset of ours — the peer will adopt our full state this
            // session, so (our content, our SV) is the verified convergence
            // point to merge the NEXT exchange against (a sender-only
            // device otherwise has no shared record and falls back to the
            // stale seed, turning a clean disjoint merge into a conflict).
            if peer_crdt {
                if let (Some(their), Some((_, my_sv))) = (
                    peer_states.get(&s.uuid),
                    my_crdt_states.iter().find(|(u, _)| *u == s.uuid),
                ) {
                    if spidernotes_core::crdt::sv_subset(&their.sv, my_sv)
                        && !spidernotes_core::crdt::sv_subset(my_sv, &their.sv)
                    {
                        vault.record_outgoing_shared(&s.uuid, &peer_short, c, my_sv);
                    }
                }
            }
        }
        let mut update = s.to_update(content);
        // a "keep ours" resolution travels until the peer adopts it
        update.forced = vault.is_forced(&s.uuid);
        update.crdt = crdt_state;
        if !assets.is_empty() {
            update.assets = Some(assets);
        }
        ss.send_frame(&Msg::Note { update }.encode())
            .await?;
        sent += 1;
        sent_bytes += payload;
    }
    ss.send_frame(&Msg::Done.encode()).await?;
    report.sent = sent;

    // receive peer delta
    // 0.6.0 (M3/M4): mirror the sender's session budget on the receive side
    // — a peer may not push more note content into one session than a
    // legitimate sender would. The first note always lands (the sender's
    // progress guarantee lets a single oversized note through); everything
    // after counts against max_payload. Checked BEFORE applying: a flood
    // must not reach the disk.
    let mut recv_notes = 0usize;
    let mut recv_bytes: u64 = 0;
    loop {
        match Msg::decode(&ss.recv_frame().await?)? {
            Msg::Note { update } => {
                let payload: u64 = update
                    .content
                    .as_ref()
                    .map(|c| c.len() as u64)
                    .unwrap_or(0)
                    + update
                        .crdt
                        .as_ref()
                        .map(|c| c.len() as u64)
                        .unwrap_or(0)
                    + update
                        .assets
                        .as_ref()
                        .map(|a| a.iter().map(|b| b.b64.len() as u64).sum::<u64>())
                        .unwrap_or(0);
                if recv_notes > 0 && recv_bytes + payload > max_payload {
                    anyhow::bail!(
                        "peer {} exceeded the {} byte receive budget ({} bytes in {} notes) — refusing",
                        report.peer_name,
                        max_payload,
                        recv_bytes,
                        recv_notes
                    );
                }
                recv_notes += 1;
                recv_bytes += payload;
                let applied = vault.apply_update_peer(
                    &update,
                    &report.peer_name,
                    peer_states.get(&update.uuid),
                )?;
                report.assets += receive_assets(vault, &update, applied, download_media)?;
                if applied {
                    report.applied += 1;
                } else {
                    report.skipped += 1;
                }
            }
            Msg::Done => break,
            Msg::Error { message } => anyhow::bail!("peer error: {message}"),
            other => anyhow::bail!("unexpected {other:?}"),
        }
    }
    // flush the batched manifest at session end (a long session
    // already flushes every MANIFEST_FLUSH_EVERY mutations)
    vault.flush_manifest();
    (report.rebootstraps, report.crdt_collisions) = vault.take_sync_counters();
    report.peer_legacy = !peer_crdt;
    Ok(report)
}

pub async fn sync_responder<S>(
    stream: S,
    identity: &DeviceIdentity,
    vault: &mut Vault,
    trust: &TrustStore,
    download_media: bool,
    max_payload: u64,
) -> anyhow::Result<SyncReport>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut ss = SecureStream::accept(stream, identity).await?;
    let mut report = SyncReport::default();

    let first = Msg::decode(&ss.recv_frame().await?)?;
    // 0.6 (C1): the claim must be PROVED — see `verify_hello`. The unsigned
    // claim is what let any LAN peer clone a trusted device id and walk off
    // with the vault: in Noise_XK the responder never sees the initiator's
    // transport key, so the signature is the only identity proof this side
    // ever had.
    if let Err(e) = verify_hello(trust, &first) {
        let msg = e.to_string();
        let _ = ss.send_frame(&Msg::Error { message: msg.clone() }.encode()).await;
        anyhow::bail!("Hello rejected: {msg}");
    }
    let (peer_assets, peer_crdt, peer_device) = match first {
        Msg::Hello { device, name, hlc, assets, crdt, .. } => {
            warn_clock_skew(&name, &hlc);
            report.peer_name = name;
            (assets, crdt, device)
        }
        other => anyhow::bail!("expected Hello, got {other:?}"),
    };
    // shared-record key: the peer's 16-char short id (HLC.device)
    let peer_short = short_device_id(&peer_device);
    let ack_hlc = hello_hlc(vault);
    let (ack_key_hex, ack_sig_hex) = signed_hello_fields(identity, &ack_hlc, download_media, true);
    ss.send_frame(
        &Msg::HelloAck {
            device: identity.id.clone(),
            name: identity.name.clone(),
            hlc: ack_hlc,
            assets: download_media,
            crdt: true,
            x25519_pub: ack_key_hex,
            sig: ack_sig_hex,
        }
        .encode(),
    )
    .await?;

    let their_summaries = match Msg::decode(&ss.recv_frame().await?)? {
        Msg::Summaries { summaries } => {
            // 0.6.0 (M3/M4): a named refusal, never a silent truncation
            if summaries.len() > MAX_META_ENTRIES {
                anyhow::bail!(
                    "peer sent {} summaries — over the {MAX_META_ENTRIES} entry cap; refusing",
                    summaries.len()
                );
            }
            summaries
        }
        other => anyhow::bail!("expected Summaries, got {other:?}"),
    };
    // heal stale merge bases before computing (and sending) anything: the
    // summaries we stream must carry the corrected base hashes
    vault.reconcile_bases(&their_summaries);
    // a "keep ours" resolution is propagated once the peer holds our exact
    // version — from then on the note merges normally again
    vault.clear_forced_adopted(&their_summaries);
    let my_summaries = vault.notes();
    // 0.6.0 (M3/M4): our own frame must fit the cap we enforce on peers —
    // fail here with a clear local error instead of letting the peer refuse
    // the session.
    if my_summaries.len() > MAX_META_ENTRIES {
        anyhow::bail!(
            "vault holds {} notes — over the {MAX_META_ENTRIES} entry sync cap",
            my_summaries.len()
        );
    }
    ss.send_frame(
        &Msg::Summaries {
            summaries: my_summaries.clone(),
        }
        .encode(),
    )
    .await?;
    // 0.5.3: exchange CRDT state vectors (only between capable peers, and
    // AFTER both summaries are on the wire — the initiator does the same).
    let peer_states: std::collections::HashMap<spidernotes_core::Uuid, spidernotes_core::crdt::NoteState> =
        if peer_crdt {
            let peer_notes = match Msg::decode(&ss.recv_frame().await?)? {
                Msg::CrdtState { notes } => {
                    // 0.6.0 (M3/M4): a named refusal, never a silent truncation
                    if notes.len() > MAX_META_ENTRIES {
                        anyhow::bail!(
                            "peer sent {} CRDT states — over the {MAX_META_ENTRIES} entry cap; refusing",
                            notes.len()
                        );
                    }
                    notes
                }
                other => anyhow::bail!("expected CrdtState, got {other:?}"),
            };
            ss.send_frame(
                &Msg::CrdtState {
                    notes: vault.crdt_state_frame(),
                }
                .encode(),
            )
            .await?;
            peer_notes.into_iter().map(|n| (n.uuid, n)).collect()
        } else {
            std::collections::HashMap::new()
        };

    // stream my delta (same rules as in sync_initiator: LWW winners plus
    // diverged versions, so conflicts are recorded on both sides)
    let diverged = vault.diverged_from_base(&their_summaries);
    let my_crdt_states = vault.crdt_states();
    let crdt_delta = if peer_crdt {
        crate::protocol::crdt_delta(&my_crdt_states, &peer_states.iter().map(|(u, s)| (*u, s.sv.clone())).collect::<Vec<_>>())
    } else {
        Vec::new()
    };
    let delta = my_delta(&my_summaries, &their_summaries, &diverged, peer_assets, &crdt_delta);
    // P1-7: same per-session payload bound as in sync_initiator (see there).
    let mut sent = 0usize;
    let mut sent_bytes: u64 = 0;
    for s in &delta {
        let (content, assets) = if s.deleted {
            (None, Vec::new())
        } else {
            let c = vault.read(&s.uuid)?.content;
            let a = if peer_assets {
                attach_assets(
                    vault,
                    &s.assets,
                    their_summaries.iter().find(|t| t.uuid == s.uuid),
                )
            } else {
                Vec::new()
            };
            (Some(c), a)
        };
        // 0.5.3: the note's full CRDT state travels with it (see the
        // initiator for the reasoning)
        let crdt_state = if peer_crdt && !s.deleted {
            vault.crdt_full_state(&s.uuid)
        } else {
            None
        };
        let crdt_len: u64 = crdt_state.as_ref().map(|c| c.len() as u64).unwrap_or(0);
        let payload: u64 = content
            .as_ref()
            .map(|c| c.len() as u64)
            .unwrap_or(0)
            + crdt_len
            + assets.iter().map(|a| a.b64.len() as u64).sum::<u64>();
        if !fits_in_session(sent, sent_bytes, payload, max_payload) {
            break; // budget reached: the rest goes in the next session
        }
        if let Some(c) = &content {
            if peer_will_adopt(s, their_summaries.iter().find(|t| t.uuid == s.uuid), &diverged) {
                vault.set_base(&s.uuid, c)?;
            }
            // 0.5.4: the peer's advertised state vector is a STRICT
            // subset of ours — the peer will adopt our full state this
            // session, so (our content, our SV) is the verified convergence
            // point to merge the NEXT exchange against (a sender-only
            // device otherwise has no shared record and falls back to the
            // stale seed, turning a clean disjoint merge into a conflict).
            if peer_crdt {
                if let (Some(their), Some((_, my_sv))) = (
                    peer_states.get(&s.uuid),
                    my_crdt_states.iter().find(|(u, _)| *u == s.uuid),
                ) {
                    if spidernotes_core::crdt::sv_subset(&their.sv, my_sv)
                        && !spidernotes_core::crdt::sv_subset(my_sv, &their.sv)
                    {
                        vault.record_outgoing_shared(&s.uuid, &peer_short, c, my_sv);
                    }
                }
            }
        }
        let mut update = s.to_update(content);
        // a "keep ours" resolution travels until the peer adopts it
        update.forced = vault.is_forced(&s.uuid);
        update.crdt = crdt_state;
        if !assets.is_empty() {
            update.assets = Some(assets);
        }
        ss.send_frame(&Msg::Note { update }.encode())
            .await?;
        sent += 1;
        sent_bytes += payload;
    }
    ss.send_frame(&Msg::Done.encode()).await?;
    report.sent = sent;

    // 0.6.0 (M3/M4): mirror the sender's session budget on the receive side
    // (see sync_initiator for the full reasoning).
    let mut recv_notes = 0usize;
    let mut recv_bytes: u64 = 0;
    loop {
        match Msg::decode(&ss.recv_frame().await?)? {
            Msg::Note { update } => {
                let payload: u64 = update
                    .content
                    .as_ref()
                    .map(|c| c.len() as u64)
                    .unwrap_or(0)
                    + update
                        .crdt
                        .as_ref()
                        .map(|c| c.len() as u64)
                        .unwrap_or(0)
                    + update
                        .assets
                        .as_ref()
                        .map(|a| a.iter().map(|b| b.b64.len() as u64).sum::<u64>())
                        .unwrap_or(0);
                if recv_notes > 0 && recv_bytes + payload > max_payload {
                    anyhow::bail!(
                        "peer {} exceeded the {} byte receive budget ({} bytes in {} notes) — refusing",
                        report.peer_name,
                        max_payload,
                        recv_bytes,
                        recv_notes
                    );
                }
                recv_notes += 1;
                recv_bytes += payload;
                let applied = vault.apply_update_peer(
                    &update,
                    &report.peer_name,
                    peer_states.get(&update.uuid),
                )?;
                report.assets += receive_assets(vault, &update, applied, download_media)?;
                if applied {
                    report.applied += 1;
                } else {
                    report.skipped += 1;
                }
            }
            Msg::Done => break,
            Msg::Error { message } => anyhow::bail!("peer error: {message}"),
            other => anyhow::bail!("unexpected {other:?}"),
        }
    }
    // flush the batched manifest at session end (a long session
    // already flushes every MANIFEST_FLUSH_EVERY mutations)
    vault.flush_manifest();
    (report.rebootstraps, report.crdt_collisions) = vault.take_sync_counters();
    report.peer_legacy = !peer_crdt;
    Ok(report)
}

/// Initiator-side sync with a hard cap and a human-readable error. Without
/// the cap a peer that accepts but never answers (its responder was rejected
/// because it is busy, and a relay session does not surface that as EOF)
/// would block the caller — and, with the sync gate held, every save behind
/// it — forever.
///
/// A "busy" error (see [`is_busy_error`]) means the peer is mid-sync with
/// someone else; the peer answered fast and on purpose, so a short retry is
/// safe and usually succeeds.
pub async fn capped_initiator<S>(
    stream: S,
    identity: &DeviceIdentity,
    trust: &TrustStore,
    remote_pub: [u8; 32],
    vault: &mut Vault,
    timeout: Duration,
    download_media: bool,
) -> Result<SyncReport, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match tokio::time::timeout(
        timeout,
        sync_initiator(
            stream,
            identity,
            trust,
            remote_pub,
            vault,
            download_media,
            DEFAULT_MAX_SESSION_PAYLOAD,
        ),
    )
    .await
    {
        Ok(r) => r.map_err(|e| format!("sync failed: {e}")),
        Err(_) => Err(format!("sync timed out after {timeout:?}")),
    }
}

/// Responder-side sync with a hard cap and a human-readable error (same
/// reasoning as [`capped_initiator`]).
pub async fn capped_responder<S>(
    stream: S,
    identity: &DeviceIdentity,
    vault: &mut Vault,
    trust: &TrustStore,
    timeout: Duration,
    download_media: bool,
) -> Result<SyncReport, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match tokio::time::timeout(
        timeout,
        sync_responder(
            stream,
            identity,
            vault,
            trust,
            download_media,
            DEFAULT_MAX_SESSION_PAYLOAD,
        ),
    )
    .await
    {
        Ok(r) => r.map_err(|e| format!("sync failed: {e}")),
        Err(_) => Err(format!("sync timed out after {timeout:?}")),
    }
}

/// Busy rejection for an incoming session. A dropped relay session is NOT
/// visible to the peer as EOF, so silently returning would leave the peer's
/// initiator blocked until its timeout. Complete the Noise handshake and
/// answer with a protocol error instead: the peer fails in milliseconds with
/// a "busy" error and can retry on its next round.
pub async fn reject_busy<S>(stream: S, identity: &DeviceIdentity) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Ok(mut ss) = SecureStream::accept(stream, identity).await else {
        return Ok(()); // the peer already went away; nothing to tell it
    };
    ss.send_frame(
        &Msg::Error {
            message: "device busy — sync again in a moment".to_string(),
        }
        .encode(),
    )
    .await
    .map_err(|e| format!("busy reject failed: {e}"))
}

/// True when an error string carries a peer's "busy" rejection
/// (safe to retry after a short stagger).
pub fn is_busy_error(e: &str) -> bool {
    e.contains("busy")
}

/// Spawn the responder side for a given connection (used by tests and the app).
pub fn spawn_responder(
    stream: TcpStream,
    identity: DeviceIdentity,
    mut vault: Vault,
    trust: TrustStore,
    download_media: bool,
) -> tokio::task::JoinHandle<anyhow::Result<SyncReport>> {
      tokio::spawn(async move {
        sync_responder(
            stream,
            &identity,
            &mut vault,
            &trust,
            download_media,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SyncListener;
    use spidernotes_core::{DeviceIdentity, Hlc, NoteUpdate, Vault};
    use std::net::SocketAddr;
    use uuid::Uuid;

    struct Env {
        dir: std::path::PathBuf,
    }
    impl Env {
        fn new(name: &str) -> (Self, Vault) {
            let dir = std::env::temp_dir().join(format!(
                "spidernotes-p2p-{}-{}",
                name,
                Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let dev = DeviceIdentity::generate(name).unwrap();
            let vault = Vault::open(&dir, dev).unwrap();
            (Self { dir }, vault)
        }
    }
    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

   async fn sync_once(
    a: &mut Vault,
    b: &mut Vault,
) -> (SyncReport, SyncReport, Vault) {
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let identity_a = a.device().clone();
        let identity_b = b.device().clone();
        let pub_b = identity_b.x25519_public;
        let b_clone = b.clone();
        // B is the responder: it must trust A for the sync to proceed.
        let trust_b = TrustStore::memory();
        trust_b.add(&identity_a.id, &identity_a.name).unwrap();
        // 0.6 (C1): the initiator verifies the HelloAck under the claimed
        // id — it must trust B too.
        let trust_a = TrustStore::memory();
        trust_a.add(&identity_b.id, &identity_b.name).unwrap();

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut b = b_clone;
            let report = sync_responder(
                stream,
                &identity_b,
                &mut b,
                &trust_b,
                true,
                DEFAULT_MAX_SESSION_PAYLOAD,
            )
            .await;
            (report, b)
        });

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let report_a = sync_initiator(
        tokio::net::TcpStream::connect(addr).await.unwrap(),
        &identity_a,
        &trust_a,
        pub_b,
        a,
        true,
        DEFAULT_MAX_SESSION_PAYLOAD,
    )
    .await
    .unwrap();
    let (r, b) = server_task.await.unwrap();
    let report_b = r.unwrap();
    (report_a, report_b, b)
}

    // Like sync_once but with per-side "download media" flags, so tests can
    // exercise the media-sync toggle.
    async fn sync_once_flags(
        a: &mut Vault,
        b: &mut Vault,
        dl_a: bool,
        dl_b: bool,
    ) -> (SyncReport, SyncReport, Vault) {
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let identity_a = a.device().clone();
        let identity_b = b.device().clone();
        let pub_b = identity_b.x25519_public;
        let b_clone = b.clone();
        let trust_b = TrustStore::memory();
        trust_b.add(&identity_a.id, &identity_a.name).unwrap();
        let trust_a = TrustStore::memory();
        trust_a.add(&identity_b.id, &identity_b.name).unwrap();

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut b = b_clone;
            let report = sync_responder(
                stream,
                &identity_b,
                &mut b,
                &trust_b,
                dl_b,
                DEFAULT_MAX_SESSION_PAYLOAD,
            )
            .await;
            (report, b)
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let report_a = sync_initiator(
            tokio::net::TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            pub_b,
            a,
            dl_a,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await
        .unwrap();
        let (r, b) = server_task.await.unwrap();
        let report_b = r.unwrap();
        (report_a, report_b, b)
    }

    #[tokio::test]
    async fn two_vaults_converge() {
        // Round 1: A has shared.md + only-a.md; B has only-b.md
        let (env_a, mut vault_a) = Env::new("a");
        let shared = vault_a
            .write("shared.md", "base one\nbase two\nbase three")
            .unwrap();
        vault_a.write("only-a.md", "A only").unwrap();
        let (env_b, mut vault_b) = Env::new("b");
        vault_b.write("only-b.md", "B only").unwrap();

        let (_ra, _rb, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        // all three notes on both sides, shared.md has A's uuid
        assert_eq!(vault_a.live_notes().len(), 3);
        assert_eq!(vault_b.live_notes().len(), 3);
        let shared_on_b = vault_b
            .live_notes()
            .into_iter()
            .find(|s| s.path == "shared.md")
            .unwrap();
        assert_eq!(shared_on_b.uuid, shared.uuid);

        // Round 2: both edit DISJOINT lines of shared.md -> three-way merge
        // combines them on both sides (no LWW loss, no conflict). One
        // exchange is not enough to converge: the merge result must travel
        // back, so a second exchange follows.
        vault_a.write("shared.md", "base one\nA two\nbase three").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_b.write("shared.md", "base one\nbase two\nB three").unwrap();

        let (_ra2, _rb2, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        for v in [&vault_a, &vault_b] {
            assert!(v.conflicts().is_empty(), "disjoint edits must not conflict");
        }
        let (_ra3, _rb3, _vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        let content_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert!(
            content_b.contains("A two") && content_b.contains("B three"),
            "both edits must survive the merge: {content_b}"
        );
        let content_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        assert!(
            content_a.contains("A two") && content_a.contains("B three"),
            "both edits must survive the merge: {content_a}"
        );
    }

    #[tokio::test]
    async fn overlapping_edits_conflict_without_silent_loss() {
        // Both sides rewrite the same (single-line) note: a genuine
        // overlap. Neither version may be dropped — each side keeps its own
        // live and records the peer's version as a conflict.
        let (env_a, mut vault_a) = Env::new("ov-a");
        let shared = vault_a.write("shared.md", "old line").unwrap();
        let (env_b, mut vault_b) = Env::new("ov-b");

        let (_ra, _rb, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        assert_eq!(
            vault_b.get(&shared.uuid).map(|s| s.path.clone()),
            Some("shared.md".to_string())
        );

        vault_a.write("shared.md", "A's rewrite").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_b.write("shared.md", "B's rewrite").unwrap();

        let (_ra2, _rb2, vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        // each side keeps its own version live ...
        let content_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        assert!(content_a.contains("A's rewrite"));
        let content_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert!(content_b.contains("B's rewrite"));
        // ... and records the peer's version (named after the peer)
        for (v, peer, other) in [
            (&vault_a, "ov-b", "B's rewrite"),
            (&vault_b, "ov-a", "A's rewrite"),
        ] {
            let cs = v.conflicts();
            assert_eq!(cs.len(), 1, "one pending conflict per side");
            assert_eq!(cs[0].peer_name, peer);
            assert!(
                v.conflict_content(&cs[0].id).unwrap().contains(other),
                "peer's version must be recoverable"
            );
        }
        let _ = env_b;
    }

    #[tokio::test]
    async fn desynced_base_conflicts_on_both_sides_not_silent_lww() {
        // Regression for the v0.5.0 LWW gap over the wire: A's merge base
        // lags behind B's — the state an OLDER app version leaves in an
        // existing vault (it never advanced the sender's base). Both sides
        // then edit the same line: neither side may silently win — each must
        // keep its own version live and record the peer's as a conflict
        // (always ask when the common ancestor is unverified).
        let (env_a, mut vault_a) = Env::new("desync-a");
        let shared = vault_a.write("shared.md", "l1\nl2\nl3").unwrap();
        let (env_b, mut vault_b) = Env::new("desync-b");
        let (_ra, _rb, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        let v0_file = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();

        // A edits; B adopts (B's base becomes A's edit, A's base advances too
        // — then we rewind A's base to simulate the old binary's vault).
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_a.write("shared.md", "l1\nA2\nl3").unwrap();
        let (_ra2, _rb2, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        vault_a.set_base(&shared.uuid, &v0_file).unwrap();
        assert_ne!(
            vault_a.get(&shared.uuid).unwrap().base_hash,
            vault_b.get(&shared.uuid).unwrap().base_hash,
            "precondition: the bases must disagree"
        );

        // Both sides edit the SAME line (differently) on top of A's edit.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_a.write("shared.md", "l1\nA2x\nl3").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_b.write("shared.md", "l1\nB2\nl3").unwrap();

        let (_ra3, _rb3, vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        // each side keeps its own version live ...
        let content_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        assert!(content_a.contains("A2x"), "A's version must stay live");
        let content_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert!(content_b.contains("B2"), "B's version must stay live");
        // ... and each records the peer's version as a conflict (both asked)
        for (v, peer, other) in [
            (&vault_a, "desync-b", "B2"),
            (&vault_b, "desync-a", "A2x"),
        ] {
            let cs = v.conflicts();
            assert_eq!(cs.len(), 1, "one pending conflict per side");
            assert_eq!(cs[0].peer_name, peer);
            assert!(
                v.conflict_content(&cs[0].id).unwrap().contains(other),
                "peer's version must be recoverable"
            );
        }
        let _ = env_b;
    }

    #[tokio::test]
    async fn desynced_base_heals_on_sync_and_auto_merge_survives() {
        // The same stale-base desync, but neither side edited after it: the
        // content is byte-identical, so the sync must heal the stale base
        // (reconcile_bases) — and a later DISJOINT edit must auto-merge with
        // no conflict (the pre-existing good behaviour must survive the heal).
        let (env_a, mut vault_a) = Env::new("heal-a");
        let shared = vault_a.write("shared.md", "l1\nl2\nl3\nl4").unwrap();
        let (env_b, mut vault_b) = Env::new("heal-b");
        let (_ra, _rb, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        let v0_file = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();

        // A edits; B adopts; then rewind A's base (old-binary desync).
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_a.write("shared.md", "l1\nA2\nl3\nl4").unwrap();
        let (_ra2, _rb2, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        vault_a.set_base(&shared.uuid, &v0_file).unwrap();

        // Heal sync: content is identical on both sides -> A's stale base is
        // advanced to the shared content.
        let (_ra3, _rb3, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        assert_eq!(
            vault_a.get(&shared.uuid).unwrap().base_hash,
            vault_b.get(&shared.uuid).unwrap().base_hash,
            "the stale base must be healed"
        );

        // Disjoint edits on both sides -> three-way merge on both sides of
        // the SAME session, no conflict.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_a.write("shared.md", "L1\nA2\nl3\nl4").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_b.write("shared.md", "l1\nA2\nl3\nL4").unwrap();
        let (_ra4, _rb4, vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        for v in [&vault_a, &vault_b] {
            assert!(v.conflicts().is_empty(), "disjoint edits must not conflict");
        }
        for env in [&env_a, &env_b] {
            let c = std::fs::read_to_string(env.dir.join("shared.md")).unwrap();
            assert!(c.contains("L1") && c.contains("L4") && c.contains("A2"), "{c}");
        }
        let _ = env_b;
    }

    #[tokio::test]
    async fn keep_ours_propagates_verbatim_to_peer() {
        // A and B edit the same line -> conflict on both sides. A resolves
        // "keep ours": the next sync pushes A's version to B VERBATIM (B's
        // own edit is dropped by the decision, not merged back in) and B
        // ends with no conflict. A later DISJOINT edit must auto-merge
        // normally (the forced flag clears once the peer holds our version).
        let (env_a, mut vault_a) = Env::new("force-a");
        let shared = vault_a.write("shared.md", "l1\nl2\nl3").unwrap();
        let (env_b, mut vault_b) = Env::new("force-b");
        let (_ra, _rb, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;

        // both sides edit the SAME line -> a conflict on each side
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_a.write("shared.md", "l1\nA2\nl3").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_b.write("shared.md", "l1\nB2\nl3").unwrap();
        let (_ra2, _rb2, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        for v in [&vault_a, &vault_b] {
            assert_eq!(v.conflicts().len(), 1, "precondition: one conflict per side");
        }

        // A resolves with "keep ours"
        let cid = vault_a.conflicts()[0].id.clone();
        vault_a.resolve_conflict_keep_ours(&cid).unwrap();
        assert!(vault_a.is_forced(&shared.uuid), "the resolution must be marked forced");

        // the next sync pushes A's version to B verbatim
        let (_ra3, _rb3, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        let content_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert!(content_b.contains("A2"), "B must adopt A's version: {content_b}");
        assert!(!content_b.contains("B2"), "B's rejected edit must not be merged back in");
        assert!(
            vault_b.conflicts().is_empty(),
            "B must not be asked again about the resolved conflict"
        );

        // the force flag clears once B's summary holds A's exact version ...
        let (_ra4, _rb4, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        assert!(
            !vault_a.is_forced(&shared.uuid),
            "after B adopts the version the note must merge normally again"
        );

        // ... and a disjoint edit auto-merges on both sides, no conflict
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_a.write("shared.md", "L1\nA2\nl3").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_b.write("shared.md", "l1\nA2\nl3\nL4").unwrap();
        let (_ra5, _rb5, vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        for env in [&env_a, &env_b] {
            let c = std::fs::read_to_string(env.dir.join("shared.md")).unwrap();
            assert!(c.contains("L1") && c.contains("L4") && c.contains("A2"), "disjoint edits must merge: {c}");
        }
        assert!(vault_a.conflicts().is_empty(), "no conflict on A");
        assert!(vault_b.conflicts().is_empty(), "no conflict on B");
        let _ = env_b;
    }

    #[tokio::test]
    async fn deletion_propagates() {
        let (_env_a, mut vault_a) = Env::new("del-a");
        let s = vault_a.write("doomed.md", "bye").unwrap();

        let (env_b, mut vault_b) = Env::new("del-b");
        // B already has the note (same uuid/hlc as A had)
        let _ = vault_b
            .apply_update(&s.to_update(Some("bye".into())), "a");

        vault_a.delete(&s.uuid).unwrap();

        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let identity_a = vault_a.device().clone();
        let identity_b = vault_b.device().clone();
        let pub_b = identity_b.x25519_public;
        let trust_b = TrustStore::memory();
        trust_b.add(&identity_a.id, &identity_a.name).unwrap();
        let trust_a = TrustStore::memory();
        trust_a.add(&identity_b.id, &identity_b.name).unwrap();

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let report = sync_responder(
                stream,
                &identity_b,
                &mut vault_b,
                &trust_b,
                true,
                DEFAULT_MAX_SESSION_PAYLOAD,
            )
            .await;
            (report, vault_b)
        });
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let _ = sync_initiator(
            tokio::net::TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            pub_b,
            &mut vault_a,
            true,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await
        .unwrap();
        let (r, vault_b) = server_task.await.unwrap();
        r.unwrap();

        let on_b = vault_b.get(&s.uuid).unwrap();
        assert!(on_b.deleted);
        assert!(!env_b.dir.join("doomed.md").exists());
    }

    #[tokio::test]
    async fn move_note_propagates_and_old_file_vanishes() {
        // A moves a note into a folder. B must end up with the note at the
        // NEW path, the old file removed, and — critically — a rescan (vault
        // re-open) must not resurrect the old path from the leftover file.
        let (env_a, mut vault_a) = Env::new("mv-a");
        let s = vault_a.write("x.md", "v1").unwrap();
        let (env_b, mut vault_b) = Env::new("mv-b");
        let (_ra, _rb, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        assert_eq!(vault_b.get(&s.uuid).unwrap().path, "x.md");

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        vault_a.rename(&s.uuid, "work/x.md", None).unwrap();

        let (_ra2, _rb2, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        assert_eq!(vault_b.get(&s.uuid).unwrap().path, "work/x.md");
        assert!(!env_b.dir.join("x.md").exists(), "old file must vanish on receiver");
        assert!(env_b.dir.join("work/x.md").exists());

        vault_b.scan_and_repair().unwrap();
        assert_eq!(
            vault_b.get(&s.uuid).unwrap().path,
            "work/x.md",
            "rescan must not resurrect the old path"
        );
        let _ = env_a;
    }

    #[tokio::test]
    async fn folder_delete_propagates() {
        let (env_a, mut vault_a) = Env::new("fd-a");
        let s = vault_a.write("f/a.md", "A").unwrap();
        let (env_b, mut vault_b) = Env::new("fd-b");
        let (_ra, _rb, mut vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        assert_eq!(vault_b.get(&s.uuid).unwrap().path, "f/a.md");

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let deleted = vault_a.delete_folder("f").unwrap();
        assert_eq!(deleted.len(), 1);

        let (_ra2, _rb2, vault_b) = sync_once(&mut vault_a, &mut vault_b).await;
        assert!(vault_b.get(&s.uuid).unwrap().deleted);
        assert!(!env_b.dir.join("f/a.md").exists());
        // the emptied dir is kept on the receiver (empty folders are
        // local state and are not pruned automatically)
        assert!(env_b.dir.join("f").exists(), "emptied dir must stay");
        let _ = env_a;
    }

    #[tokio::test]
    async fn untrusted_peer_rejected() {
        let (_env_a, mut vault_a) = Env::new("untr-a");
        vault_a.write("secret.md", "top secret").unwrap();
        let (env_b, mut vault_b) = Env::new("untr-b");
        vault_b.write("b-only.md", "B").unwrap();
        let before = vault_b.live_notes().len();

        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let identity_a = vault_a.device().clone();
        let identity_b = vault_b.device().clone();
        let pub_b = identity_b.x25519_public;
        // B does NOT trust A. (A trusts B — the rejection below is B's.)
        let trust_b = TrustStore::memory();
        let trust_a = TrustStore::memory();
        trust_a.add(&identity_b.id, &identity_b.name).unwrap();

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let report = sync_responder(
                stream,
                &identity_b,
                &mut vault_b,
                &trust_b,
                true,
                DEFAULT_MAX_SESSION_PAYLOAD,
            )
            .await;
            (report, vault_b)
        });
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let res_a = sync_initiator(
            tokio::net::TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            pub_b,
            &mut vault_a,
            true,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await;
        let (res_b, vault_b) = server_task.await.unwrap();

        // Both sides must fail.
        assert!(res_a.is_err(), "initiator should be rejected");
        assert!(res_b.is_err(), "responder should reject untrusted peer");
        // B's vault must be unchanged: no note from A leaked in.
        assert_eq!(vault_b.live_notes().len(), before);
        assert!(vault_b.live_notes().iter().all(|n| n.path != "secret.md"));
        let _ = env_b;
    }

    #[tokio::test]
    async fn initiator_fails_fast_when_peer_rejects() {
        // Regression for the cross-device gate deadlock: the responder now
        // rejects a connection (closes the socket) when a local sync holds
        // the gate. The initiator — which holds the local gate for the whole
        // exchange — must observe that as a prompt, clean error, never hang.
        let (env_a, mut vault_a) = Env::new("reject-a");
        let identity_a = vault_a.device().clone();

        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();

        // The "peer" accepts and immediately drops the connection (rejection).
        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            drop(stream);
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let trust_a = TrustStore::memory();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            sync_initiator(
                tokio::net::TcpStream::connect(addr).await.unwrap(),
                &identity_a,
                &trust_a,
                [0u8; 32], // key value irrelevant: the point is the EOF
                &mut vault_a,
                true,
                DEFAULT_MAX_SESSION_PAYLOAD,
            ),
        )
        .await;
        server_task.await.unwrap();

      assert!(
            matches!(res, Ok(Err(_))),
            "initiator must get a prompt error when the peer closes; got: {res:?}",
        );
        let _ = env_a;
    }

    #[tokio::test]
    async fn media_file_syncs_with_note_and_converges() {
        // A creates a note that references a media file; B gets the note AND
        // the file. A second sync must transfer nothing (already converged).
        let (env_a, mut vault_a) = Env::new("media-a");
        std::fs::create_dir_all(env_a.dir.join(".assets")).unwrap();
        std::fs::write(env_a.dir.join(".assets/photo.png"), b"imagedata").unwrap();
        let s = vault_a
            .write("pic.md", "# pic\n![p](.assets/photo.png)")
            .unwrap();
        assert_eq!(s.assets.len(), 1, "summary must list the referenced asset");
        let (env_b, mut vault_b) = Env::new("media-b");

        let (ra, _rb, mut vault_b) = sync_once_flags(&mut vault_a, &mut vault_b, true, true).await;
        assert_eq!(ra.assets, 0, "A has nothing to receive");
        // the note arrived with the file
        assert!(env_b.dir.join(".assets/photo.png").exists());
        assert_eq!(
            std::fs::read(env_b.dir.join(".assets/photo.png")).unwrap(),
            b"imagedata"
        );
        let on_b = vault_b.get(&s.uuid).unwrap();
        assert_eq!(
            on_b.assets, s.assets,
            "receiver's summary must list the same asset"
        );

        // converged: a re-sync transfers no notes and no assets
        let (ra2, rb2, vault_b) = sync_once_flags(&mut vault_a, &mut vault_b, true, true).await;
        assert_eq!(ra2.sent, 0, "no note re-send when converged");
        assert_eq!(rb2.sent, 0);
        assert_eq!(ra2.assets, 0);
        assert_eq!(rb2.assets, 0);
        let _ = vault_b;
    }

    #[tokio::test]
    async fn media_respects_download_toggle_and_catches_up() {
        // B starts with media download OFF: it gets the note but not the
        // file. After flipping ON, the next sync delivers the file (the note
        // is re-sent purely because the asset lists differ).
        let (env_a, mut vault_a) = Env::new("tmedia-a");
        std::fs::create_dir_all(env_a.dir.join(".assets")).unwrap();
        std::fs::write(env_a.dir.join(".assets/v.mp4"), b"videodata").unwrap();
        let s = vault_a
            .write("vid.md", "# vid\n![v](.assets/v.mp4)")
            .unwrap();
        let (_env_b, mut vault_b) = Env::new("tmedia-b");

        // round 1: B refuses media
        let (_ra, rb, mut vault_b) =
            sync_once_flags(&mut vault_a, &mut vault_b, true, false).await;
        assert_eq!(rb.applied, 1, "the note itself is still synced");
        assert!(
            !vault_b.root().join(".assets/v.mp4").exists(),
            "media must NOT be stored while the toggle is off"
        );
        assert!(
            vault_b.get(&s.uuid).unwrap().assets.is_empty(),
            "receiver summary lists no asset it does not have"
        );

        // round 2: B enables media -> the file catches up
        let (_ra2, _rb2, vault_b) =
            sync_once_flags(&mut vault_a, &mut vault_b, true, true).await;
        assert!(
            vault_b.root().join(".assets/v.mp4").exists(),
            "media must arrive once the toggle is on"
        );
        let on_b = vault_b.get(&s.uuid).unwrap();
        assert_eq!(on_b.assets, s.assets, "asset lists must converge");
    }

    // Like sync_once but with an explicit per-session payload budget, so a
    // test can force a large delta to be split across several sessions.
    async fn sync_once_budgeted(
        a: &mut Vault,
        b: &mut Vault,
        max_payload: u64,
    ) -> (SyncReport, SyncReport, Vault) {
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let identity_a = a.device().clone();
        let identity_b = b.device().clone();
        let pub_b = identity_b.x25519_public;
        let b_clone = b.clone();
        let trust_b = TrustStore::memory();
        trust_b.add(&identity_a.id, &identity_a.name).unwrap();
        let trust_a = TrustStore::memory();
        trust_a.add(&identity_b.id, &identity_b.name).unwrap();

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut b = b_clone;
            let report = sync_responder(
                stream,
                &identity_b,
                &mut b,
                &trust_b,
                true,
                max_payload,
            )
            .await;
            (report, b)
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let report_a = sync_initiator(
            tokio::net::TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            pub_b,
            a,
            true,
            max_payload,
        )
        .await
        .unwrap();
        let (r, b) = server_task.await.unwrap();
        let report_b = r.unwrap();
        (report_a, report_b, b)
    }

    #[test]
    fn fits_in_session_respects_budget_and_always_progresses() {
        // the first note is always sent, even if it alone exceeds the budget
        // (progress is guaranteed; it still must fit the per-frame cap)
        assert!(fits_in_session(0, 0, 5000, 100));
        // subsequent notes must fit in the remaining budget
        assert!(fits_in_session(1, 10, 20, 100)); // 10 + 20 <= 100
        assert!(!fits_in_session(1, 10, 95, 100)); // 10 + 95 > 100
        assert!(fits_in_session(1, 10, 90, 100)); // exact fit is not "over"
        // a stream of 10/20/30 with budget 45: send 10, 20, stop at 30
        assert!(fits_in_session(0, 0, 10, 45));
        assert!(fits_in_session(1, 10, 20, 45)); // 10 + 20 = 30 <= 45
        assert!(!fits_in_session(2, 30, 30, 45)); // 30 + 30 = 60 > 45
    }

    #[tokio::test]
    async fn large_vault_converges_over_chunked_sessions() {
        // A has four ~2 KiB notes, B has none. With a small per-session
        // payload budget one session cannot carry the whole delta: the sync
        // must split it across sessions and still converge completely
        // (P1-7: a big vault must not starve the sync).
        let (env_a, mut vault_a) = Env::new("chunk-a");
        let (env_b, mut vault_b) = Env::new("chunk-b");
        let filler = "x".repeat(2000); // ~2 KiB of body per note
        for i in 0..4 {
            vault_a
                .write(&format!("note-{i}.md"), &format!("# {i}\n{filler}"))
                .unwrap();
        }
        // ~5 KiB budget: fits two ~2 KiB notes per session, not three
        let budget: u64 = 5000;

        // session 1: only a chunk of the four notes is sent
        let (ra, _rb, mut vault_b) =
            sync_once_budgeted(&mut vault_a, &mut vault_b, budget).await;
        assert!(
            (1..4).contains(&ra.sent),
            "a chunked session must send SOME but not ALL four notes (sent {})",
            ra.sent
        );
        assert!(
            vault_b.live_notes().len() < 4,
            "after one chunked session B must not yet have all notes"
        );

        // keep syncing until the delta drains (at least one note per session,
        // so a handful of sessions suffices)
        for _ in 0..5 {
            let (ra, _rb, vb) =
                sync_once_budgeted(&mut vault_a, &mut vault_b, budget).await;
            vault_b = vb;
            if ra.sent == 0 {
                break; // nothing left to send: converged
            }
        }
        assert_eq!(vault_a.live_notes().len(), 4);
        assert_eq!(vault_b.live_notes().len(), 4, "all four notes must arrive");
        for i in 0..4 {
            let name = format!("note-{i}.md");
            let content_a = std::fs::read_to_string(env_a.dir.join(&name)).unwrap();
            let content_b = std::fs::read_to_string(env_b.dir.join(&name)).unwrap();
            assert_eq!(content_a, content_b, "{name} content must match");
        }
    }

    // ---------------------------------------------------------------------
    // 0.5.3 CRDT mesh tests: multi-device convergence the old LWW+base
    // model could not give (arbitrary sync order, offline catch-up,
    // order-independent results).
    // ---------------------------------------------------------------------

    /// Sync two vaults in place (bidirectional one session). Lets a test
    /// drive a MESH of three or more devices: `sync_pair(a,b); sync_pair(b,c);`
    async fn sync_pair(a: &mut Vault, b: &mut Vault) {
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let identity_a = a.device().clone();
        let identity_b = b.device().clone();
        let pub_b = identity_b.x25519_public;
        let b_clone = b.clone();
        let trust_b = TrustStore::memory();
        trust_b.add(&identity_a.id, &identity_a.name).unwrap();
        let trust_a = TrustStore::memory();
        trust_a.add(&identity_b.id, &identity_b.name).unwrap();

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut b = b_clone;
            let report = sync_responder(
                stream,
                &identity_b,
                &mut b,
                &trust_b,
                true,
                DEFAULT_MAX_SESSION_PAYLOAD,
            )
            .await;
            (report, b)
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let _ra = sync_initiator(
            tokio::net::TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            pub_b,
            a,
            true,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await
        .unwrap();
        let (rb, b_updated) = server_task.await.unwrap();
        rb.unwrap();
        *b = b_updated;
    }

    /// The note body with the YAML frontmatter block (and its blank
    /// separator line) stripped.
    fn body_of(content: &str) -> String {
        let lines: Vec<&str> = content.split('\n').collect();
        if lines.first() == Some(&"---") {
            if let Some(close) = lines[1..].iter().position(|l| *l == "---") {
                return lines[close + 2..]
                    .join("\n")
                    .trim_start_matches('\n')
                    .to_string();
            }
        }
        content.to_string()
    }

    /// Seed a note on `a` and fan the base out to `b` and `c`.
    async fn seed_mesh(
        a: &mut Vault,
        b: &mut Vault,
        c: &mut Vault,
        base: &str,
    ) {
        a.write("shared.md", base).unwrap();
        sync_pair(a, b).await;
        sync_pair(a, c).await;
    }

    #[tokio::test]
    async fn three_vaults_converge_under_arbitrary_sync_order() {
        // Three devices edit DISJOINT lines of one note from a common base,
        // then sync in a non-star order (B-C, C-A, A-B). Every device must
        // end with the union of the three edits — no conflict, no LWW loss.
        let (env_a, mut a) = Env::new("tri-a");
        let (env_b, mut b) = Env::new("tri-b");
        let (env_c, mut c) = Env::new("tri-c");
        seed_mesh(&mut a, &mut b, &mut c, "l1\nl2\nl3\nl4\nl5").await;

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("shared.md", "L1\nl2\nl3\nl4\nl5").unwrap(); // A: line 1
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("shared.md", "l1\nl2\nM3\nl4\nl5").unwrap(); // B: line 3
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        c.write("shared.md", "l1\nl2\nl3\nl4\nN5").unwrap(); // C: line 5

        sync_pair(&mut b, &mut c).await;
        sync_pair(&mut c, &mut a).await;
        sync_pair(&mut a, &mut b).await;

        let expected = "L1\nl2\nM3\nl4\nN5";
        for v in [&a, &b, &c] {
            assert!(v.conflicts().is_empty(), "disjoint edits must not conflict");
        }
        let full_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        let full_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        let full_c = std::fs::read_to_string(env_c.dir.join("shared.md")).unwrap();
        // byte-identical on every device (same uuid frontmatter, same body)
        assert_eq!(full_a, full_b);
        assert_eq!(full_b, full_c);
        assert_eq!(body_of(&full_a), expected, "the union of all three edits");
    }

    /// The same three disjoint edits, synced in two DIFFERENT orders, must
    /// both converge to the byte-identical body (CRDT convergence is
    /// order-independent — the core 0.5.3 guarantee).
    async fn converge_with_order(order: u8) -> String {
        let (_e1, mut d1) = Env::new("ord-1");
        let (_e2, mut d2) = Env::new("ord-2");
        let (e3, mut d3) = Env::new("ord-3");
        seed_mesh(&mut d1, &mut d2, &mut d3, "l1\nl2\nl3\nl4").await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        d1.write("shared.md", "L1\nl2\nl3\nl4").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        d2.write("shared.md", "l1\nM2\nl3\nl4").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        d3.write("shared.md", "l1\nl2\nl3\nN4").unwrap();
        match order {
            // star through d1
            0 => {
                sync_pair(&mut d1, &mut d2).await;
                sync_pair(&mut d1, &mut d3).await;
                sync_pair(&mut d2, &mut d3).await;
            }
            // path d2 -> d3 -> d1
            _ => {
                sync_pair(&mut d2, &mut d3).await;
                sync_pair(&mut d3, &mut d1).await;
                sync_pair(&mut d1, &mut d2).await;
            }
        }
        for v in [&d1, &d2, &d3] {
            assert!(v.conflicts().is_empty(), "disjoint edits must not conflict");
        }
        body_of(&std::fs::read_to_string(e3.dir.join("shared.md")).unwrap())
    }

    #[tokio::test]
    async fn mesh_converges_to_same_result_under_different_orders() {
        let r1 = converge_with_order(0).await;
        let r2 = converge_with_order(1).await;
        assert_eq!(r1, "L1\nM2\nl3\nN4", "order 1 must converge to the union");
        assert_eq!(r1, r2, "different sync orders must give the identical body");
    }

    #[tokio::test]
    async fn offline_catchup_replays_every_edit() {
        // A makes FIVE successive edits while offline; B idles. A single
        // sync must transfer the whole history (not just the latest
        // version): B ends with A's final content exactly.
        let (env_a, mut a) = Env::new("off-a");
        let (env_b, mut b) = Env::new("off-b");
        a.write("log.md", "e0").unwrap();
        sync_pair(&mut a, &mut b).await;

        // offline: five edits, each building on the previous
        for line in ["e1", "e2", "e3", "e4", "e5"] {
            let prev =
                body_of(&std::fs::read_to_string(env_a.dir.join("log.md")).unwrap());
            let next = if prev.is_empty() {
                line.to_string()
            } else {
                format!("{prev}\n{line}")
            };
            a.write("log.md", &next).unwrap();
        }

        sync_pair(&mut a, &mut b).await;

        let final_a = body_of(&std::fs::read_to_string(env_a.dir.join("log.md")).unwrap());
        let got_b = body_of(&std::fs::read_to_string(env_b.dir.join("log.md")).unwrap());
        assert_eq!(got_b, final_a, "one sync must replay every offline edit");
        assert_eq!(final_a, "e0\ne1\ne2\ne3\ne4\ne5");
        assert!(b.conflicts().is_empty());
    }

    #[tokio::test]
    async fn copied_vault_gets_a_distinct_crdt_writer_id() {
        // a directory copy of the vault (another device, VM clone, or a
        // backup restore) must not keep the original writer's CRDT client
        // id: the same (client, clock) emitted by two lineages is a yrs
        // collision — edits are silently dropped and the state vectors never
        // converge (I5: one writer identity per device).
        let (env_a, mut a) = Env::new("cp-a");
        a.write("shared.md", "l1\nl2\nl3\nl4").unwrap();

        // Copy the whole vault (files + .spidernotes) to a fresh root and
        // open it under a different device identity (another machine).
        let dir_b = std::env::temp_dir()
            .join(format!("spidernotes-p2p-cp-b-{}", Uuid::new_v4()));
        copy_dir(&env_a.dir, &dir_b);
        let dev_b = DeviceIdentity::generate("cp-b").unwrap();
        let mut b = Vault::open(&dir_b, dev_b).unwrap();

        // I5: the two lineages must hold DISTINCT writer identities ...
        let ca = a.index().crdt_client.unwrap();
        let cb = b.index().crdt_client.unwrap();
        assert_ne!(
            ca, cb,
            "the copied vault must not reuse the original CRDT writer id"
        );

        // ... and disjoint edits on both lineages still converge (I1/I2).
        a.write("shared.md", "l1\nA two\nl3\nl4").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("shared.md", "l1\nl2\nl3\nB four").unwrap();

        sync_pair(&mut a, &mut b).await;
        sync_pair(&mut a, &mut b).await;

        for v in [&a, &b] {
            assert!(v.conflicts().is_empty(), "disjoint edits must not conflict");
        }
        let full_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        let full_b = std::fs::read_to_string(dir_b.join("shared.md")).unwrap();
        assert_eq!(full_a, full_b, "both lineages must converge to the same bytes");
        assert_eq!(
            body_of(&full_a),
            "l1\nA two\nl3\nB four",
            "both edits must survive the merge"
        );
        std::fs::remove_dir_all(&dir_b).unwrap();
    }

    /// Recursive directory copy (the test stands in for "vault copied to
    /// another machine / restored from backup").
    fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
        std::fs::create_dir_all(dst).unwrap();
        for e in std::fs::read_dir(src).unwrap() {
            let e = e.unwrap();
            let target = dst.join(e.file_name());
            if e.path().is_dir() {
                copy_dir(&e.path(), &target);
            } else {
                std::fs::copy(&e.path(), &target).unwrap();
            }
        }
    }

    /// The clock of `client` in the note's CRDT state vector (0 when the
    /// client is absent from the history).
    fn sv_clock_of(v: &Vault, uuid: &Uuid, client: u64) -> u32 {
        v.crdt_states()
            .into_iter()
            .find(|(u, _)| *u == *uuid)
            .and_then(|(_, sv)| sv.iter().find(|(c, _)| *c == client).map(|(_, k)| *k))
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn identical_content_exchange_keeps_local_ops() {
        // A and B make the SAME edit offline and sync. The
        // identical-content branch must not replace the doc with the peer's
        // state: a full adopt drops our ops and restarts our client's clock
        // under clocks the peer already holds with OTHER content — the next
        // edit collides on (client, clock) and is silently dropped (I2).
        let (env_a, mut a) = Env::new("f1-a");
        let (env_b, mut b) = Env::new("f1-b");
        let shared = a.write("shared.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8").unwrap();
        sync_pair(&mut a, &mut b).await;

        // both sides make the SAME five-line edit offline
        a.write("shared.md", "L1\nL2\nL3\nL4\nL5\nl6\nl7\nl8").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("shared.md", "L1\nL2\nL3\nL4\nL5\nl6\nl7\nl8").unwrap();
        let ca = a.index().crdt_client.unwrap();
        let cb = b.index().crdt_client.unwrap();
        let sv_a_before = sv_clock_of(&a, &shared.uuid, ca);
        let sv_b_before = sv_clock_of(&b, &shared.uuid, cb);
        assert!(sv_a_before > 0 && sv_b_before > 0, "precondition: both sides have local ops");

        // the identical-content exchange
        sync_pair(&mut a, &mut b).await;

        // after the exchange, SV[our client] must not have shrunk: our ops
        // are still in the history (a replacement drops them and restarts
        // the clock the peer occupies)
        assert!(
            sv_clock_of(&a, &shared.uuid, ca) >= sv_a_before,
            "A's own ops must survive the identical-content exchange (SV[our client] shrunk: {} -> {})",
            sv_a_before,
            sv_clock_of(&a, &shared.uuid, ca)
        );
        assert!(
            sv_clock_of(&b, &shared.uuid, cb) >= sv_b_before,
            "B's own ops must survive the identical-content exchange (SV[our client] shrunk: {} -> {})",
            sv_b_before,
            sv_clock_of(&b, &shared.uuid, cb)
        );

        // A edits again: the new edit must reach B (not collide on a clock
        // B already holds with other content)
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("shared.md", "L1\nL2\nL3\nL4\nL5\nl6\nl7\nl8\nl9").unwrap();
        sync_pair(&mut a, &mut b).await;

        let full_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        let full_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert_eq!(full_a, full_b, "both lineages must converge to the same bytes");
        assert!(
            full_b.contains("l9"),
            "A's second edit must reach B (silently dropped on a (client, clock) collision?): {full_b}"
        );
        assert!(a.conflicts().is_empty() && b.conflicts().is_empty());
    }

    #[tokio::test]
    async fn reedit_of_an_already_synced_line_merges_cleanly() {
        // A creates the note, syncs to B, edits line 3, syncs. Then A
        // edits line 3 AGAIN while B edits line 9 offline. The nearest
        // common version is A's first line-3 edit, which B already holds —
        // the merge base on BOTH sides must be that version, not the stale
        // bootstrap seed (the seed shadows the last-shared record and turns
        // a clean disjoint merge into a conflict).
        let (env_a, mut a) = Env::new("f5-a");
        let (env_b, mut b) = Env::new("f5-b");
        a.write("shared.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10")
            .unwrap();
        sync_pair(&mut a, &mut b).await;
        a.write("shared.md", "l1\nl2\nA3a\nl4\nl5\nl6\nl7\nl8\nl9\nl10")
            .unwrap();
        sync_pair(&mut a, &mut b).await;
        // precondition: both sides now hold A3a
        for env in [&env_a, &env_b] {
            let c = std::fs::read_to_string(env.dir.join("shared.md")).unwrap();
            assert!(c.contains("A3a"), "precondition: A3a on both sides: {c}");
        }

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("shared.md", "l1\nl2\nA3b\nl4\nl5\nl6\nl7\nl8\nl9\nl10")
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("shared.md", "l1\nl2\nA3a\nl4\nl5\nl6\nl7\nl8\nB9\nl10")
            .unwrap();
        sync_pair(&mut a, &mut b).await;
        sync_pair(&mut a, &mut b).await;

        for v in [&a, &b] {
            assert!(
                v.conflicts().is_empty(),
                "the stale seed must not turn a clean merge into a conflict"
            );
        }
        let full_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        let full_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert_eq!(full_a, full_b, "both sides must converge to the same bytes");
        assert_eq!(
            body_of(&full_a),
            "l1\nl2\nA3b\nl4\nl5\nl6\nl7\nl8\nB9\nl10",
            "A's re-edit and B's disjoint edit must both survive"
        );
    }

    #[tokio::test]
    async fn interrupted_session_then_more_edits_keeps_local_edits() {
        // A merges B's edit and records the merge result as "shared
        // with B", but the session dies before B applies A's side. A edits
        // further; B's STALE version (without A's lines) arrives. A's
        // edits must survive: the stale record's state vector is not a
        // subset of B's (B never integrated A's items), so it must not be
        // used as a base, and the merge result must be the CRDT union,
        // never forced side-local text.
        let (env_a, mut a) = Env::new("f2i-a");
        let (env_b, mut b) = Env::new("f2i-b");
        a.write("shared.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10")
            .unwrap();
        sync_pair(&mut a, &mut b).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("shared.md", "l1\nl2\nA3\nl4\nl5\nl6\nl7\nl8\nl9\nl10")
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("shared.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nB9\nl10")
            .unwrap();

        // Interrupted session: A applies B's update, B never applies A's.
        let note = b.notes().into_iter().find(|s| s.path == "shared.md").unwrap();
        let content = b.read(&note.uuid).unwrap().content;
        let mut update = note.to_update(Some(content));
        update.crdt = b.crdt_full_state(&note.uuid);
        let peer = b.crdt_state_frame().into_iter().find(|n| n.uuid == note.uuid);
        a.apply_update_peer(&update, "B", peer.as_ref()).unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("shared.md", "l1\nl2\nA3\nl4\nA5\nl6\nl7\nl8\nB9\nl10")
            .unwrap();
        sync_pair(&mut a, &mut b).await;
        sync_pair(&mut a, &mut b).await;

        for (env, tag) in [(&env_a, "A"), (&env_b, "B")] {
            let c = std::fs::read_to_string(env.dir.join("shared.md")).unwrap();
            assert!(
                c.contains("A3"),
                "{tag}: A's pre-interrupt edit was rolled back: {c}"
            );
            assert!(
                c.contains("A5"),
                "{tag}: A's post-interrupt edit was rolled back: {c}"
            );
            assert!(c.contains("B9"), "{tag}: B's edit must survive too: {c}");
        }
        assert!(a.conflicts().is_empty() && b.conflicts().is_empty());
        let full_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        let full_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert_eq!(full_a, full_b, "both sides must converge to the same bytes");
    }

    #[tokio::test]
    async fn concurrent_inserts_at_the_same_position_converge() {
        // both sides insert a line at the SAME position offline. The
        // three-way merge is Ok (same-position inserts do not conflict),
        // but each side orders ITS insert first — forcing each side's
        // three-way text into the CRDT made the files diverge and the CRDT
        // doc drift from its own file. The content result must be the CRDT
        // union (computed identically on every device).
        let (env_a, mut a) = Env::new("f2p-a");
        let (env_b, mut b) = Env::new("f2p-b");
        a.write("shared.md", "l1\nl2\nl3\nl4").unwrap();
        sync_pair(&mut a, &mut b).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("shared.md", "l1\nl2\nA-line\nl3\nl4").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("shared.md", "l1\nl2\nB-line\nl3\nl4").unwrap();
        sync_pair(&mut a, &mut b).await;
        sync_pair(&mut a, &mut b).await;

        assert!(a.conflicts().is_empty() && b.conflicts().is_empty());
        let full_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        let full_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert_eq!(
            full_a, full_b,
            "same-position inserts must converge to identical bytes"
        );
        let body = body_of(&full_a);
        assert!(
            body.contains("A-line") && body.contains("B-line"),
            "both inserts must survive: {body}"
        );
        // the CRDT doc must read exactly what its file holds (the content
        // substrate invariant): forcing side-local three-way text broke it
        for (v, tag) in [(&a, "A"), (&b, "B")] {
            let note = v.notes().into_iter().find(|s| s.path == "shared.md").unwrap();
            let state = v.crdt_full_state(&note.uuid).unwrap();
            let doc = spidernotes_core::crdt::NoteDoc::from_state(1, &state)
                .unwrap_or_else(|e| panic!("{tag}: cannot decode CRDT state: {e}"));
            assert_eq!(
                doc.content(),
                std::fs::read_to_string(
                    (if tag == "A" { &env_a } else { &env_b }).dir.join("shared.md")
                )
                .unwrap(),
                "{tag}: the CRDT doc must read exactly what its file holds"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_identical_edits_do_not_double_when_other_edits_differ() {
        // A makes edit X on line 2 PLUS an extra edit Y on line 5;
        // B makes the SAME edit X on line 2. The contents differ (A has Y),
        // so this is the Merged branch, not the identical-content branch —
        // and the raw CRDT union doubles X (yrs keeps both identical
        // inserts). The dedup correction must survive the "result = CRDT
        // union" rule: exactly one X on both sides.
        let (env_a, mut a) = Env::new("f2d-a");
        let (env_b, mut b) = Env::new("f2d-b");
        a.write("shared.md", "l1\nl2\nl3\nl4\nl5\nl6").unwrap();
        sync_pair(&mut a, &mut b).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("shared.md", "l1\nX\nl3\nl4\nY\nl6").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("shared.md", "l1\nX\nl3\nl4\nl5\nl6").unwrap();
        sync_pair(&mut a, &mut b).await;
        sync_pair(&mut a, &mut b).await;

        assert!(a.conflicts().is_empty() && b.conflicts().is_empty());
        let full_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        let full_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert_eq!(full_a, full_b, "both sides must converge to the same bytes");
        let body = body_of(&full_a);
        let x_count = body.lines().filter(|l| *l == "X").count();
        assert_eq!(x_count, 1, "the identical edit must not double: {body}");
        assert!(body.contains("Y"), "A's other edit must survive: {body}");
    }

    #[tokio::test]
    async fn independently_bootstrapped_vaults_converge_on_concurrent_appends() {
        // Pre-0.5.3 shape: both devices hold the same note (same id, same
        // content) without any CRDT state — the note predates the CRDT layer.
        // Each device then appends a line offline: both bootstrap INDEPENDENT
        // CRDT docs (disjoint histories) from the SAME seed. The disjoint
        // branch three-way-merges against the seed, and that merge is
        // side-LOCAL ("ours first" for same-position inserts) — the content
        // must still agree after ONE exchange (the deterministic choice of
        // merge order), the histories converge on the next (canonical
        // adoption of the equal result), and every line appears exactly once.
        let (env_a, mut a) = Env::new("djb-a");
        let (env_b, mut b) = Env::new("djb-b");
        a.write("n.md", "l1\nl2\nl3").unwrap();
        // B gets the note as a plain file copy: same id, no CRDT state
        std::fs::copy(env_a.dir.join("n.md"), env_b.dir.join("n.md")).unwrap();
        b.scan_and_repair().unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("n.md", "l1\nl2\nl3\nA-line").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("n.md", "l1\nl2\nl3\nB-line").unwrap();

        sync_pair(&mut a, &mut b).await;
        // one exchange: the CONTENT must already agree on both sides
        let ca = std::fs::read_to_string(env_a.dir.join("n.md")).unwrap();
        let cb = std::fs::read_to_string(env_b.dir.join("n.md")).unwrap();
        assert_eq!(
            ca, cb,
            "the disjoint merge must be deterministic: identical bytes after one exchange"
        );
        let body = body_of(&ca);
        assert_eq!(
            body.lines().filter(|l| *l == "A-line").count(),
            1,
            "A-line must appear exactly once: {body}"
        );
        assert_eq!(
            body.lines().filter(|l| *l == "B-line").count(),
            1,
            "B-line must appear exactly once: {body}"
        );
        assert!(a.conflicts().is_empty() && b.conflicts().is_empty());

        // second exchange: the histories converge (canonical adoption);
        // the third must transfer nothing
        sync_pair(&mut a, &mut b).await;
        let (ra, rb, b) = sync_once(&mut a, &mut b).await;
        let b = b;
        assert_eq!(ra.sent, 0, "no note may re-send after the histories converged");
        assert_eq!(rb.sent, 0, "no note may re-send after the histories converged");

        // the CRDT doc must read exactly what its file holds (the content
        // substrate invariant) on both sides
        for (v, tag, dir) in [(&a, "A", &env_a.dir), (&b, "B", &env_b.dir)] {
            let note = v.notes().into_iter().find(|s| s.path == "n.md").unwrap();
            let state = v.crdt_full_state(&note.uuid).unwrap();
            let doc = spidernotes_core::crdt::NoteDoc::from_state(1, &state)
                .unwrap_or_else(|e| panic!("{tag}: cannot decode CRDT state: {e}"));
            assert_eq!(
                doc.content(),
                std::fs::read_to_string(dir.join("n.md")).unwrap(),
                "{tag}: the CRDT doc must read exactly what its file holds"
            );
        }
    }

    #[tokio::test]
    async fn forced_adopt_rotates_the_writer_id() {
        // (second half): a full-replacement adopt (the peer's forced
        // "keep ours" resolution) drops the adopter's ops; the adopter's
        // next edit must start under a FRESH client — continuing the old
        // one reuses clocks a peer may still hold with other content
        // (I5).
        let (env_a, mut a) = Env::new("f1r-a");
        a.write("shared.md", "l1\nl2\nl3").unwrap();
        let (env_b, mut b) = Env::new("f1r-b");
        sync_pair(&mut a, &mut b).await;

        // both sides edit the SAME line -> conflict on each side
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("shared.md", "l1\nA2\nl3").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("shared.md", "l1\nB2\nl3").unwrap();
        sync_pair(&mut a, &mut b).await;
        assert_eq!(b.conflicts().len(), 1, "precondition: a conflict on B");

        // A resolves "keep ours"; the next sync forces A's state onto B
        a.resolve_conflict_keep_ours(&a.conflicts()[0].id).unwrap();
        let client_before = b.index().crdt_client.unwrap();
        sync_pair(&mut a, &mut b).await;
        assert!(
            b.index().crdt_client != Some(client_before),
            "a full-replacement adopt must rotate the CRDT writer id"
        );
        let content_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert!(content_b.contains("A2") && !content_b.contains("B2"), "forced version: {content_b}");

        // B can still edit and converge under the fresh client
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("shared.md", "l1\nA2\nl3\nB4").unwrap();
        sync_pair(&mut a, &mut b).await;
        let full_a = std::fs::read_to_string(env_a.dir.join("shared.md")).unwrap();
        let full_b = std::fs::read_to_string(env_b.dir.join("shared.md")).unwrap();
        assert_eq!(full_a, full_b, "post-rotation edits must converge");
        assert!(full_a.contains("B4") && full_a.contains("A2"), "B's post-rotation edit: {full_a}");
    }

    #[tokio::test]
    async fn converged_vaults_stop_exchanging_notes() {
        // after convergence, repeated syncs must transfer nothing.
        // The pre-0.5.4 code re-sent the note every round: the Noop branch
        // did not adopt the peer's HLC, so after concurrent IDENTICAL edits
        // the side with the newer HLC always saw `m.hlc > t.hlc` (same
        // content, diverged LWW coordinate) and streamed the note — with
        // its full CRDT state — on every sync.
        let (env_a, mut a) = Env::new("f9-a");
        let (_env_b, mut b) = Env::new("f9-b");

        a.write("n.md", "l1\nl2\nl3\nl4").unwrap();
        let (ra, _rb, b) = sync_once(&mut a, &mut b).await;
        assert_eq!(ra.sent, 1, "precondition: A's note reaches B");
        let mut b = b;

        // both sides edit the same line to the same value: identical
        // content, different HLCs (the Noop must not leave the coordinate
        // diverged forever)
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        a.write("n.md", "l1\nl2\nX3\nl4").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        b.write("n.md", "l1\nl2\nX3\nl4").unwrap();

        // converge
        let (_ra, _rb, b) = sync_once(&mut a, &mut b).await;
        let mut b = b;
        let ca = std::fs::read_to_string(env_a.dir.join("n.md")).unwrap();
        let cb = std::fs::read_to_string(b.root().join("n.md")).unwrap();
        assert_eq!(ca, cb, "the note must be converged: A={ca} B={cb}");

        // five more syncs transfer nothing
        for i in 0..5 {
            let (ra, rb, updated) = sync_once(&mut a, &mut b).await;
            assert_eq!(ra.sent, 0, "round {i}: A re-sent notes after convergence");
            assert_eq!(
                rb.sent, 0,
                "round {i}: B re-sent notes after convergence"
            );
            b = updated;
        }
    }

    // --- 0.5.9: the claimed device id must be a real id (64-hex), trusted
    // or not — it becomes the shared-record key, and a non-conforming
    // string is foreign input, not a device. ---

    #[tokio::test]
    async fn responder_rejects_nonhex_device_in_hello() {
        let (_env_b, b) = Env::new("sec-hello-b");
        let attacker = DeviceIdentity::generate("attacker").unwrap();
        let identity_b = b.device().clone();
        let pub_b = identity_b.x25519_public;
        let mut b_clone = b.clone();
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        // the claimed (invalid) id IS in the trust list: the rejection must
        // come from the FORMAT check, not the trust check
        let trust_b = TrustStore::memory();
        trust_b.add("evil-device", "attacker").unwrap();

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            sync_responder(
                stream,
                &identity_b,
                &mut b_clone,
                &trust_b,
                true,
                DEFAULT_MAX_SESSION_PAYLOAD,
            )
            .await
        });

        let stream = tokio::net::TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .unwrap();
        let mut ss = SecureStream::initiator(stream, &attacker, pub_b).await.unwrap();
        ss.send_frame(
            &Msg::Hello {
                device: "evil-device".into(),
                name: "attacker".into(),
                hlc: spidernotes_core::Hlc::now("attacker"),
                assets: true,
                crdt: true,
                // 0.6 (C1): the shape check fires BEFORE the signature
                // check — a malformed id is refused whatever it claims
                x25519_pub: String::new(),
                sig: String::new(),
            }
            .encode(),
        )
        .await
        .unwrap();
        // a quick reject is the point: a hang here means the invalid id got
        // PAST the format check (and, being trusted, into the session)
        let res = tokio::time::timeout(Duration::from_secs(10), server_task).await;
        let joined = match res {
            Ok(r) => r,
            Err(_) => panic!("the responder did not reject quickly — the invalid device id passed the format check"),
        };
        let res = match joined {
            Ok(r) => r,
            Err(je) => panic!("responder task panicked: {je}"),
        };
        let err = res.unwrap_err().to_string();
        assert!(
            err.contains("invalid device id"),
            "the responder must reject a non-hex device id by format, got: {err}"
        );
    }

    #[tokio::test]
    async fn initiator_rejects_nonhex_device_in_helloack() {
        let (_env_a, mut a) = Env::new("sec-hello-a");
        let identity_a = a.device().clone();
        // a mock responder: handshake, then a HelloAck claiming a non-hex id
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let responder_identity = DeviceIdentity::generate("mock").unwrap();
        let pub_m = responder_identity.x25519_public;
        let mock = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut ss = SecureStream::accept(stream, &responder_identity).await.unwrap();
            // read the initiator's Hello (a real responder does), then reply
            // with a HelloAck claiming a non-hex device id
            let _ = ss.recv_frame().await;
            ss.send_frame(
                &Msg::HelloAck {
                    device: "evil-device".into(),
                    name: "mock".into(),
                    hlc: spidernotes_core::Hlc::now("mock"),
                    assets: true,
                    crdt: true,
                    x25519_pub: String::new(),
                    sig: String::new(),
                }
                .encode(),
            )
            .await
            .ok();
        });

        let stream = tokio::net::TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .unwrap();
        let trust_a = TrustStore::memory();
        let res = sync_initiator(
            stream,
            &identity_a,
            &trust_a,
            pub_m,
            &mut a,
            true,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await;
        let _ = mock.await;
        let err = res.unwrap_err().to_string();
        assert!(
            err.contains("invalid device id"),
            "the initiator must reject a non-hex device id by format, got: {err}"
        );
    }

    // --- 0.5.9: H7 — the receive side mirrors the sender's asset budgets,
    // and `same_version` is verified, not declared ---

    fn update_with_assets(
        s: &NoteSummary,
        content: Option<String>,
        blobs: Vec<AssetBlob>,
    ) -> spidernotes_core::NoteUpdate {
        spidernotes_core::NoteUpdate {
            uuid: s.uuid,
            path: s.path.clone(),
            hlc: s.hlc.clone(),
            hash: Some(s.hash.clone()),
            deleted: false,
            content,
            assets: Some(blobs),
            base_hash: None,
            forced: false,
            crdt: None,
        }
    }

    #[test]
    fn receive_assets_enforces_the_sender_budgets() {
        // H7: the receive side must mirror the SENDER's budget — a peer
        // cannot force disk writes bigger than a legitimate note carries
        // (24 MiB per file, 36 MiB per update).
        let (_env, mut v) = Env::new("asset-cap");
        let s = v.write("n.md", "text\n").unwrap();

        // one file over the per-file cap: decoded 30 MiB > 24 MiB
        let big = vec![0u8; 30 * 1024 * 1024];
        let big_b64 = base64::engine::general_purpose::STANDARD.encode(&big);
        let u = update_with_assets(
            &s,
            None,
            vec![AssetBlob {
                path: ".assets/big.bin".into(),
                b64: big_b64,
            }],
        );
        let stored = receive_assets(&mut v, &u, true, true).unwrap();
        assert_eq!(stored, 0, "an over-budget file must be skipped");
        assert!(!v.root().join(".assets/big.bin").exists());

        // two 20-MiB files: each under the per-file cap, the second pushes
        // the total past 36 MiB
        let mid = vec![1u8; 20 * 1024 * 1024];
        let mid_b64 = base64::engine::general_purpose::STANDARD.encode(&mid);
        let u = update_with_assets(
            &s,
            None,
            vec![
                AssetBlob { path: ".assets/one.bin".into(), b64: mid_b64.clone() },
                AssetBlob { path: ".assets/two.bin".into(), b64: mid_b64 },
            ],
        );
        let stored = receive_assets(&mut v, &u, true, true).unwrap();
        assert_eq!(stored, 1, "only the first of the two fits the total budget");
        assert!(v.root().join(".assets/one.bin").exists());
        assert!(!v.root().join(".assets/two.bin").exists());
    }

    #[test]
    fn same_version_requires_verified_content() {
        // H7: `same_version` used to compare the PEER-DECLARED hash to our
        // local hash — a peer that knows our summary hash (the summaries
        // exchange tells it) could attach arbitrary files to our note. The
        // declaration must be verified against the content actually sent.
        let (_env, mut v) = Env::new("asset-samever");
        let s = v.write("n.md", "hello\n").unwrap();
        let file = std::fs::read_to_string(v.root().join("n.md")).unwrap();
        let blob = || AssetBlob {
            path: ".assets/inj.bin".into(),
            b64: base64::engine::general_purpose::STANDARD.encode(b"injected"),
        };

        // (a) a contentless update claiming our hash: no store
        let u = update_with_assets(&s, None, vec![blob()]);
        assert_eq!(
            receive_assets(&mut v, &u, false, true).unwrap(),
            0,
            "a contentless claim of our hash must not store assets"
        );
        // (b) content that does not hash to our version: no store
        let u = update_with_assets(&s, Some(file.clone() + "evil\n"), vec![blob()]);
        assert_eq!(
            receive_assets(&mut v, &u, false, true).unwrap(),
            0,
            "mismatching content must not store assets"
        );
        // (c) the identical content (the media-disabled catch-up): stores
        let u = update_with_assets(&s, Some(file.clone()), vec![blob()]);
        assert_eq!(
            receive_assets(&mut v, &u, false, true).unwrap(),
            1,
            "a verified same version stores the assets"
        );
    }

    // ------------------------------------------------------------------
    // 0.6 (C1): the Hello identity claim must be SIGNED by the device id
    // it claims. The Noise_XK responder never sees the initiator's static
    // key, and the trust check ran on the unsigned `device` claim: any LAN
    // peer could complete a handshake and walk off with the vault by
    // claiming a trusted device id.
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn unsigned_hello_cloning_a_trusted_id_is_rejected() {
        let identity_a = DeviceIdentity::generate("c1-a").unwrap(); // trusted by B, never connects
        let (_env_b, mut vault_b) = Env::new("c1-b");
        vault_b.write("secret.md", "B's private notes").unwrap();
        let identity_b = vault_b.device().clone();
        let identity_x = DeviceIdentity::generate("c1-x").unwrap(); // the attacker
        let pub_b = identity_b.x25519_public;

        let trust_b = TrustStore::memory();
        trust_b.add(&identity_a.id, &identity_a.name).unwrap(); // B trusts A — not X

        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let responder = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let r = sync_responder(
                stream,
                &identity_b,
                &mut vault_b,
                &trust_b,
                true,
                DEFAULT_MAX_SESSION_PAYLOAD,
            )
            .await;
            (r, vault_b)
        });

        // The attacker connects and handshakes with B's real key: in XK the
        // initiator proves NOTHING — any TCP peer completes this.
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut x = SecureStream::initiator(tcp, &identity_x, pub_b)
            .await
            .expect("the attacker completes the Noise handshake");
        // a LEGACY (pre-0.6) Hello cloning A's trusted device id: no
        // binding fields at all — the format a 0.5 attacker sends
        x.send_frame(
            &Msg::Hello {
                device: identity_a.id.clone(),
                name: identity_a.name.clone(),
                hlc: spidernotes_core::Hlc::now(identity_a.short_id()),
                assets: false,
                crdt: false,
                x25519_pub: String::new(),
                sig: String::new(),
            }
            .encode(),
        )
        .await
        .unwrap();

        let first = tokio::time::timeout(Duration::from_secs(5), x.recv_frame())
            .await
            .expect("the responder must answer")
            .expect("the responder must not drop silently");
        match Msg::decode(&first).unwrap() {
            Msg::Error { message } => assert!(
                message.contains("update"),
                "a legacy peer must be told to update, got: {message:?}"
            ),
            // refused — the only acceptable answer
            other => panic!(
                "C1: B answered a LEGACY Hello cloning a trusted id with {other:?} — \
                 the vault is one frame away"
            ),
        }
        // the session must have failed and B's note must still be B's
        let (r, vault_b) = responder.await.unwrap();
        assert!(r.is_err(), "the responder must reject the cloning session");
        assert_eq!(vault_b.live_notes().len(), 1);
    }

    #[tokio::test]
    async fn hello_signed_by_an_impostor_is_rejected() {
        // C1 (responder side, signed variant): the attacker does NOT send a
        // legacy frame — it signs the claim with ITS OWN key but names a
        // trusted device. The signature must verify under the CLAIMED id's
        // public key (the id IS the key): the impostor's signature does not.
        let identity_a = DeviceIdentity::generate("c1s-a").unwrap(); // trusted by B
        let (_env_b, mut vault_b) = Env::new("c1s-b");
        vault_b.write("secret.md", "B's private notes").unwrap();
        let identity_b = vault_b.device().clone();
        let identity_x = DeviceIdentity::generate("c1s-x").unwrap(); // the attacker
        let pub_b = identity_b.x25519_public;

        let trust_b = TrustStore::memory();
        trust_b.add(&identity_a.id, &identity_a.name).unwrap();

        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let responder = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let r = sync_responder(
                stream,
                &identity_b,
                &mut vault_b,
                &trust_b,
                true,
                DEFAULT_MAX_SESSION_PAYLOAD,
            )
            .await;
            (r, vault_b)
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut x = SecureStream::initiator(tcp, &identity_x, pub_b)
            .await
            .expect("the attacker completes the Noise handshake");
        // the impostor's claim: A's id, the impostor's transport key, signed
        // by the impostor — every field the victim will rebuild the payload
        // from is exactly what the impostor signed
        let hlc = spidernotes_core::Hlc::now(identity_a.short_id());
        let payload = spidernotes_core::identity::hello_sig_payload(
            &identity_a.id,
            &identity_a.name,
            &hlc,
            &identity_x.x25519_public,
            false,
            false,
        );
        let sig = identity_x.sign(&payload);
        x.send_frame(
            &Msg::Hello {
                device: identity_a.id.clone(),
                name: identity_a.name.clone(),
                hlc,
                assets: false,
                crdt: false,
                x25519_pub: hex::encode(identity_x.x25519_public),
                sig: hex::encode(sig),
            }
            .encode(),
        )
        .await
        .unwrap();

        let first = tokio::time::timeout(Duration::from_secs(5), x.recv_frame())
            .await
            .expect("the responder must answer")
            .expect("the responder must not drop silently");
        match Msg::decode(&first).unwrap() {
            Msg::Error { message } => assert!(
                message.contains("impersonation") || message.contains("signature"),
                "the rejection must name the forgery, got: {message:?}"
            ),
            other => panic!(
                "C1: B accepted an impostor-signed Hello claiming a trusted id: {other:?}"
            ),
        }
        let (r, vault_b) = responder.await.unwrap();
        assert!(r.is_err(), "the responder must reject the forged session");
        assert_eq!(vault_b.live_notes().len(), 1);
    }

    #[tokio::test]
    async fn initiator_rejects_a_spoofed_hello_ack() {
        // C1 (initiator side): the app connects to the x25519 key advertised
        // for a device id (mDNS TXT / relay roster — both spoofable). A
        // victim trusting B was pointed at an attacker X advertising X's key
        // for B's id; the HelloAck claimed B's trusted id unsigned, and the
        // victim streamed its summaries + notes to X.
        let (_env_a, mut vault_a) = Env::new("c1i-a");
        vault_a.write("secret.md", "A's private notes").unwrap();
        let identity_a = vault_a.device().clone();
        let identity_b = DeviceIdentity::generate("c1i-b").unwrap(); // the real B (absent)
        let identity_x = DeviceIdentity::generate("c1i-x").unwrap(); // the attacker
        let pub_x = identity_x.x25519_public;
        // A trusts B (the id), not X — the proof must come from the
        // signature, which X cannot forge.
        let trust_a = TrustStore::memory();
        trust_a.add(&identity_b.id, &identity_b.name).unwrap();

        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let attacker = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut ss = SecureStream::accept(stream, &identity_x).await.unwrap();
            // read the victim's Hello first (a real responder does), then
            // answer with the spoofed HelloAck: B's trusted id, claimed by
            // X — and SIGNED by X (the pre-0.6 victim accepted the unsigned
            // claim; the signed one must still fail: the signature verifies
            // under the CLAIMED id's key, which X does not hold)
            let _ = ss.recv_frame().await;
            let hlc = spidernotes_core::Hlc::now(identity_b.short_id());
            let payload = spidernotes_core::identity::hello_sig_payload(
                &identity_b.id,
                &identity_b.name,
                &hlc,
                &identity_x.x25519_public,
                false,
                false,
            );
            let sig = identity_x.sign(&payload);
            let _ = ss
                .send_frame(
                    &Msg::HelloAck {
                        device: identity_b.id.clone(),
                        name: identity_b.name.clone(),
                        hlc,
                        assets: false,
                        crdt: false,
                        x25519_pub: hex::encode(identity_x.x25519_public),
                        sig: hex::encode(sig),
                    }
                    .encode(),
                )
                .await;
            // the victim must NOT stream its summaries to an unproved peer
            if let Ok(Ok(frame)) =
                tokio::time::timeout(Duration::from_secs(5), ss.recv_frame()).await
            {
                match Msg::decode(&frame).unwrap() {
                    Msg::Summaries { .. } | Msg::Note { .. } => {
                        panic!("C1: the victim streamed its vault to a spoofed HelloAck");
                    }
                    _ => {}
                }
            }
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        // discovery is poisoned: "B" is at the ATTACKER's address with the
        // ATTACKER's key
        let res = sync_initiator(
            tokio::net::TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            pub_x,
            &mut vault_a,
            true,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await;
        assert!(
            res.is_err(),
            "the initiator must refuse a peer that does not prove the trusted id"
        );
        attacker.await.unwrap();
    }

    #[tokio::test]
    async fn initiator_refuses_a_pre_06_peer() {
        // C1 (initiator side, legacy variant): the responder is a pre-0.6
        // device — its HelloAck carries no binding fields. The victim must
        // refuse by name ("update it to sync"), not stream its vault.
        let (_env_a, mut vault_a) = Env::new("c1l-a");
        vault_a.write("secret.md", "A's private notes").unwrap();
        let identity_a = vault_a.device().clone();
        let identity_b = DeviceIdentity::generate("c1l-b").unwrap();
        let pub_b = identity_b.x25519_public;
        let trust_a = TrustStore::memory();
        trust_a.add(&identity_b.id, &identity_b.name).unwrap();

        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();
        let legacy = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut ss = SecureStream::accept(stream, &identity_b).await.unwrap();
            let _ = ss.recv_frame().await;
            let _ = ss
                .send_frame(
                    &Msg::HelloAck {
                        device: identity_b.id.clone(),
                        name: identity_b.name.clone(),
                        hlc: spidernotes_core::Hlc::now(identity_b.short_id()),
                        assets: false,
                        crdt: false,
                        // a pre-0.6 frame: no binding fields at all
                        x25519_pub: String::new(),
                        sig: String::new(),
                    }
                    .encode(),
                )
                .await;
            if let Ok(Ok(frame)) =
                tokio::time::timeout(Duration::from_secs(5), ss.recv_frame()).await
            {
                match Msg::decode(&frame).unwrap() {
                    Msg::Summaries { .. } | Msg::Note { .. } => {
                        panic!("C1: the victim streamed its vault to a pre-0.6 peer");
                    }
                    _ => {}
                }
            }
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let res = sync_initiator(
            tokio::net::TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            pub_b,
            &mut vault_a,
            true,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await;
        let err = res.expect_err("a pre-0.6 peer must be refused").to_string();
        assert!(
            err.contains("update"),
            "the refusal must say why, got: {err:?}"
        );
        legacy.await.unwrap();
    }

    // --- 0.6.0 (M3/M4): a peer must not be able to pour unbounded metadata
    // or note content into a session. The caps are named errors, never a
    // silent truncation.

    fn tiny_summary(i: u128) -> NoteSummary {
        NoteSummary {
            uuid: Uuid::from_u128(i),
            path: format!("n{i}.md"),
            hlc: Hlc::from_parts(1, 0, "mal".into()),
            hash: "h".into(),
            deleted: false,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: Vec::new(),
            base_hash: None,
        }
    }

    fn tiny_state(i: u128) -> spidernotes_core::crdt::NoteState {
        spidernotes_core::crdt::NoteState {
            uuid: Uuid::from_u128(i),
            sv: Vec::new(),
            seed_hash: None,
        }
    }

    // Complete the Hello with a validly signed HelloAck (the C1 checks
    // demand one), then the stream goes off-protocol.
    async fn malicious_ack(ss: &mut SecureStream<TcpStream>, mal: &DeviceIdentity, crdt: bool) {
        let _hello = Msg::decode(&ss.recv_frame().await.unwrap()).unwrap();
        let hlc = Hlc::from_parts(spidernotes_core::hlc::now_ms(), 0, mal.id.clone());
        let (key_hex, sig_hex) = signed_hello_fields(mal, &hlc, false, crdt);
        ss.send_frame(
            &Msg::HelloAck {
                device: mal.id.clone(),
                name: mal.name.clone(),
                hlc,
                assets: false,
                crdt,
                x25519_pub: key_hex,
                sig: sig_hex,
            }
            .encode(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn oversized_summaries_are_refused_with_a_named_error() {
        let (_env, mut a) = Env::new("m3-summaries");
        let identity_a = a.device().clone();
        let trust_a = TrustStore::memory();
        let mal = DeviceIdentity::generate("mal").unwrap();
        let mal_pub = mal.x25519_public;
        trust_a.add(&mal.id, &mal.name).unwrap();
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();

        let mal_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut ss = SecureStream::accept(stream, &mal).await.unwrap();
            malicious_ack(&mut ss, &mal, true).await;
            // A's (tiny) summaries
            let _mine = Msg::decode(&ss.recv_frame().await.unwrap()).unwrap();
            // the flood: exactly one entry over the cap
            let big: Vec<NoteSummary> =
                (0..=(MAX_META_ENTRIES as u128)).map(tiny_summary).collect();
            ss.send_frame(&Msg::Summaries { summaries: big }.encode())
                .await
                .unwrap();
            // hang up
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let err = sync_initiator(
            TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            mal_pub,
            &mut a,
            false,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await
        .expect_err("a peer sending more than the cap of summaries must be refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("cap"),
            "the refusal must name the entry cap, got: {msg}"
        );
        mal_task.abort();
    }

    #[tokio::test]
    async fn oversized_crdt_state_is_refused_with_a_named_error() {
        let (_env, mut a) = Env::new("m3-crdtstate");
        let identity_a = a.device().clone();
        let trust_a = TrustStore::memory();
        let mal = DeviceIdentity::generate("mal").unwrap();
        let mal_pub = mal.x25519_public;
        trust_a.add(&mal.id, &mal.name).unwrap();
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();

        let mal_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut ss = SecureStream::accept(stream, &mal).await.unwrap();
            malicious_ack(&mut ss, &mal, true).await;
            let _mine = Msg::decode(&ss.recv_frame().await.unwrap()).unwrap();
            // a legal, empty summaries frame — the flood comes with CrdtState
            ss.send_frame(&Msg::Summaries { summaries: Vec::new() }.encode())
                .await
                .unwrap();
            // A's (empty) crdt state frame
            let _cs = Msg::decode(&ss.recv_frame().await.unwrap()).unwrap();
            let big: Vec<spidernotes_core::crdt::NoteState> =
                (0..=(MAX_META_ENTRIES as u128)).map(tiny_state).collect();
            ss.send_frame(&Msg::CrdtState { notes: big }.encode())
                .await
                .unwrap();
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let err = sync_initiator(
            TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            mal_pub,
            &mut a,
            false,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await
        .expect_err("a peer sending more than the cap of CRDT states must be refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("cap"),
            "the refusal must name the entry cap, got: {msg}"
        );
        mal_task.abort();
    }

    fn flood_update(i: u128, mib: u64) -> NoteUpdate {
        NoteUpdate {
            uuid: Uuid::from_u128(i),
            path: format!("flood{i}.md"),
            hlc: Hlc::from_parts(spidernotes_core::hlc::now_ms(), 0, "mal".into()),
            hash: None,
            deleted: false,
            content: Some("x".repeat((mib * 1024 * 1024) as usize)),
            assets: None,
            base_hash: None,
            forced: false,
            crdt: None,
        }
    }

    #[tokio::test]
    async fn note_flood_beyond_the_receive_budget_is_refused() {
        let (_env, mut a) = Env::new("m4-budget");
        let identity_a = a.device().clone();
        let trust_a = TrustStore::memory();
        let mal = DeviceIdentity::generate("mal").unwrap();
        let mal_pub = mal.x25519_public;
        trust_a.add(&mal.id, &mal.name).unwrap();
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();

        let mal_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let mut ss = SecureStream::accept(stream, &mal).await.unwrap();
            malicious_ack(&mut ss, &mal, false).await;
            let _mine = Msg::decode(&ss.recv_frame().await.unwrap()).unwrap();
            ss.send_frame(&Msg::Summaries { summaries: Vec::new() }.encode())
                .await
                .unwrap();
            // note 1: 10 MiB — the first note always lands (the sender's
            // progress guarantee), even past the budget
            ss.send_frame(&Msg::Note { update: flood_update(1, 10) }.encode())
                .await
                .unwrap();
            // note 2: 10 MiB more — 20 MiB over the 16 MiB session budget
            ss.send_frame(&Msg::Note { update: flood_update(2, 10) }.encode())
                .await
                .unwrap();
            // drain the initiator's Done before hanging up: closing with an
            // unread frame in the buffer makes the kernel send RST, which
            // would tear the connection down before the peer reads the
            // flood — hiding the named refusal behind a transport error
            let _done = ss.recv_frame().await;
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let err = sync_initiator(
            TcpStream::connect(addr).await.unwrap(),
            &identity_a,
            &trust_a,
            mal_pub,
            &mut a,
            false,
            DEFAULT_MAX_SESSION_PAYLOAD,
        )
        .await
        .expect_err("a peer flooding past the session budget must be refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("budget"),
            "the refusal must name the receive budget, got: {msg}"
        );
        mal_task.abort();
    }

    #[tokio::test]
    async fn responder_refuses_oversized_summaries() {
        let (_env, mut b) = Env::new("m3-responder");
        let identity_b = b.device().clone();
        let b_pub = identity_b.x25519_public;
        let trust_b = TrustStore::memory();
        let mal = DeviceIdentity::generate("mal").unwrap();
        trust_b.add(&mal.id, &mal.name).unwrap();
        let listener = SyncListener::bind_ephemeral().await.unwrap();
        let port = listener.port();

        let responder_task = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            sync_responder(
                stream,
                &identity_b,
                &mut b,
                &trust_b,
                false,
                DEFAULT_MAX_SESSION_PAYLOAD,
            )
            .await
            .map(|_| ())
        });

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut ss = SecureStream::initiator(
            TcpStream::connect(addr).await.unwrap(),
            &mal,
            b_pub,
        )
        .await
        .unwrap();
        let hlc = Hlc::from_parts(spidernotes_core::hlc::now_ms(), 0, mal.id.clone());
        let (key_hex, sig_hex) = signed_hello_fields(&mal, &hlc, false, true);
        ss.send_frame(
            &Msg::Hello {
                device: mal.id.clone(),
                name: mal.name.clone(),
                hlc,
                assets: false,
                crdt: true,
                x25519_pub: key_hex,
                sig: sig_hex,
            }
            .encode(),
        )
        .await
        .unwrap();
        let _ack = Msg::decode(&ss.recv_frame().await.unwrap()).unwrap();
        let big: Vec<NoteSummary> =
            (0..=(MAX_META_ENTRIES as u128)).map(tiny_summary).collect();
        ss.send_frame(&Msg::Summaries { summaries: big }.encode())
            .await
            .unwrap();
        // hang up: the responder's pending read unblocks either way
        drop(ss);

        let res = responder_task.await.unwrap();
        let msg = format!("{:#}", res.expect_err("the responder must refuse the flood"));
        assert!(
            msg.contains("cap"),
            "the refusal must name the entry cap, got: {msg}"
        );
    }
}
