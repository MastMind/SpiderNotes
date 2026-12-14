//! Wire protocol messages + delta computation.
//!
//! All messages are JSON, sent as frames over the Noise-encrypted stream.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use spidernotes_core::{Hlc, NoteSummary, NoteUpdate, Uuid};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "c")]
pub enum Msg {
    Hello {
        device: String,
        name: String,
        hlc: Hlc,
        /// Capability: this peer understands `NoteUpdate.assets` (media
        /// files travel attached to the note). `default`: an older peer
        /// simply has no field, so a new peer never sends blobs to it.
        #[serde(default)]
        assets: bool,
        /// Capability (0.5.3): this peer speaks the CRDT state-vector
        /// frame and applies `NoteUpdate.crdt`. `default`: a 0.5.2 peer
        /// has no field — the session falls back to the whole-file path.
        #[serde(default)]
        crdt: bool,
        /// 0.6 (C1): the sender's x25519 transport key (hex 32) and an
        /// ed25519 signature over `hello_sig_payload(device, name, hlc,
        /// x25519_pub, assets, crdt)` — under the private key of `device`
        /// (the id IS its public key). Both empty = a pre-0.6 peer: the
        /// session is refused ("update it to sync"). The unsigned claim is
        /// what let any LAN peer clone a trusted device id and walk off
        /// with the vault: the Noise_XK responder never sees the
        /// initiator's transport key, so the signature is the only proof.
        #[serde(default)]
        x25519_pub: String,
        #[serde(default)]
        sig: String,
    },
    HelloAck {
        device: String,
        name: String,
        hlc: Hlc,
        /// Same capability, advertised back to the initiator.
        #[serde(default)]
        assets: bool,
        #[serde(default)]
        crdt: bool,
        /// 0.6 (C1): the same binding, advertised back — the initiator
        /// verifies it under the claimed id and against the transport key
        /// the handshake authenticated (a poisoned mDNS / roster entry
        /// cannot redirect the vault to an impostor any more).
        #[serde(default)]
        x25519_pub: String,
        #[serde(default)]
        sig: String,
    },
    Summaries {
        summaries: Vec<NoteSummary>,
    },
    /// 0.5.3: per-note CRDT state vectors, exchanged (both directions)
    /// right after the summaries when BOTH peers advertise the capability.
    /// Drives the incremental delta (send only what the peer lacks) and the
    /// disjoint-history detection; the full states travel in the Note
    /// frames themselves.
    CrdtState {
        notes: Vec<spidernotes_core::crdt::NoteState>,
    },
    Note {
        update: NoteUpdate,
    },
    Done,
    Error {
        message: String,
    },
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("serialize Msg")
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        serde_json::from_slice(bytes).context("deserialize Msg")
    }
}

/// Notes I have that the peer should pull: unknown to the peer, newer than
/// the peer's copy, or in `forced` — notes where BOTH sides diverged from
/// the last shared version. The forced ones may be OLDER than the peer's
/// copy: they must still be sent, so the peer can record the conflict (with
/// the version's content) instead of silently letting its own version win.
pub fn my_delta(
    mine: &[NoteSummary],
    theirs: &[NoteSummary],
    forced: &[Uuid],
    asset_delta: bool,
    crdt_delta: &[Uuid],
) -> Vec<NoteSummary> {
    mine.iter()
        .filter(|m| {
            match theirs.iter().find(|t| t.uuid == m.uuid) {
                None => true,
                Some(t) => {
                    forced.iter().any(|f| *f == m.uuid)
                        || (asset_delta && !m.deleted && m.assets != t.assets)
                        // 0.5.3: our CRDT state and the peer's diverged
                        // (we hold updates the peer lacks, the histories
                        // are disjoint, or the peer has no state yet) — the
                        // note must travel even when the LWW hashes agree
                        // (e.g. a canonical-adoption exchange).
                        || !m.deleted && crdt_delta.contains(&m.uuid)
                        // a newer HLC alone does not make a note worth
                        // sending — with equal content (hash, path, deleted)
                        // the HLC divergence is cosmetic: re-sending it
                        // (with its full CRDT state) every round is the
                        // pre-0.5.4 infinite re-sync. The coordinate
                        // converges opportunistically via the Noop handler
                        // (max HLC) whenever the note travels for another
                        // reason.
                        || m.hlc > t.hlc
                            && (m.path != t.path
                                || m.deleted != t.deleted
                                || m.hash != t.hash)
                }
            }
        })
        .cloned()
        .collect()
}

/// 0.5.3: which of MY notes must travel because the CRDT states diverge —
/// I hold updates the peer lacks, the peer holds updates I lack (then the
/// PEER sends; symmetric rule), the histories are disjoint (no shared
/// client — the canonical-adoption exchange needs both directions), or the
/// peer has the note but no CRDT state at all (it bootstraps on receipt).
pub fn crdt_delta(
    my_states: &[(Uuid, Vec<(u64, u32)>)],
    their_states: &[(Uuid, Vec<(u64, u32)>)],
) -> Vec<Uuid> {
    my_states
        .iter()
        .filter_map(|(uuid, my_sv)| match their_states.iter().find(|(u, _)| u == uuid) {
            None => Some(*uuid), // the peer has the note without state
            Some((_, their_sv)) => {
                let shared = my_sv
                    .iter()
                    .any(|(c, _)| their_sv.iter().any(|(tc, _)| *c == *tc));
                let i_have_more = my_sv
                    .iter()
                    .any(|(c, k)| *k > their_sv.iter().find(|(tc, _)| *c == *tc).map(|(_, tk)| *tk).unwrap_or(0));
                (!shared || i_have_more).then_some(*uuid)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spidernotes_core::Hlc;
    use uuid::Uuid;

    fn sum(ms: u64, dev: &str, deleted: bool) -> NoteSummary {
        NoteSummary {
            uuid: Uuid::new_v4(),
            path: "x.md".into(),
            hlc: Hlc::from_parts(ms, 0, dev.into()),
            hash: "h".into(),
            deleted,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: Vec::new(),
            base_hash: None,
        }
    }

    #[test]
    fn msg_roundtrip() {
        let m = Msg::Hello {
            device: "d".into(),
            name: "n".into(),
            hlc: Hlc::from_parts(1, 0, "d".into()),
            assets: true,
            crdt: true,
            x25519_pub: "ab".repeat(32),
            sig: "cd".repeat(64),
        };
        let back = Msg::decode(&m.encode()).unwrap();
        match back {
            Msg::Hello { x25519_pub, sig, .. } => {
                assert_eq!(x25519_pub, "ab".repeat(32));
                assert_eq!(sig, "cd".repeat(64));
            }
            _ => panic!("expected Hello"),
        }
        // an older peer's Hello has no `assets` field at all: it decodes as false
        let old = r#"{"t":"Hello","c":{"device":"d","name":"n","hlc":{"ms":1,"counter":0,"device":"d"}}}"#;
        let back: Msg = serde_json::from_str(old).unwrap();
        match back {
            // 0.6 (C1): a pre-0.6 Hello carries NO binding fields — they
            // decode as empty, and the agent refuses the session with a
            // clear "update it to sync" instead of trusting the claim.
            Msg::Hello { assets, x25519_pub, sig, .. } => {
                assert!(!assets);
                assert!(x25519_pub.is_empty());
                assert!(sig.is_empty());
            }
            _ => panic!("expected Hello"),
        }
        // and a 0.6 message must still decode for a pre-0.6 peer (unknown
        // fields are ignored): the wire stays backward-compatible, the
        // POLICY (refuse legacy) lives in the agent
        let new_json = serde_json::to_string(&m).unwrap();
        let back: Msg = serde_json::from_str(&new_json).unwrap();
        assert!(matches!(back, Msg::Hello { .. }));
    }

    #[test]
    fn delta_includes_newer_and_unknown() {
        let u1 = Uuid::new_v4();
        let u2 = Uuid::new_v4();
        let mine = vec![
            NoteSummary {
                uuid: u1,
                path: "a.md".into(),
                hlc: Hlc::from_parts(100, 0, "me".into()),
                // a newer VERSION means different content
                hash: "h2".into(),
                deleted: false,
                title: String::new(),
                preview: String::new(),
                encrypted: false,
                assets: Vec::new(),
                base_hash: None,
            },
            NoteSummary {
                uuid: u2,
                path: "b.md".into(),
                hlc: Hlc::from_parts(50, 0, "me".into()),
                hash: "h".into(),
                deleted: false,
                title: String::new(),
                preview: String::new(),
                encrypted: false,
                assets: Vec::new(),
                base_hash: None,
            },
        ];
        let theirs = vec![NoteSummary {
            uuid: u1,
            path: "a.md".into(),
            hlc: Hlc::from_parts(99, 0, "peer".into()),
            hash: "h".into(),
            deleted: false,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: Vec::new(),
            base_hash: None,
        }];
        let d = my_delta(&mine, &theirs, &[], false, &[]);
        let uuids: Vec<Uuid> = d.iter().map(|s| s.uuid).collect();
        assert_eq!(uuids, vec![u1, u2]);
    }

    #[test]
    fn delta_empty_when_in_sync() {
        let s1 = sum(100, "peer", false);
        let mine = vec![s1.clone()];
        let theirs = vec![s1];
        assert!(my_delta(&mine, &theirs, &[], false, &[]).is_empty());
    }

    #[test]
    fn delta_skips_equal_content_with_diverged_hlc() {
        // identical content (hash, path, deleted) with different LWW
        // coordinates must NOT be re-sent — the HLC divergence is cosmetic
        // (same content) and the Noop handler converges it when the note
        // travels for another reason. Re-sending it (with its full CRDT
        // state) every round is the pre-0.5.4 infinite re-sync.
        let u = Uuid::new_v4();
        let mine = vec![NoteSummary {
            uuid: u,
            path: "x.md".into(),
            hlc: Hlc::from_parts(110, 0, "b".into()),
            hash: "h".into(),
            deleted: false,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: Vec::new(),
            base_hash: None,
        }];
        let theirs = vec![NoteSummary {
            uuid: u,
            path: "x.md".into(),
            hlc: Hlc::from_parts(100, 0, "a".into()),
            hash: "h".into(),
            deleted: false,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: Vec::new(),
            base_hash: None,
        }];
        assert!(
            my_delta(&mine, &theirs, &[], false, &[]).is_empty(),
            "equal content must not be re-sent for a newer HLC alone"
        );
        // a different content hash still sends (the newer content wins)
        let mine_changed = vec![NoteSummary {
            hash: "h2".into(),
            ..mine[0].clone()
        }];
        assert_eq!(
            my_delta(&mine_changed, &theirs, &[], false, &[])
                .iter()
                .map(|s| s.uuid)
                .collect::<Vec<_>>(),
            vec![u]
        );
    }

    #[test]
    fn delta_includes_asset_difference_only() {
        // same HLC on both sides, but the peer lacks a media file the note
        // references (it downloaded the note with media disabled): the note
        // must be re-sent (with its AssetBlobs attached by the caller).
        let u = Uuid::new_v4();
        let mine = vec![NoteSummary {
            uuid: u,
            path: "a.md".into(),
            hlc: Hlc::from_parts(50, 0, "me".into()),
            hash: "h".into(),
            deleted: false,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: vec![spidernotes_core::note::AssetRef {
                path: ".assets/a.png".into(),
                hash: "abc".into(),
            }],
            base_hash: None,
        }];
        let theirs = vec![NoteSummary {
            uuid: u,
            path: "a.md".into(),
            hlc: Hlc::from_parts(50, 0, "me".into()),
            hash: "h".into(),
            deleted: false,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: Vec::new(),
            base_hash: None,
        }];
        // without the asset-delta flag (peer cannot receive media) no re-send
        assert!(my_delta(&mine, &theirs, &[], false, &[]).is_empty());
        let d = my_delta(&mine, &theirs, &[], true, &[]);
        assert_eq!(d.iter().map(|s| s.uuid).collect::<Vec<_>>(), vec![u]);
    }

    #[test]
    fn delta_forces_diverged_older_note() {
        // the peer's copy is NEWER, but both sides diverged from the shared
        // base: the older note must still be sent (conflict detection)
        let u = Uuid::new_v4();
        let mine = vec![NoteSummary {
            uuid: u,
            path: "a.md".into(),
            hlc: Hlc::from_parts(50, 0, "me".into()),
            hash: "mine".into(),
            deleted: false,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: Vec::new(),
            base_hash: None,
        }];
        let theirs = vec![NoteSummary {
            uuid: u,
            path: "a.md".into(),
            hlc: Hlc::from_parts(60, 0, "peer".into()),
            hash: "theirs".into(),
            deleted: false,
            title: String::new(),
            preview: String::new(),
            encrypted: false,
            assets: Vec::new(),
            base_hash: None,
        }];
        assert!(my_delta(&mine, &theirs, &[], false, &[]).is_empty());
        let d = my_delta(&mine, &theirs, &[u], false, &[]);
        assert_eq!(d.iter().map(|s| s.uuid).collect::<Vec<_>>(), vec![u]);
    }
}
