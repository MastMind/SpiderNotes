//! SpiderNotes relay server binary.
//!
//! Usage:
//!   spidernotes-server --secret "a-long-random-secret" \
//!       [--host 0.0.0.0] [--port 8788] [--ctrl 127.0.0.1:8789] \
//!       [--key-file spidernotes-relay.key]
//!
//! One global secret guards the whole server; rooms are created by clients
//! on first join (same room name = same group) and deleted when empty.
//! The control socket answers `help` / `rooms` / `members [room]` /
//! `stats` / `quit` — e.g. `nc 127.0.0.1 8789`.
//!
//! Logging: INFO by default (join/leave/rooms/auth), per-frame details with
//! RUST_LOG=debug.

use std::net::{SocketAddr, ToSocketAddrs};

use spidernotes_p2p::relay::check_secret_strength;
use spidernotes_server::Server;
use tokio::net::TcpListener;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_target(false)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut host = "0.0.0.0".to_string();
    let mut port: u16 = 8788;
    let mut secret: Option<String> = None;
    let mut ctrl: SocketAddr = "127.0.0.1:8789".parse()?;
    let mut key_file: Option<std::path::PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                i += 1;
                host = args.get(i).cloned().unwrap_or_else(|| die("--host requires a value"));
            }
            "--port" => {
                i += 1;
                port = args.get(i).and_then(|s| s.parse().ok()).unwrap_or_else(|| {
                    die("--port requires a number")
                });
            }
            "--secret" => {
                i += 1;
                let s = args.get(i).cloned().unwrap_or_else(|| die("--secret requires a value"));
                if s.trim().is_empty() {
                    die("--secret must not be empty");
                }
                secret = Some(s);
            }
            "--ctrl" => {
                i += 1;
                let s = args.get(i).cloned().unwrap_or_else(|| die("--ctrl requires a value"));
                ctrl = s
                    .to_socket_addrs()
                    .ok()
                    .and_then(|mut it| it.next())
                    .unwrap_or_else(|| die("--ctrl must be HOST:PORT, e.g. 127.0.0.1:8789"));
            }
            "--key-file" => {
                i += 1;
                key_file =
                    Some(args.get(i).cloned().unwrap_or_else(|| die("--key-file requires a value")).into());
            }
            other => {
                eprintln!("unknown argument {other}");
                usage();
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let secret = resolve_secret(secret).unwrap_or_else(|| {
        eprintln!("--secret is required (one shared secret for the whole server) — or set SPIDERNOTES_SECRET");
        usage();
        std::process::exit(2);
    });
    // G3: the room secret is the only gate on a room, and the relay
    // operator sees the proof inside the tunnel — refuse to start with a
    // weak one instead of guarding a brute-forceable room.
    if let Err(msg) = check_secret_strength(&secret) {
        die(&format!("--secret is too weak: {msg}"));
    }

    // H9: the relay's long-term identity. Stable across restarts (the key
    // file) — a changing fingerprint looks like a spoofed relay to every
    // client that pinned the old one.
    let key_file = key_file.unwrap_or_else(|| std::path::PathBuf::from("spidernotes-relay.key"));
    let server = Server::with_key_file(secret, key_file.clone())?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let listener = TcpListener::bind((host.as_str(), port)).await?;
        let ctrl_listener = TcpListener::bind(ctrl).await?;
        println!(
            "SpiderNotes relay server listening on {} (control: {ctrl})",
            listener.local_addr()?
        );
        tracing::info!(
            "relay server started on {}, control socket on {ctrl}",
            listener.local_addr()?
        );
        tracing::info!(
            "relay identity fingerprint: {} (key file {}) — clients pin it on \
             first connect; verify it out-of-band before the first connection",
            server.fingerprint(),
            key_file.display()
        );
        tokio::select! {
            r = server.clone().run(listener) => r,
            r = server.run_ctrl(ctrl_listener) => r,
        }
    })
}

fn usage() {
    eprintln!(
        "usage: spidernotes-server --secret SECRET [--host H] [--port P] [--ctrl HOST:PORT] [--key-file PATH]"
    );
    eprintln!("the secret may also come from the SPIDERNOTES_SECRET env var (the flag wins)");
    eprintln!("rooms are created by clients (same --room value = same group); empty rooms are deleted automatically");
    eprintln!("--key-file: the relay's long-term identity (default spidernotes-relay.key); its fingerprint is logged at start and pinned by clients on first connect");
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    usage();
    std::process::exit(2);
}

/// The `--secret` flag wins; otherwise the `SPIDERNOTES_SECRET` env var.
/// The env var keeps the secret out of `ps`/argv. Empty/whitespace is
/// treated as absent.
fn resolve_secret(flag: Option<String>) -> Option<String> {
    flag.or_else(|| std::env::var("SPIDERNOTES_SECRET").ok())
        .filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    // one test, sequential steps: the env var is process-global and the
    // test threads would race on it
    #[test]
    fn resolve_secret_precedence() {
        std::env::set_var("SPIDERNOTES_SECRET", "env-secret");
        assert_eq!(resolve_secret(Some("flag".into())).as_deref(), Some("flag"));
        assert_eq!(resolve_secret(None).as_deref(), Some("env-secret"));
        std::env::set_var("SPIDERNOTES_SECRET", "   ");
        assert_eq!(resolve_secret(None), None, "a blank env secret is absent");
        std::env::remove_var("SPIDERNOTES_SECRET");
        assert_eq!(resolve_secret(None), None);
    }
}
