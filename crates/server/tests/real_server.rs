//! End-to-end tests against the REAL server (crates/server): dynamic rooms,
//! global secret, room isolation, empty-room deletion, control socket.

use spidernotes_core::{DeviceIdentity, TrustStore, Vault};
 use spidernotes_p2p::agent::{
    sync_initiator, sync_responder, DEFAULT_MAX_SESSION_PAYLOAD,
  };
use spidernotes_p2p::relay::{
    decode as relay_body_decode, encode, RelayMsg, PROTOCOL_VERSION,
};
use spidernotes_p2p::relay_tunnel::{initiator_handshake, PinStore};
use spidernotes_p2p::server_client::{ServerClient, ServerEvent};
use spidernotes_server::Server;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

#[tokio::test]
async fn real_server_relays_sync_between_two_clients() {
    let dir_a = std::env::temp_dir().join(format!("sn-srv-a-{}", uuid::Uuid::new_v4()));
    let dir_b = std::env::temp_dir().join(format!("sn-srv-b-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();

    let id_a = DeviceIdentity::generate("srv-a").unwrap();
    let id_b = DeviceIdentity::generate("srv-b").unwrap();
    let trust_a = TrustStore::memory();
    trust_a.add(&id_b.id, &id_b.name).unwrap();
    let trust_b = TrustStore::memory();
    trust_b.add(&id_a.id, &id_a.name).unwrap();

    let mut vault_a = Vault::open(&dir_a, id_a.clone()).unwrap();
    vault_a.write("real.md", "via the real server").unwrap();
    let mut vault_b = Vault::open(&dir_b, id_b.clone()).unwrap();

    let server = Server::new("s3cret".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        server.run(listener).await
    });
    let mut pins = PinStore::memory();

    // A joins first and CREATES the room
    let (client_a, roster_a) =
        ServerClient::connect(addr, "family", "s3cret", &id_a, &mut pins).await.unwrap();
    assert!(roster_a.is_empty(), "A joins first, room created empty");
    let handle_a = client_a.handle();
    let (ev_tx_a, mut ev_rx_a) = mpsc::unbounded_channel::<ServerEvent>();
    let a_task = tokio::spawn(async move {
        client_a.run(ev_tx_a).await
    });

    // B joins the same room and sees A
    let (client_b, roster_b) =
        ServerClient::connect(addr, "family", "s3cret", &id_b, &mut pins).await.unwrap();
    assert_eq!(roster_b.len(), 1, "B sees A");
    assert_eq!(roster_b[0].device_id, id_a.id);
    let (ev_tx_b, mut ev_rx_b) = mpsc::unbounded_channel::<ServerEvent>();
    let b_task = tokio::spawn(async move {
        client_b.run(ev_tx_b).await
    });

    // A learns of B through the roster broadcast
    let b_pub = loop {
        match ev_rx_a.try_recv() {
            Ok(ServerEvent::RosterUpdated(r)) => {
                if let Some(p) = r.iter().find(|p| p.device_id == id_b.id) {
                    break p.x25519_pub;
                }
            }
            Ok(_) => {}
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
        }
    };

    // A opens a relay session to B and runs the initiator
    let stream = handle_a.open_session(&id_b.id).expect("open session");
    let sync_task = tokio::spawn({
        let id_a = id_a.clone();
        let trust_a = trust_a.clone(); // Clone shares the same store (TOFU pins land in it)
        async move {
            let mut v = vault_a;
            sync_initiator(stream, &id_a, &trust_a, b_pub, &mut v, true, DEFAULT_MAX_SESSION_PAYLOAD).await
        }
    });

    // B surfaces the incoming session and runs the responder
    let incoming = loop {
        match ev_rx_b.try_recv() {
            Ok(ServerEvent::Incoming { devid, stream }) => {
                assert_eq!(devid, id_a.id);
                break stream;
            }
            Ok(_) => {}
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
        }
    };
    let responder = tokio::spawn({
        let id_b = id_b.clone();
        async move {
            let mut v = vault_b;
            let r = sync_responder(incoming, &id_b, &mut v, &trust_b, true, DEFAULT_MAX_SESSION_PAYLOAD).await;
            (r, v)
        }
    });

    let (res_a, res_b) = tokio::join!(sync_task, responder);
    let report_a = res_a.unwrap().unwrap();
    let (report_b, vault_b) = res_b.unwrap();
    let report_b = report_b.unwrap();
    assert!(report_a.sent >= 1, "A sent its note");
    assert!(report_b.applied >= 1, "B applied A's note");
    let on_b = vault_b.live_notes().into_iter().find(|n| n.path == "real.md");
    assert!(on_b.is_some(), "note arrived at B through the real server");

    a_task.abort();
    b_task.abort();
    server_task.abort();
    let _ = trust_a;
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[tokio::test]
async fn real_server_rejects_bad_secret() {
    let server = Server::new("right".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        server.run(listener).await
    });
    let id = DeviceIdentity::generate("x").unwrap();
    let mut pins = PinStore::memory();
    let res = ServerClient::connect(addr, "room", "WRONG", &id, &mut pins).await;
    assert!(res.is_err(), "wrong global secret must be rejected");
    server_task.abort();
}

#[tokio::test]
async fn rooms_are_dynamic_isolated_and_deleted_when_empty() {
    let server = Server::new("s".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server_task = tokio::spawn({
        let s = server.clone();
        async move { s.run(listener).await }
    });

    let mut pins = PinStore::memory();
    // A creates room "one"
    let id_a = DeviceIdentity::generate("rm-a").unwrap();
    let (client_a, _) = ServerClient::connect(addr, "one", "s", &id_a, &mut pins).await.unwrap();
    let (ev_tx_a, _ev_rx_a) = mpsc::unbounded_channel::<ServerEvent>();
    let a_task = tokio::spawn(async move {
        client_a.run(ev_tx_a).await
    });
    assert_eq!(server.room_lines().len(), 1, "room created on first join");
    assert!(server
        .room_lines()
        .join("\n")
        .contains("one: 1 member(s)"));

    // B creates a different room "two": isolated roster
    let id_b = DeviceIdentity::generate("rm-b").unwrap();
    let (client_b, roster_b) =
        ServerClient::connect(addr, "two", "s", &id_b, &mut pins).await.unwrap();
    assert!(roster_b.is_empty(), "different room must not see A");
    let (ev_tx_b, _ev_rx_b) = mpsc::unbounded_channel::<ServerEvent>();
    let b_task = tokio::spawn(async move {
        client_b.run(ev_tx_b).await
    });
    assert_eq!(server.room_lines().len(), 2, "two independent rooms");

    // C joins room "two": sees B, not A
    let id_c = DeviceIdentity::generate("rm-c").unwrap();
    let (client_c, roster_c) =
        ServerClient::connect(addr, "two", "s", &id_c, &mut pins).await.unwrap();
    assert_eq!(roster_c.len(), 1);
    assert_eq!(roster_c[0].device_id, id_b.id);
    let (ev_tx_c, _ev_rx_c) = mpsc::unbounded_channel::<ServerEvent>();
    let c_task = tokio::spawn(async move {
        client_c.run(ev_tx_c).await
    });

    // A leaves -> room "one" is deleted automatically
    a_task.abort();
    // the server notices the drop asynchronously; give it a moment
    for _ in 0..50 {
        if server.room_lines().is_empty() || !server.room_lines().join("\n").contains("one:") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        !server.room_lines().join("\n").contains("one:"),
        "empty room must be deleted: {}",
        server.room_lines().join("\n")
    );

    b_task.abort();
    c_task.abort();
    server_task.abort();
}

/// Drive the control socket like a human would with `nc`: send one command,
/// read one response line (responses here are single-line).
 async fn ctrl_query(stream: &mut TcpStream, line: &str) -> String {
    stream
        .write_all(format!("{line}\n").as_bytes())
        .await
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut l = String::new();
    reader.read_line(&mut l).await.unwrap();
    l
}

#[tokio::test]
async fn control_socket_reports_rooms_members_stats() {
    let server = Server::new("s".to_string());
    let data_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let data_addr: SocketAddr = data_listener.local_addr().unwrap();
    let ctrl_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ctrl_addr: SocketAddr = ctrl_listener.local_addr().unwrap();
    let server_task = tokio::spawn({
        let s = server.clone();
        async move { s.run(data_listener).await }
    });
    let ctrl_task = tokio::spawn({
        let s = server.clone();
        async move { s.run_ctrl(ctrl_listener).await }
    });

    // a member in room "office"
    let id = DeviceIdentity::generate("ctrl-member").unwrap();
    let mut pins = PinStore::memory();
    let (client, _) = ServerClient::connect(data_addr, "office", "s", &id, &mut pins).await.unwrap();
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<ServerEvent>();
    let c_task = tokio::spawn(async move {
        client.run(ev_tx).await
    });
    // let the join land
    for _ in 0..50 {
        if !server.room_lines().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let mut stream = TcpStream::connect(ctrl_addr).await.unwrap();
    let rooms = ctrl_query(&mut stream, "rooms").await;
    assert!(rooms.contains("office: 1 member(s)"), "rooms: {rooms}");
    let members = ctrl_query(&mut stream, "members").await;
    assert!(members.contains("ctrl-member"), "members: {members}");
    assert!(members.contains("office:"), "members: {members}");
    let stats = ctrl_query(&mut stream, "stats").await;
    assert!(stats.contains("connections"), "stats: {stats}");
    assert!(stats.contains("auth failures"), "stats: {stats}");
    let unknown = ctrl_query(&mut stream, "bogus").await;
    assert!(unknown.contains("unknown command"), "bogus: {unknown}");
    ctrl_query(&mut stream, "quit").await;
    drop(stream);

    c_task.abort();
    server_task.abort();
    ctrl_task.abort();
}

/// H9 (0.6.0): a network observer on the client<->relay connection — or the
/// relay host itself, for everything outside the E2E sync payloads — must
/// not see join metadata: the room name, device ids, member names, the
/// roster. Before 0.6 the whole join phase was plaintext TCP: anyone on the
/// path captured the HMAC proof material for an OFFLINE brute-force of the
/// room secret and read who is online, from where, with which name.
#[tokio::test]
async fn join_metadata_is_not_visible_to_a_connection_observer() {
    let id_a = DeviceIdentity::generate("srv-a").unwrap();
    let id_b = DeviceIdentity::generate("srv-b").unwrap();

    let server = Server::new("s3cret".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let real_addr: SocketAddr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        server.run(listener).await
    });

    // A blind MITM proxy that records every byte in both directions.
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let proxy_task = tokio::spawn({
        let log = log.clone();
        async move {
            loop {
                let Ok((client, _)) = proxy.accept().await else {
                    break;
                };
                let Ok(upstream) = TcpStream::connect(real_addr).await else {
                    break;
                };
                let (mut cr, mut cw) = client.into_split(); // cr: from client, cw: to client
                let (mut ur, mut uw) = upstream.into_split(); // ur: from server, uw: to server
                let log_c2s = log.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    loop {
                        match cr.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                log_c2s.lock().unwrap().extend_from_slice(&buf[..n]);
                                if uw.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
                let log_s2c = log.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    loop {
                        match ur.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                log_s2c.lock().unwrap().extend_from_slice(&buf[..n]);
                                if cw.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        }
    });

    let mut pins = PinStore::memory();
    // Both clients connect THROUGH the proxy; B's join also makes the
    // roster broadcast (ids + names) flow back to A through it.
    let (client_a, roster_a) =
        ServerClient::connect(proxy_addr, "family", "s3cret", &id_a, &mut pins)
            .await
            .unwrap();
    assert!(roster_a.is_empty());
    let (ev_tx_a, mut ev_rx_a) = mpsc::unbounded_channel::<ServerEvent>();
    let a_task = tokio::spawn(async move {
        client_a.run(ev_tx_a).await
    });
    let (client_b, _) =
        ServerClient::connect(proxy_addr, "family", "s3cret", &id_b, &mut pins)
            .await
            .unwrap();
    let (ev_tx_b, _ev_rx_b) = mpsc::unbounded_channel::<ServerEvent>();
    let b_task = tokio::spawn(async move {
        client_b.run(ev_tx_b).await
    });

    // Wait until the roster broadcast actually reached A — this proves the
    // broadcast bytes flowed through the proxy recorder (a test that never
    // saw the broadcast would pass its assertions vacuously).
    let mut waited = 0;
    let got_broadcast = loop {
        match ev_rx_a.try_recv() {
            Ok(ServerEvent::RosterUpdated(r)) if r.iter().any(|p| p.device_id == id_b.id) => {
                break true
            }
            Ok(_) => {}
            Err(_) => {
                waited += 1;
                if waited > 250 {
                    break false;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    };
    assert!(
        got_broadcast,
        "test infrastructure: the roster broadcast never reached A through the proxy"
    );
    // let the broadcast bytes land in the proxy recorder
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let rec = log.lock().unwrap().clone();
    assert!(!rec.is_empty(), "test infrastructure: the proxy recorded nothing");
    let text = String::from_utf8_lossy(&rec);
    for needle in ["family", id_a.id.as_str(), id_b.id.as_str(), "srv-a", "srv-b"] {
        assert!(
            !text.contains(needle),
            "H9: an observer of the relay connection sees {needle:?} in plaintext \
             ({} bytes captured)",
            rec.len()
        );
    }

    a_task.abort();
    b_task.abort();
    proxy_task.abort();
    server_task.abort();
}

/// H9: the relay's identity must be STABLE across restarts — a changing
/// fingerprint looks like a "spoofed relay" to every client that pinned
/// the old key. `with_key_file` persists the seed; the file is private
/// (0600); garbage is a loud error, not a silent fallback.
#[test]
fn server_key_file_persists_the_relay_identity() {
    let dir = std::env::temp_dir().join(format!("sn-keyfile-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("relay.key");

    // first start: the key file is created (32-byte seed, private)
    let s1 = Server::with_key_file("s".into(), path.clone()).unwrap();
    let raw = std::fs::read(&path).unwrap();
    assert_eq!(raw.len(), 32, "the key file holds the 32-byte seed");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the key file must be private");
    }

    // restart: the SAME identity
    let s2 = Server::with_key_file("s".into(), path.clone()).unwrap();
    assert_eq!(s1.fingerprint(), s2.fingerprint());
    assert_eq!(s1.identity_pub(), s2.identity_pub());

    // a different key file = a different identity
    let s3 = Server::with_key_file("s".into(), dir.join("other.key")).unwrap();
    assert_ne!(s1.fingerprint(), s3.fingerprint());

    // garbage is a loud error, not a silent fallback
    std::fs::write(dir.join("bad.key"), b"not-32-bytes").unwrap();
    assert!(Server::with_key_file("s".into(), dir.join("bad.key")).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

/// H9/H8 at the transport layer: the Join must claim the key the Noise
/// handshake PROVED. A client claiming a different (e.g. publicly known)
/// device key without proving it is refused before the room logic sees it.
#[tokio::test]
async fn join_must_claim_the_key_the_handshake_proved() {
    let server = Server::new("s3cret".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server_task = tokio::spawn({
        let s = server.clone();
        async move { s.run(listener).await }
    });

    let id_a = DeviceIdentity::generate("claim-a").unwrap();
    let id_b = DeviceIdentity::generate("claim-b").unwrap();

    // A hand-built client: it completes the Noise handshake with id_a's
    // key, then sends a Join claiming id_b's key — public information
    // anyone could CLAIM, but only id_b can PROVE.
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut pins = PinStore::memory();
    let (mut rd, mut wr) =
        initiator_handshake(stream, &id_a, &mut pins, &addr.to_string()).await.unwrap();
    let join = RelayMsg::Join {
        room: "family".into(),
        device_id: id_a.id.clone(),
        name: id_a.name.clone(),
        x25519_pub: id_b.x25519_public, // WRONG: the handshake proved id_a's key
        nonce: [7u8; 32],
        version: PROTOCOL_VERSION,
    };
    wr.send_frame(&encode(&join)).await.unwrap();

    let frame = rd.recv_frame().await.unwrap();
    assert!(frame.len() >= 4, "the server must answer, got {} bytes", frame.len());
    let msg = relay_body_decode(&frame[4..]).unwrap();
    match msg {
        RelayMsg::Err { message } => assert!(
            message.contains("transport key"),
            "the refusal must explain why, got: {message}"
        ),
        other => panic!("a Join claiming an unproved key must be refused, got: {other:?}"),
    }

    // the refused device is in NO room
    assert!(server.room_lines().is_empty(), "rooms: {}", server.room_lines().join("; "));
    server_task.abort();
}

/// G2: a client from a different protocol MAJOR speaks different
/// semantics — the server refuses it with a clear, named error instead
/// of accepting an incompatible join or failing obscurely downstream.
#[tokio::test]
async fn join_with_a_mismatched_protocol_version_is_refused() {
    let server = Server::new("s3cret".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server_task = tokio::spawn({
        let s = server.clone();
        async move { s.run(listener).await }
    });

    let id = DeviceIdentity::generate("ver-client").unwrap();
    let stream = TcpStream::connect(addr).await.unwrap();
    let mut pins = PinStore::memory();
    let (mut rd, mut wr) =
        initiator_handshake(stream, &id, &mut pins, &addr.to_string()).await.unwrap();
    // a 0.5.x-era client: major 5 ≠ 6
    let join = RelayMsg::Join {
        room: "family".into(),
        device_id: id.id.clone(),
        name: id.name.clone(),
        x25519_pub: id.x25519_public,
        nonce: [3u8; 32],
        version: 51000,
    };
    wr.send_frame(&encode(&join)).await.unwrap();

    let frame = rd.recv_frame().await.unwrap();
    assert!(frame.len() >= 4, "the server must answer, got {} bytes", frame.len());
    let msg = relay_body_decode(&frame[4..]).unwrap();
    match msg {
        RelayMsg::Err { message } => assert!(
            message.contains("protocol version mismatch"),
            "the refusal must name the problem, got: {message}"
        ),
        other => panic!("a mismatched protocol version must be refused, got: {other:?}"),
    }
    assert!(server.room_lines().is_empty(), "a refused join creates no room");
    server_task.abort();
}
