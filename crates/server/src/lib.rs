//! SpiderNotes relay server.
//!
//! A stateless TCP relay with dynamic rooms:
//! - ONE global secret (configured at startup) gates all access. It is
//!   proved with an HMAC challenge and is never transmitted.
//! - Rooms are created by the FIRST client that joins a room name and
//!   deleted automatically when the last member leaves. Clients in the same
//!   room see each other's roster; nothing is shared between rooms.
//! - Sync frames are end-to-end encrypted (Noise_XK) between clients; the
//!   server only relays opaque ciphertext and counts bytes.
//! - A local control socket (line protocol over TCP) answers `help`,
//!   `rooms`, `members [room]`, `stats`, `quit` — for inspecting what is
//!   happening on the server.
//!
//! Logging: join/leave/room lifecycle/auth failures at INFO (default),
//! per-frame relay details at DEBUG (`RUST_LOG=debug`).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use spidernotes_p2p::relay::{
    random_nonce, read_frame, verify_room_proof, write_frame, encode, RelayMsg, RosterPeer,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// 0.5.9 hardening limits. Every one of these bounds memory a single
/// (untrusted) connection can force the server to hold.
const CHANNEL_CAP: usize = 64; // frames queued for one stalled member
const DEFAULT_MAX_CONNECTIONS: u32 = 128;
const DEFAULT_AUTH_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(1800); // 30 min
const AUTH_WINDOW: Duration = Duration::from_secs(60);
const AUTH_MAX_FAILURES: u32 = 10; // bad proofs per window per address
/// Join field caps: these strings are stored, logged and copied into every
/// roster broadcast, so an unbounded value is a memory amplifier.
const MAX_ROOM_NAME: usize = 128;
const MAX_MEMBER_NAME: usize = 128;

pub struct Member {
    pub name: String,
    pub x25519_pub: [u8; 32],
    pub addr: SocketAddr,
    pub joined_at: SystemTime,
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    /// Feeds this member's socket writer task. Bounded: a stalled member
    /// (blackhole socket) cannot queue unbounded frames.
    tx: mpsc::Sender<Vec<u8>>,
}

struct Room {
    created_at: SystemTime,
    members: HashMap<String, Member>,
}

#[derive(Default)]
struct Stats {
    connections: AtomicU64,
    auth_failures: AtomicU64,
    frames_relayed: AtomicU64,
    bytes_relayed: AtomicU64,
    ctrl_queries: AtomicU64,
}

/// Per-address bad-proof accounting for the auth rate limit. A window of
/// `AUTH_WINDOW`: once an address fails `AUTH_MAX_FAILURES` proofs inside
/// it, new connections from that address are dropped until the window
/// expires (online secret brute-force becomes ~10 guesses/minute/address).
struct AuthLimiter {
    attempts: Mutex<HashMap<IpAddr, (u32, SystemTime)>>,
}

impl AuthLimiter {
    fn new() -> Self {
        Self { attempts: Mutex::new(HashMap::new()) }
    }

    fn register_failure(&self, ip: IpAddr) {
        let mut m = self.attempts.lock().unwrap_or_else(|p| p.into_inner());
        let now = SystemTime::now();
        let e = m.entry(ip).or_insert((0, now));
        if now.duration_since(e.1).unwrap_or_default() > AUTH_WINDOW {
            *e = (0, now);
        }
        e.0 += 1;
    }

    fn blocked(&self, ip: IpAddr) -> bool {
        let m = self.attempts.lock().unwrap_or_else(|p| p.into_inner());
        m.get(&ip).is_some_and(|(n, t)| {
            *n >= AUTH_MAX_FAILURES
                && SystemTime::now().duration_since(*t).unwrap_or_default() <= AUTH_WINDOW
        })
    }
}

#[derive(Clone)]
pub struct Server {
    secret: Arc<String>,
    rooms: Arc<Mutex<HashMap<String, Room>>>,
    stats: Arc<Stats>,
    active: Arc<AtomicU32>,
    limiter: Arc<AuthLimiter>,
    auth_timeout: Duration,
    idle_timeout: Duration,
    max_connections: u32,
}

impl Server {
    pub fn new(secret: String) -> Self {
        Self {
            secret: Arc::new(secret),
            rooms: Arc::new(Mutex::new(HashMap::new())),
            stats: Arc::new(Stats::default()),
            active: Arc::new(AtomicU32::new(0)),
            limiter: Arc::new(AuthLimiter::new()),
            auth_timeout: DEFAULT_AUTH_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_connections: DEFAULT_MAX_CONNECTIONS,
        }
    }

    /// Test/override knobs (production defaults are generous).
    pub fn with_auth_timeout(mut self, d: Duration) -> Self {
        self.auth_timeout = d;
        self
    }

    pub fn with_idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = d;
        self
    }

    pub fn with_max_connections(mut self, n: u32) -> Self {
        self.max_connections = n;
        self
    }

    /// Data accept loop; runs until the listener errors.
    pub async fn run(self, listener: TcpListener) -> anyhow::Result<()> {
        loop {
            let (stream, peer) = listener.accept().await?;
            let s = self.clone();
            let n = s.active.fetch_add(1, Ordering::Relaxed) + 1;
            if n > s.max_connections {
                s.active.fetch_sub(1, Ordering::Relaxed);
                tracing::debug!(
                    "data connection {peer}: rejected (connection limit {n}/{} exceeded)",
                    s.max_connections
                );
                continue; // drop the stream
            }
            let _ = stream.set_nodelay(true);
            self.stats.connections.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                if let Err(e) = s.handle(stream, peer).await {
                    tracing::debug!("data connection {peer} ended: {e}");
                }
                s.active.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }

    /// Control accept loop (inspection socket); runs until it errors.
    pub async fn run_ctrl(self, listener: TcpListener) -> anyhow::Result<()> {
        loop {
            let (stream, peer) = listener.accept().await?;
            let s = self.clone();
            tokio::spawn(async move {
                if let Err(e) = s.handle_ctrl(stream, peer).await {
                    tracing::debug!("ctrl connection {peer} ended: {e}");
                }
            });
        }
    }

    // ---------- inspection (used by the control socket and tests) ----------

    /// One line per room: name, member count, age.
    pub fn room_lines(&self) -> Vec<String> {
        let rooms = lock_rooms(&self.rooms);
        let now = SystemTime::now();
        let mut names: Vec<&String> = rooms.keys().collect();
        names.sort();
        names
            .into_iter()
            .map(|n| {
                let r = &rooms[n];
                format!(
                    "{n}: {} member(s), created {} ago",
                    r.members.len(),
                    humanize(now.duration_since(r.created_at).unwrap_or_default())
                )
            })
            .collect()
    }

    /// One line per member of a room (or all rooms when `room` is None).
    pub fn member_lines(&self, room: Option<&str>) -> Vec<String> {
        let rooms = lock_rooms(&self.rooms);
        let now = SystemTime::now();
        let mut out = Vec::new();
        let mut names: Vec<&String> = rooms.keys().collect();
        names.sort();
        for n in names {
            if let Some(want) = room {
                if n != want {
                    continue;
                }
            }
            let r = &rooms[n];
            let mut ids: Vec<&String> = r.members.keys().collect();
            ids.sort();
            for d in ids {
                let m = &r.members[d];
                out.push(format!(
                    "{n}: {} [{}] @ {} — joined {} ago, {} frames, {} B",
                    m.name,
                    short_id(d),
                    m.addr,
                    humanize(now.duration_since(m.joined_at).unwrap_or_default()),
                    m.frames.load(Ordering::Relaxed),
                    m.bytes.load(Ordering::Relaxed),
                ));
            }
        }
        out
    }

    pub fn stats_line(&self) -> String {
        let s = &self.stats;
        format!(
            "connections {} (auth failures {}), relayed {} frames / {} B, ctrl queries {}",
            s.connections.load(Ordering::Relaxed),
            s.auth_failures.load(Ordering::Relaxed),
            s.frames_relayed.load(Ordering::Relaxed),
            s.bytes_relayed.load(Ordering::Relaxed),
            s.ctrl_queries.load(Ordering::Relaxed),
        )
    }

    /// Answer one control-socket command. Empty string = close the session.
    pub fn ctrl_command(&self, cmd: &str) -> String {
        self.stats.ctrl_queries.fetch_add(1, Ordering::Relaxed);
        let mut parts = cmd.split_whitespace();
        match parts.next() {
            Some("help") => {
                "commands: help, rooms, members [room], stats, quit\n".to_string()
            }
            Some("rooms") => {
                let lines = self.room_lines();
                if lines.is_empty() {
                    "(no rooms)\n".to_string()
                } else {
                    lines.join("\n") + "\n"
                }
            }
            Some("members") => {
                let want = parts.next();
                if let Some(w) = want {
                    if !lock_rooms(&self.rooms).contains_key(w) {
                        return format!("no such room: {w}\n");
                    }
                }
                let lines = self.member_lines(want);
                if lines.is_empty() {
                    "(no members)\n".to_string()
                } else {
                    lines.join("\n") + "\n"
                }
            }
            Some("stats") => self.stats_line() + "\n",
            Some("quit") | Some("") => String::new(),
            Some(other) => format!("unknown command {other:?} (try help)\n"),
            None => String::new(),
        }
    }

    // ---------- data connection ----------

    /// One client connection: join handshake + frame routing until drop.
    async fn handle(&self, stream: TcpStream, peer: SocketAddr) -> anyhow::Result<()> {
        // An address that burned its bad-proof budget is dropped at the door:
        // no handshake, no frames — the connection is closed immediately.
        if self.limiter.blocked(peer.ip()) {
            tracing::warn!("data connection {peer}: rejected (auth rate limit)");
            return Ok(());
        }
        let (rd, wr) = stream.into_split();
        let mut rd = rd;
        let mut wr = wr;

        // JOIN (an address that stalls the handshake is dropped, not held)
        let frame = match tokio::time::timeout(self.auth_timeout, read_frame(&mut rd)).await {
            Ok(f) => f?,
            Err(_) => {
                tracing::debug!("data connection {peer}: auth timeout");
                return Ok(());
            }
        };
        let RelayMsg::Join { room, device_id, name, x25519_pub, nonce: nc } =
            decode_frame(&frame)?
        else {
            anyhow::bail!("expected join");
        };
        // Peer-controlled strings are stored, logged and copied into every
        // roster broadcast: bound them, and require a real device id shape
        // (a garbage id would poison the roster and the member map).
        if room.len() > MAX_ROOM_NAME || name.len() > MAX_MEMBER_NAME {
            anyhow::bail!("join fields too long");
        }
        if !is_valid_device_id(&device_id) {
            anyhow::bail!("join device id is not a 64-hex device id");
        }

        // CHALLENGE + PROOF against the GLOBAL secret (never transmitted)
        let ns = random_nonce();
        write_frame(&mut wr, &RelayMsg::Challenge { nonce: ns }).await?;
        let frame = match tokio::time::timeout(self.auth_timeout, read_frame(&mut rd)).await {
            Ok(f) => f?,
            Err(_) => {
                tracing::debug!("data connection {peer}: auth timeout (proof)");
                return Ok(());
            }
        };
        let RelayMsg::Proof { mac } = decode_frame(&frame)? else {
            anyhow::bail!("expected proof");
        };
        if !verify_room_proof(&self.secret, &room, &nc, &ns, &mac) {
            self.stats.auth_failures.fetch_add(1, Ordering::Relaxed);
            self.limiter.register_failure(peer.ip());
            tracing::warn!("room {room}: auth FAILED from {peer} (bad secret)");
            let _ = write_frame(
                &mut wr,
                &RelayMsg::Err { message: "bad secret".into() },
            )
            .await;
            anyhow::bail!("bad secret from {peer}");
        }

        // everything the server sends to this member (roster updates, routed
        // frames, errors) goes through its tx; the writer task drains it to
        // the socket AFTER the welcome is sent. Bounded: a blackhole member
        // cannot queue unbounded frames (a full channel drops the frame —
        // that member's session times out, the server stays up).
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAP);

        // get-or-create the room; a device may only sit in one room at a
        // time. (Log lines stay OUTSIDE the lock — see `leave`.)
        let (created, roster, moved_from) = {
            let mut rooms = lock_rooms(&self.rooms);
            let mut moved_from: Option<String> = None;
            if let Some(old) = rooms
                .iter()
                .find(|(_, r)| r.members.contains_key(&device_id))
                .map(|(n, _)| n.clone())
            {
                rooms.get_mut(&old).unwrap().members.remove(&device_id);
                maybe_drop_room(&mut rooms, &old);
                broadcast_locked(&rooms, &old);
                moved_from = Some(old);
            }
            let created = !rooms.contains_key(&room);
            let r = rooms.entry(room.clone()).or_insert_with(|| {
                Room { created_at: SystemTime::now(), members: HashMap::new() }
            });
            r.members.insert(
                device_id.clone(),
                Member {
                    name: name.clone(),
                    x25519_pub,
                    addr: peer,
                    joined_at: SystemTime::now(),
                    frames: AtomicU64::new(0),
                    bytes: AtomicU64::new(0),
                    tx: out_tx.clone(),
                },
            );
            let roster = roster_locked(&rooms, &room, &device_id);
            broadcast_locked(&rooms, &room);
            (created, roster, moved_from)
        };
        if let Some(old) = moved_from {
            tracing::info!("{name} ({device_id}) @ {peer} moved: room {old} -> {room}");
        }
        tracing::info!(
            "room {room}: {} ({}) @ {peer} joined ({})",
            name,
            short_id(&device_id),
            if created { "new room" } else { "existing room" }
        );
        if write_frame(&mut wr, &RelayMsg::Ok { roster }).await.is_err() {
            self.leave(&room, &device_id, 0, 0);
            return Ok(());
        }
        // A write failure means the peer's socket is gone; without acting on
        // it the member entry (and its roster visibility) would linger until
        // the read side eventually errors — on a half-open TCP that can take
        // hours. Remove the member and tell the read loop to stop.
        let (writer_done_tx, mut writer_done_rx) = tokio::sync::oneshot::channel::<()>();
        let writer = tokio::spawn({
            let s = self.clone();
            let room = room.clone();
            let device_id = device_id.clone();
            async move {
                while let Some(bytes) = out_rx.recv().await {
                    if wr.write_all(&bytes).await.is_err() {
                        let (frames, bytes) = s.member_counters(&room, &device_id);
                        s.leave(&room, &device_id, frames, bytes);
                        let _ = writer_done_tx.send(());
                        break;
                    }
                }
            }
        });

        // route: socket in -> members; errors -> own socket via out_tx.
        // A connection that stops sending frames is dropped after the idle
        // timeout (an idle-forever connection otherwise pins a task, a
        // socket and a member slot until the network gives up on it).
        loop {
            let frame = tokio::select! {
                r = tokio::time::timeout(self.idle_timeout, read_frame(&mut rd)) => match r {
                    Ok(Ok(f)) => f,
                    Ok(Err(_)) => break,
                    Err(_) => {
                        tracing::debug!(
                            "room {room}: {} ({}) idle for {:?}, dropping",
                            name,
                            short_id(&device_id),
                            self.idle_timeout
                        );
                        break;
                    }
                },
                _ = &mut writer_done_rx => break,
            };
            let decoded = match decode_frame(&frame) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let RelayMsg::Data { to, session, payload } = decoded else {
                continue;
            };
            let target = {
                let rooms = lock_rooms(&self.rooms);
                rooms
                    .iter()
                    .find_map(|(rn, r)| {
                        r.members.get(&to).map(|m| {
                            (m.tx.clone(), rn.clone(), m.name.clone())
                        })
                    })
            };
            match target {
                Some((t, target_room, target_name)) => match t.try_send(encode(&RelayMsg::Data {
                    to: device_id.clone(),
                    session,
                    payload: payload.clone(),
                })) {
                    Ok(()) => {
                        self.stats.frames_relayed.fetch_add(1, Ordering::Relaxed);
                        self.stats
                            .bytes_relayed
                            .fetch_add(payload.len() as u64, Ordering::Relaxed);
                        {
                            let rooms = lock_rooms(&self.rooms);
                            if let Some(r) = rooms.get(&target_room) {
                                if let Some(m) = r.members.get(&to) {
                                    m.frames.fetch_add(1, Ordering::Relaxed);
                                    m.bytes.fetch_add(payload.len() as u64, Ordering::Relaxed);
                                }
                            }
                        }
                        tracing::debug!(
                            "room {room}: relayed {} B -> {target_name} ({to})",
                            payload.len()
                        );
                    }
                    Err(_) => tracing::debug!(
                        "room {room}: dropping {} B frame for {target_name} ({to}): channel full",
                        payload.len()
                    ),
                },
                None => {
                    let _ = out_tx.try_send(encode(&RelayMsg::Err {
                        message: "peer not in room".into(),
                    }));
                }
            }
        }

        let (frames, bytes) = self.member_counters(&room, &device_id);
        self.leave(&room, &device_id, frames, bytes);
        writer.abort();
        Ok(())
    }

    /// A member's relay counters `(0, 0)` when it is not in the room.
    fn member_counters(&self, room: &str, device_id: &str) -> (u64, u64) {
        let rooms = lock_rooms(&self.rooms);
        rooms
            .get(room)
            .and_then(|r| r.members.get(device_id))
            .map(|m| (
                m.frames.load(Ordering::Relaxed),
                m.bytes.load(Ordering::Relaxed),
            ))
            .unwrap_or((0, 0))
    }

    /// Remove a member; delete the room when it becomes empty. The log line
    /// is emitted OUTSIDE the lock: a panic in string handling (or the
    /// formatter) under the lock would poison the mutex and brick the server.
    fn leave(&self, room: &str, device_id: &str, frames: u64, bytes: u64) {
        let removed_name = {
            let mut rooms = lock_rooms(&self.rooms);
            let name = rooms
                .get(room)
                .and_then(|r| r.members.get(device_id))
                .map(|m| m.name.clone());
            let removed = rooms.get_mut(room).and_then(|r| r.members.remove(device_id)).is_some();
            if removed {
                maybe_drop_room(&mut rooms, room);
                broadcast_locked(&rooms, room);
            }
            removed.then_some(name).flatten()
        };
        if let Some(n) = removed_name {
            tracing::info!(
                "room {room}: {n} ({}) left ({frames} frames, {bytes} B relayed)",
                short_id(device_id)
            );
        }
    }

    // ---------- control connection ----------

    async fn handle_ctrl(&self, stream: TcpStream, peer: SocketAddr) -> std::io::Result<()> {
        let (rd, mut wr) = stream.into_split();
        let mut reader = BufReader::new(rd);
        tracing::info!("ctrl: session from {peer}");
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let cmd = line.trim();
                    if cmd.is_empty() {
                        continue;
                    }
                    tracing::info!("ctrl: {peer} > {cmd}");
                    let resp = self.ctrl_command(cmd);
                    if resp.is_empty() {
                        break;
                    }
                    wr.write_all(resp.as_bytes()).await?;
                }
                Err(e) => return Err(e),
            }
        }
        tracing::info!("ctrl: session from {peer} closed");
        Ok(())
    }
}

/// Delete a room when it is empty.
fn maybe_drop_room(rooms: &mut HashMap<String, Room>, room: &str) {
    if rooms.get(room).map(|r| r.members.is_empty()).unwrap_or(false) {
        tracing::info!("room {room} deleted (no members left)");
        rooms.remove(room);
    }
}

fn roster_locked(
    rooms: &HashMap<String, Room>,
    room: &str,
    except: &str,
) -> Vec<RosterPeer> {
    rooms
        .get(room)
        .map(|r| {
            r.members
                .iter()
                .filter(|(d, _)| d.as_str() != except)
                .map(|(d, m)| RosterPeer {
                    device_id: d.clone(),
                    name: m.name.clone(),
                    x25519_pub: m.x25519_pub,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Send the room roster to every member — each copy WITHOUT that member
/// itself. A self-entry would make the client offer the device as a sync
/// peer of itself (auto-sync targeting its own device id, a handshake that
/// fails on the frame that comes back to the same device).
fn broadcast_locked(rooms: &HashMap<String, Room>, room: &str) {
    let Some(r) = rooms.get(room) else {
        return;
    };
    for (d, m) in r.members.iter() {
        let roster = roster_locked(rooms, room, d);
        let frame = encode(&RelayMsg::Roster { roster });
        // try_send (bounded channel): a stalled member drops the roster
        // update rather than growing memory; the next roster change
        // re-broadcasts and a dead socket removes the member anyway.
        let _ = m.tx.try_send(frame);
    }
}

/// A device id is the hex of a 32-byte ed25519 public key: exactly 64
/// lowercase hex chars. Anything else is not a device (it would become a
/// roster entry and a member-map key).
fn is_valid_device_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// A short display form of a device id for logs. Char-boundary safe:
/// a byte-level slice on a multibyte id PANICS, and called under the rooms
/// lock that panic poisons the mutex — a permanent, unfixable server DoS
/// from a single relay participant's Join.
fn short_id(id: &str) -> String {
    if id.chars().count() <= 12 {
        id.to_string()
    } else {
        let head: String = id.chars().take(6).collect();
        let tail: String = id
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<char>>()
            .into_iter()
            .rev()
            .collect();
        format!("{head}…{tail}")
    }
}

fn humanize(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {}s", s / 60, s % 60)
    } else if s < 86400 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}d {}h", s / 86400, (s % 86400) / 3600)
    }
}

fn decode_frame(frame: &[u8]) -> anyhow::Result<RelayMsg> {
    spidernotes_p2p::relay::decode(frame).map_err(|e| anyhow::anyhow!("relay frame: {e}"))
}

/// Lock the rooms map, tolerating a poisoned mutex: a panic under the lock
/// (e.g. a bad string in a log line) must degrade to "skip this operation",
/// never kill every later inspection or route.
fn lock_rooms(rooms: &Mutex<HashMap<String, Room>>) -> MutexGuard<'_, HashMap<String, Room>> {
    rooms.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use spidernotes_p2p::relay::{random_nonce, read_frame, room_proof, write_frame, RosterPeer};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    const SECRET: &str = "test-secret";
    /// A well-formed 64-hex device id (the only shape real clients send).
    const DEV: &str = "a1b2c3d4e5f60718a1b2c3d4e5f60718a1b2c3d4e5f60718a1b2c3d4e5f60718";
    const DEV2: &str = "b2c3d4e5f6a70819b2c3d4e5f6a70819b2c3d4e5f6a70819b2c3d4e5f6a70819";

    async fn start(server: Server) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = server.run(listener).await;
        });
        (addr, task)
    }

    /// Full join handshake with the given secret (right or wrong).
    async fn join(
        s: &mut TcpStream,
        room: &str,
        device_id: &str,
        name: &str,
        secret: &str,
    ) -> Result<Vec<RosterPeer>, String> {
        let nc = random_nonce();
        write_frame(
            s,
            &RelayMsg::Join {
                room: room.into(),
                device_id: device_id.into(),
                name: name.into(),
                x25519_pub: [7u8; 32],
                nonce: nc,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        let frame = read_frame(s).await.map_err(|e| e.to_string())?;
        let RelayMsg::Challenge { nonce: ns } = decode_frame(&frame).map_err(|e| e.to_string())?
        else {
            return Err("expected challenge".into());
        };
        let mac = room_proof(secret, room, &nc, &ns);
        write_frame(s, &RelayMsg::Proof { mac })
            .await
            .map_err(|e| e.to_string())?;
        let frame = read_frame(s).await.map_err(|e| e.to_string())?;
        match decode_frame(&frame).map_err(|e| e.to_string())? {
            RelayMsg::Ok { roster } => Ok(roster),
            RelayMsg::Err { message } => Err(message),
            other => Err(format!("unexpected {other:?}")),
        }
    }

    // --- 0.5.9: relay hardening ---

    #[test]
    fn short_id_never_panics_on_multibyte() {
        // 5 ASCII bytes + multibyte chars (13 chars > 12, so it is elided):
        // byte 6 falls INSIDE a 2-byte char — a byte-level slice panics
        // here and (called under the rooms lock in leave()) poisons the
        // mutex: permanent server DoS.
        let s = short_id("aaaaaéééééééé");
        assert!(s.contains('…'), "long ids are elided: {s:?}");
        assert_eq!(short_id("日本語"), "日本語");
        assert_eq!(short_id("abcd1234efgh"), "abcd1234efgh");
    }

    #[test]
    fn poisoned_rooms_mutex_does_not_kill_inspection() {
        // Any panic under the rooms lock (e.g. a bad string in a log line)
        // must not turn every later inspection into a panic: the server
        // should treat a poisoned mutex as "keep working".
        let s = Server::new(SECRET.into());
        std::panic::catch_unwind(|| {
            let _g = s.rooms.lock().unwrap();
            panic!("simulated panic under the lock");
        })
        .unwrap_err();
        assert!(s.room_lines().is_empty());
        assert!(s.member_lines(None).is_empty());
        assert_eq!(s.member_counters("r", DEV), (0, 0));
        assert_eq!(s.ctrl_command("stats"), s.stats_line() + "\n");
    }

    /// Assert the server closed the connection (EOF or error) within the
    /// wait window — i.e. the server acted, instead of holding the
    /// connection forever. Late frames (e.g. the initial empty roster
    /// broadcast) are drained; only "no close by the deadline" fails.
    async fn expect_closed(stream: &mut TcpStream, label: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let wait = deadline.saturating_duration_since(std::time::Instant::now());
            match timeout(wait, read_frame(stream)).await {
                Ok(Ok(_)) => continue, // a frame — keep waiting for the close
                Ok(Err(_)) => return, // EOF — dropped as expected
                Err(_) => panic!("{label}: the server did not drop the connection in time"),
            }
        }
    }

    #[tokio::test]
    async fn auth_failures_are_rate_limited() {
        // A relay participant must not be able to probe the secret
        // unboundedly: after a burst of bad proofs the server stops
        // handshaking that address for the window.
        let s = Server::new(SECRET.into());
        let (addr, _task) = start(s).await;

        // ten failed handshakes, all from 127.0.0.1
        for _ in 0..10 {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            match join(&mut stream, "room1", DEV, "n", "wrong-secret").await {
                Err(msg) => assert!(
                    msg.contains("bad secret"),
                    "expected bad-secret, got {msg:?}"
                ),
                Ok(_) => panic!("wrong secret was accepted"),
            }
        }

        // the eleventh connection must be dropped WITHOUT a challenge
        let mut stream = TcpStream::connect(addr).await.unwrap();
        expect_closed(&mut stream, "rate-limited connection").await;
    }

    #[test]
    fn member_channel_is_bounded() {
        // A stalled member (blackhole socket) must not queue unbounded
        // frames: the member channel has a fixed capacity, and a full
        // channel rejects the next send (the frame is dropped, the
        // member's session times out, the server stays up).
        let (tx, _rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAP);
        let full = tx.clone();
        for i in 0..CHANNEL_CAP {
            full.try_send(vec![i as u8]).unwrap();
        }
        assert!(
            full.try_send(vec![99u8]).is_err(),
            "the member channel must be bounded at {CHANNEL_CAP} frames"
        );
        // and this is exactly the type Member carries
        let _m = Member {
            name: "n".into(),
            x25519_pub: [0u8; 32],
            addr: "127.0.0.1:0".parse().unwrap(),
            joined_at: SystemTime::now(),
            frames: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            tx,
        };
    }

    #[tokio::test]
    async fn idle_connection_is_dropped() {
        // A member that stops sending frames must not pin a task + socket
        // + member slot forever: after the idle timeout the server drops it.
        let s = Server::new(SECRET.into()).with_idle_timeout(Duration::from_secs(2));
        let (addr, _task) = start(s).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        join(&mut stream, "room1", DEV, "n", SECRET).await.expect("join ok");
        // now silence — the server must close the connection on its own
        expect_closed(&mut stream, "idle connection").await;
    }

    #[tokio::test]
    async fn stalled_handshake_is_dropped() {
        // A connection that never finishes the auth handshake must be
        // dropped, not held: a stalled handshake pins task + socket.
        let s = Server::new(SECRET.into()).with_auth_timeout(Duration::from_secs(2));
        let (addr, _task) = start(s).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        // send nothing at all
        expect_closed(&mut stream, "stalled handshake").await;
    }

    #[tokio::test]
    async fn connection_limit_is_enforced() {
        // The total number of data connections is bounded: beyond the
        // limit new connections are dropped at the door.
        let s = Server::new(SECRET.into())
            .with_max_connections(2)
            .with_idle_timeout(Duration::from_secs(60));
        let (addr, _task) = start(s).await;
        let mut c1 = TcpStream::connect(addr).await.unwrap();
        join(&mut c1, "room1", DEV, "n1", SECRET).await.expect("c1 admitted");
        let mut c2 = TcpStream::connect(addr).await.unwrap();
        join(&mut c2, "room1", DEV2, "n2", SECRET).await.expect("c2 admitted");
        // the third connection must be dropped (no challenge, just EOF)
        let mut c3 = TcpStream::connect(addr).await.unwrap();
        expect_closed(&mut c3, "connection over the limit").await;
    }

    #[tokio::test]
    async fn oversized_join_fields_are_rejected() {
        // Peer-controlled strings are stored, logged and copied into every
        // roster broadcast: an unbounded name/room is a memory amplifier.
        let s = Server::new(SECRET.into());
        let (addr, _task) = start(s).await;

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let name = "n".repeat(256);
        let r = join(&mut stream, "room1", DEV, &name, SECRET).await;
        assert!(
            r.is_err(),
            "an oversized join name must be rejected, got Ok roster"
        );

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let room = "r".repeat(256);
        let r = join(&mut stream, &room, DEV, "n", SECRET).await;
        assert!(r.is_err(), "an oversized room name must be rejected");
    }

    #[tokio::test]
    async fn join_with_malformed_device_id_is_rejected() {
        // The join device id becomes a member-map key and a roster entry:
        // only the real shape (64 lowercase hex) is admitted.
        let s = Server::new(SECRET.into());
        let (addr, _task) = start(s).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let r = join(&mut stream, "room1", "not-a-device-id", "n", SECRET).await;
        assert!(r.is_err(), "a malformed join device id must be rejected");
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let r = join(&mut stream, "room1", DEV, "n", SECRET).await;
        assert!(r.is_ok(), "a valid 64-hex device id must be admitted");
    }
}
