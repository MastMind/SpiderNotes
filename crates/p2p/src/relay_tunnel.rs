//! H9 (0.6.0): the Noise_XX wrapper around the WHOLE client<->relay
//! connection.
//!
//! Before 0.6 only the sync DATA payloads were end-to-end encrypted
//! (Noise_XK inside DATA frames); the relay connection itself was
//! plaintext TCP. Everything around the payloads was exposed: the Join
//! phase (room, device id, name, x25519 key), the HMAC challenge/proof
//! (offline brute-force material for the room secret) and the roster —
//! to any network observer, and ANY unauthenticated endpoint could
//! complete a join.
//!
//! Now the connection opens with a Noise_XX handshake before a single
//! protocol byte:
//! - the relay authenticates with a long-term x25519 key (generated and
//!   persisted on first start; its fingerprint is logged for out-of-band
//!   verification);
//! - the client TOFU-pins that key per host — a later connection to a
//!   DIFFERENT key at the same address is refused (spoofed relay);
//! - the client proves its device key in the handshake, and the relay
//!   cross-checks it against the x25519_pub the Join claims (a joiner
//!   that cannot prove the key it names is refused — H8 at the
//!   transport layer).
//!
//! The relay protocol itself (Join/Challenge/Proof/Ok/Roster/Data) is
//! unchanged; it now flows through the tunnel. Wire format after the
//! handshake: `[u32 LE length][AEAD ciphertext]` — the same shape as
//! the sync transport. Stack: Noise_XX (XX), prologue
//! `SpiderNotes/relay/v1`, ChaCha20Poly1305 + SHA256 + X25519.

use noise_protocol::patterns::noise_xx;
use noise_protocol::{CipherState, HandshakeState, U8Array};
use noise_rust_crypto::sensitive::Sensitive;
use noise_rust_crypto::{ChaCha20Poly1305, Sha256, X25519};
use spidernotes_core::DeviceIdentity;
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

type HS = HandshakeState<X25519, ChaCha20Poly1305, Sha256>;
type Ciph = CipherState<ChaCha20Poly1305>;

/// Binds the transcript to this purpose: the same keys can never be
/// replayed into another protocol's handshake.
const PROLOGUE: &[u8] = b"SpiderNotes/relay/v1";
const TAG_LEN: usize = 16;
pub const MAX_TUNNEL_FRAME: usize = 64 * 1024 * 1024;

/// A fresh random x25519 seed (the relay identity, first start).
pub fn generate_seed() -> [u8; 32] {
    use rand::RngCore;
    let mut s = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut s);
    s
}

/// The x25519 public key of a seed.
pub fn public_from_seed(seed: &[u8; 32]) -> [u8; 32] {
    x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(*seed)).to_bytes()
}

/// sha256-hex fingerprint of a public key — the value the server logs at
/// start and the user verifies out-of-band on the first connection.
pub fn fingerprint(pub_key: &[u8; 32]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(pub_key))
}

/// Hardened private write (the 0.5.9 pattern): unpredictable temp name,
/// O_EXCL, 0600, fsync, rename. Used for the relay key and pin files.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use rand::RngCore;
    let mut rnd = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut rnd);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("relay-file");
    let tmp = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{name}.tmp-{}", hex::encode(rnd)));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    use std::io::Write as _;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// ---------- pin store ----------

/// Why a relay presented a key different from the pinned one.
#[derive(Debug)]
pub struct RelayKeyMismatch {
    pub host: String,
    pub pinned: String,
    pub presented: String,
}

impl fmt::Display for RelayKeyMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "relay key mismatch for {}: pinned {}, presented {} — a different \
             (or spoofed) relay answers at this address",
            self.host, self.pinned, self.presented
        )
    }
}

impl std::error::Error for RelayKeyMismatch {}

/// Relay public keys pinned per host ("host:port"). TOFU on the first
/// connection, strict afterwards. File-backed optionally: new pins are
/// persisted so the strict check survives restarts.
#[derive(Default)]
pub struct PinStore {
    pins: HashMap<String, [u8; 32]>,
    path: Option<PathBuf>,
    dirty: bool,
}

impl PinStore {
    pub fn memory() -> Self {
        Self::default()
    }

    /// Load from `path`; a missing or unreadable file is an empty store.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut store = Self {
            path: Some(path.clone()),
            ..Default::default()
        };
        if let Ok(raw) = std::fs::read_to_string(&path) {
            for line in raw.lines() {
                if let Some((host, key)) = parse_pin_line(line) {
                    store.pins.insert(host, key);
                }
            }
        }
        store
    }

    pub fn get(&self, host: &str) -> Option<&[u8; 32]> {
        self.pins.get(host)
    }

    /// TOFU: no pin yet — record `key`; equal pin — Ok; different pin —
    /// `RelayKeyMismatch` and the caller MUST NOT connect.
    pub fn pin_or_verify(&mut self, host: &str, key: [u8; 32]) -> Result<(), RelayKeyMismatch> {
        match self.pins.get(host) {
            Some(p) if p == &key => Ok(()),
            Some(p) => Err(RelayKeyMismatch {
                host: host.to_string(),
                pinned: fingerprint(p),
                presented: fingerprint(&key),
            }),
            None => {
                self.pins.insert(host.to_string(), key);
                self.dirty = true;
                Ok(())
            }
        }
    }

    /// Persist new pins (no-op for a memory store or when nothing changed).
    pub fn save(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let Some(path) = self.path.clone() else {
            self.dirty = false;
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut hosts: Vec<&String> = self.pins.keys().collect();
        hosts.sort();
        let mut out = String::new();
        for h in hosts {
            out.push_str(&format!("{}={}\n", h, hex::encode(self.pins[h])));
        }
        write_private_atomic(&path, out.as_bytes())?;
        self.dirty = false;
        Ok(())
    }
}

fn parse_pin_line(line: &str) -> Option<(String, [u8; 32])> {
    let (host, hexed) = line.split_once('=')?;
    if host.is_empty() || hexed.len() != 64 {
        return None;
    }
    let raw = hex::decode(hexed).ok()?;
    let key: [u8; 32] = raw.try_into().ok()?;
    Some((host.to_string(), key))
}

// ---------- tunnel halves ----------

/// Read half of the relay tunnel: decrypts incoming frames.
pub struct TunnelReader {
    rd: OwnedReadHalf,
    ciph: Ciph,
}

/// Write half: encrypts outgoing frames. The halves are owned by
/// different tasks (server: writer task + routing loop) without sharing
/// a nonce counter.
pub struct TunnelWriter {
    wr: OwnedWriteHalf,
    ciph: Ciph,
}

impl TunnelReader {
    pub async fn recv_frame(&mut self) -> io::Result<Vec<u8>> {
        let mut len_buf = [0u8; 4];
        self.rd.read_exact(&mut len_buf).await?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if !(TAG_LEN..=MAX_TUNNEL_FRAME).contains(&len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("tunnel frame length {len} out of bounds"),
            ));
        }
        let mut ct = vec![0u8; len];
        self.rd.read_exact(&mut ct).await?;
        self.ciph.decrypt_vec(&ct).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("tunnel decrypt failed: {e:?}"),
            )
        })
    }
}

impl TunnelWriter {
    pub async fn send_frame(&mut self, plaintext: &[u8]) -> io::Result<()> {
        let ct = self.ciph.encrypt_vec(plaintext);
        let mut out = Vec::with_capacity(4 + ct.len());
        out.extend_from_slice(&(ct.len() as u32).to_le_bytes());
        out.extend_from_slice(&ct);
        self.wr.write_all(&out).await
    }
}

// ---------- handshakes ----------

/// Client side: Noise_XX initiator. The relay authenticates with its
/// long-term key, which is TOFU-pinned (or strictly verified) for
/// `host`; the device identity proves the client's own key.
pub async fn initiator_handshake(
    stream: TcpStream,
    identity: &DeviceIdentity,
    pins: &mut PinStore,
    host: &str,
) -> anyhow::Result<(TunnelReader, TunnelWriter)> {
    let mut stream = stream;
    let key = Sensitive::from_slice(&identity.x25519_seed_bytes());
    let mut hs: HS =
        HandshakeState::new(noise_xx(), true, PROLOGUE, Some(key), None, None, None);

    // msg1: -> e
    let msg1 = hs.write_message_vec(b"")?;
    stream.write_all(&msg1).await?;
    // msg2: <- e, ee, s, es
    let overhead = hs.get_next_message_overhead();
    let mut buf = vec![0u8; overhead];
    stream.read_exact(&mut buf).await?;
    let _ = hs.read_message_vec(&buf)?;
    // msg3: -> s, se
    let msg3 = hs.write_message_vec(b"")?;
    stream.write_all(&msg3).await?;

    let server_pub = hs
        .get_rs()
        .ok_or_else(|| anyhow::anyhow!("relay: no static key in handshake"))?;
    // TOFU on first contact, strict afterwards: a DIFFERENT relay at this
    // address must not be accepted (spoofed endpoint).
    pins.pin_or_verify(host, server_pub)?;
    pins.save()?;

    let (to, from) = hs.get_ciphers();
    let (rd, wr) = stream.into_split();
    Ok((
        TunnelReader { rd, ciph: from },
        TunnelWriter { wr, ciph: to },
    ))
}

/// Relay side: Noise_XX responder with the server's long-term key.
/// Returns the tunnel halves and the client's static key — the device
/// key the Join must claim (cross-checked by the caller).
pub async fn responder_handshake(
    stream: TcpStream,
    seed: &[u8; 32],
) -> anyhow::Result<(TunnelReader, TunnelWriter, [u8; 32])> {
    let mut stream = stream;
    let key = Sensitive::from_slice(seed);
    let mut hs: HS =
        HandshakeState::new(noise_xx(), false, PROLOGUE, Some(key), None, None, None);

    // msg1: <- e
    let overhead = hs.get_next_message_overhead();
    let mut buf = vec![0u8; overhead];
    stream.read_exact(&mut buf).await?;
    let _ = hs.read_message_vec(&buf)?;
    // msg2: -> e, ee, s, es
    let msg2 = hs.write_message_vec(b"")?;
    stream.write_all(&msg2).await?;
    // msg3: <- s, se
    let overhead = hs.get_next_message_overhead();
    let mut buf = vec![0u8; overhead];
    stream.read_exact(&mut buf).await?;
    let _ = hs.read_message_vec(&buf)?;

    let client_pub = hs
        .get_rs()
        .ok_or_else(|| anyhow::anyhow!("relay: no client static key in handshake"))?;
    let (i2r, r2i) = hs.get_ciphers();
    let (rd, wr) = stream.into_split();
    Ok((
        TunnelReader { rd, ciph: i2r },
        TunnelWriter { wr, ciph: r2i },
        client_pub,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn handshake_and_frames_roundtrip() {
        let server_seed = generate_seed();
        let client = DeviceIdentity::generate("tun-c").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            responder_handshake(stream, &server_seed).await.unwrap()
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let mut pins = PinStore::memory();
        let host = addr.to_string();
        let (mut rd, mut wr) =
            initiator_handshake(stream, &client, &mut pins, &host).await.unwrap();
        let (mut srd, mut swr, client_pub) = server_task.await.unwrap();

        // the relay key was TOFU-pinned for this host, and the server saw
        // the device key the client will claim
        assert_eq!(pins.get(&host), Some(&public_from_seed(&server_seed)));
        assert_eq!(client_pub, client.x25519_public);

        wr.send_frame(b"join-ish payload").await.unwrap();
        assert_eq!(srd.recv_frame().await.unwrap(), b"join-ish payload");
        swr.send_frame(b"challenge").await.unwrap();
        assert_eq!(rd.recv_frame().await.unwrap(), b"challenge");

        // a large frame survives the tunnel
        let big = vec![0xABu8; 300_000];
        wr.send_frame(&big).await.unwrap();
        assert_eq!(srd.recv_frame().await.unwrap(), big);
    }

    #[tokio::test]
    async fn initiator_rejects_a_relay_with_an_unpinned_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let host = addr.to_string();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = responder_handshake(stream, &generate_seed()).await;
        });

        // a wrong pre-existing pin = a different relay at this address
        let mut pins = PinStore::memory();
        let wrong = generate_seed();
        pins.pin_or_verify(&host, public_from_seed(&wrong)).unwrap();

        let stream = TcpStream::connect(addr).await.unwrap();
        let client = DeviceIdentity::generate("tun-x").unwrap();
        let res = initiator_handshake(stream, &client, &mut pins, &host).await;
        let msg = res.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(
            msg.contains("relay key mismatch"),
            "a spoofed relay must be refused, got: {msg:?}"
        );
        server_task.abort();
    }

    #[test]
    fn pin_store_tofu_then_strict() {
        let mut pins = PinStore::memory();
        let k1 = generate_seed();
        let k2 = generate_seed();
        assert!(pins.pin_or_verify("h:1", k1).is_ok());
        assert!(pins.pin_or_verify("h:1", k1).is_ok(), "the same key is fine");
        let err = pins.pin_or_verify("h:1", k2).unwrap_err();
        assert!(err.to_string().contains("mismatch"));
        assert!(
            pins.pin_or_verify("h:2", k2).is_ok(),
            "a different host pins independently"
        );
    }

    #[test]
    fn pin_store_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("sn-pins-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("relay_pins");

        // missing file: empty store
        assert!(PinStore::load(&path).get("h:1").is_none());

        let k = generate_seed();
        let mut pins = PinStore::load(&path);
        pins.pin_or_verify("h:1", k).unwrap();
        pins.save().unwrap();
        assert_eq!(PinStore::load(&path).get("h:1"), Some(&k));

        // garbage lines are skipped, nothing crashes
        std::fs::write(&path, "garbage\nh:2=zz\nh:3\n").unwrap();
        let re = PinStore::load(&path);
        assert!(re.get("h:1").is_none());
        assert!(re.get("h:2").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_store_save_creates_a_missing_parent_directory() {
        // Desktop regression: the pin file lives at <app_data>/spidernotes/
        // relay_pins and nothing in the app creates that subdirectory — the
        // first TOFU save failed with ENOENT and the relay loop retried
        // forever ("relay: No such file or directory (os error 2)").
        let dir = std::env::temp_dir().join(format!("sn-pins-{}", uuid::Uuid::new_v4()));
        let path = dir.join("spidernotes").join("relay_pins");

        let k = generate_seed();
        let mut pins = PinStore::load(&path);
        pins.pin_or_verify("h:1", k).unwrap();
        pins.save().unwrap();
        assert_eq!(PinStore::load(&path).get("h:1"), Some(&k));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fingerprint_is_stable_hex() {
        let k = generate_seed();
        let fp = fingerprint(&k);
        assert_eq!(fp.len(), 64);
        assert_eq!(fp, fingerprint(&k));
        assert_ne!(fp, fingerprint(&generate_seed()));
    }
}