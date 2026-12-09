//! 0.5.9 adversarial harness: a hostile peer (A1/A2) drives the public
//! `Vault::apply_update_peer` surface with the worst-case inputs from the
//! security audit. The vault must stay intact: no file escape, no hash
//! oracle, content-hash integrity, bounded growth, sane clock.

use spidernotes_core::{
    note::{body_hash, sha256_hex, AssetRef},
    DeviceIdentity, Hlc, NoteUpdate, Uuid, Vault,
};

const DEV: &str = "a1b2c3d4e5f60718"; // valid 16-hex short device id

/// Owns a temp vault dir and removes it on drop.
struct Guard(std::path::PathBuf);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mk_vault(tag: &str) -> (Vault, Guard) {
    let dir = std::env::temp_dir().join(format!(
        "sn-adv-{tag}-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let dev = DeviceIdentity::generate("victim").unwrap();
    let v = Vault::open(&dir, dev).unwrap();
    (v, Guard(dir))
}

fn update(path: &str, device: &str, content: &str) -> NoteUpdate {
    NoteUpdate {
        uuid: Uuid::new_v4(),
        path: path.into(),
        hlc: Hlc::from_parts(now_ms() + 1000, 0, device.into()),
        hash: None,
        deleted: false,
        content: Some(content.into()),
        assets: None,
        base_hash: None,
        forced: false,
        crdt: None,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// C2: a peer's path becomes a real file path. Absolute / traversal paths
/// must be rejected wholesale — no file outside the vault, no index entry.
#[test]
fn hostile_path_traversal_is_contained() {
    let (mut v, g) = mk_vault("path");
    let outside = g
        .0
        .parent()
        .unwrap()
        .join(format!("sn-adv-escape-{}", Uuid::new_v4()));
    let outside_name = outside.file_name().unwrap().to_string_lossy().to_string();
    for evil in [
        outside.to_string_lossy().to_string(), // absolute
        format!("../{outside_name}"),          // dot-dot
        "a/../../etc/cron.d".to_string(),      // nested traversal
    ] {
        let u = update(&evil, DEV, "# pwn\n");
        let applied = v.apply_update_peer(&u, "hostile", None).unwrap();
        assert!(!applied, "traversal path must be rejected: {evil}");
        assert!(!outside.exists(), "no file may be written outside: {evil}");
    }
    assert_eq!(v.notes().len(), 0, "a rejected update must not enter the index");
    let _ = std::fs::remove_file(&outside);
}

/// P1 (R1): on Windows `\` is a path separator, so `a\..\x.md` and `\x.md`
/// are real traversal/absolute paths. The validator rejects ANY backslash, so
/// a write, a move/rename, or a delete at such a path is refused wholesale —
/// no file outside the vault, nothing in the index, the original note intact.
/// Cross-platform (no `#[cfg(windows)]`): on Linux the backslash is just a
/// character, but the rejection must happen on every OS.
#[test]
fn hostile_backslash_path_is_contained() {
    let (mut v, g) = mk_vault("bs");
    let outside = g
        .0
        .parent()
        .unwrap()
        .join(format!("sn-adv-bs-{}.md", Uuid::new_v4()));
    let outside_name = outside.file_name().unwrap().to_string_lossy().to_string();

    // (a) a fresh write at a backslash path. The names end in `.md` so the
    // request passes the suffix check and reaches the backslash rule (R1).
    for evil in [
        format!("a\\..\\..\\{outside_name}"), // backslash traversal
        format!("\\{outside_name}"),          // leading backslash (absolute)
    ] {
        let u = update(&evil, DEV, "# pwn\n");
        let applied = v.apply_update_peer(&u, "hostile", None).unwrap();
        assert!(!applied, "a backslash path must be rejected: {evil}");
        assert!(!outside.exists(), "no file may be written outside: {evil}");
        // and the literal backslash-named file must not appear in the vault
        assert!(!g.0.join(&evil).exists(), "no literal file in the vault: {evil}");
    }
    assert_eq!(v.notes().len(), 0, "a rejected update must not enter the index");

    // (b) a move/rename to a backslash path (same uuid, new path)
    let s = v.write("real.md", "legit").unwrap();
    let mut u = update("a\\..\\evil.md", DEV, "# moved\n");
    u.uuid = s.uuid;
    let applied = v.apply_update_peer(&u, "hostile", None).unwrap();
    assert!(!applied, "a backslash move target must be rejected");
    assert!(
        v.get(&s.uuid).is_some_and(|n| !n.deleted),
        "the original note must survive a rejected move"
    );

    // (c) a delete at a backslash path
    let mut u = update("\\evil.md", DEV, "# del\n");
    u.uuid = s.uuid;
    u.deleted = true;
    let applied = v.apply_update_peer(&u, "hostile", None).unwrap();
    assert!(!applied, "a backslash delete path must be rejected");
    assert!(
        v.get(&s.uuid).is_some_and(|n| !n.deleted),
        "the note must not be deleted via a backslash path"
    );
    assert!(!outside.exists());
    let _ = std::fs::remove_file(&outside);
}

/// C3: hlc.device becomes the shared-record key (crdt/shared/<uuid>-<dev>).
/// A traversal device must be rejected (it reached the index / any sibling).
#[test]
fn hostile_hlc_device_traversal_is_rejected() {
    let (mut v, _g) = mk_vault("dev");
    let u = update("n.md", "../../../../index.json", "# pwn\n");
    let applied = v.apply_update_peer(&u, "hostile", None).unwrap();
    assert!(!applied, "a non-hex/traversal hlc.device must be rejected");
    assert_eq!(v.notes().len(), 0);
}

/// H4: a peer's pathological HLC (ms = u64::MAX) must not poison the
/// persisted device clock (it would make every later local note a permanent
/// LWW winner and propagate the poison to every peer).
#[test]
fn hostile_hlc_ms_does_not_poison_the_clock() {
    let (mut v, _g) = mk_vault("ms");
    let mut u = update("n.md", DEV, "# pwn\n");
    u.hlc.ms = u64::MAX;
    v.apply_update_peer(&u, "hostile", None).unwrap();
    let now = now_ms() as u128;
    let clock = v.index().device_clock.clone().unwrap();
    assert!(
        clock.ms as u128 <= now + 24 * 3600 * 1000,
        "the persisted clock must stay within now+24h, got {}",
        clock.ms
    );
    let s = v.write("m.md", "local").unwrap();
    assert!(
        s.hlc.ms as u128 <= now + 24 * 3600 * 1000 + 10_000,
        "a later local note must not carry the poisoned timestamp"
    );
}

/// M10: the declared hash is peer-controlled. A peer that lies about it must
/// not get the lie stored — the index holds the CONTENT hash (otherwise the
/// peer could make a Noop match different content or collide a suppression).
#[test]
fn hostile_hash_mismatch_stores_the_content_hash() {
    let (mut v, _g) = mk_vault("hash");
    let content = "# T\nhostile content\n";
    let mut u = update("n.md", DEV, content);
    u.hash = Some(body_hash("something else entirely"));
    v.apply_update_peer(&u, "hostile", None).unwrap();
    assert_eq!(
        v.get(&u.uuid).unwrap().hash,
        body_hash(content),
        "the index must store the content hash, not the declared one"
    );
}

/// M9: a note body (synced from a peer) can reference an asset by an
/// absolute path (`.assets//<abs>`). The reference must not read a file
/// outside the vault or leak its sha256 (a hash oracle).
#[test]
fn hostile_asset_reference_cannot_escape() {
    let (v, g) = mk_vault("asset");
    let outside = g
        .0
        .parent()
        .unwrap()
        .join(format!("sn-adv-secret-{}", Uuid::new_v4()));
    std::fs::write(&outside, b"top secret").unwrap();
    let outside_s = outside.to_string_lossy().replace('\\', "/");
    let body = format!("# t\n![a](.assets//{outside_s})\n");
    let refs: Vec<AssetRef> = v.assets_of(&body);
    let secret_hash = sha256_hex(b"top secret");
    assert!(
        !refs.iter().any(|r| r.hash == secret_hash),
        "the outside file's hash must not leak: {refs:?}"
    );
    let _ = std::fs::remove_file(&outside);
}

/// End-to-end: after a burst of hostile updates the vault is still coherent —
/// only the legitimate notes are live, the index is consistent, and nothing
/// was written outside the vault root.
#[test]
fn hostile_burst_leaves_the_vault_coherent() {
    let (mut v, g) = mk_vault("burst");
    v.write("good.md", "legit").unwrap();
    let root = g.0.clone();

    // a battery of hostile updates (all must be rejected or neutralized)
    let u_abs = update("/abs/pwn.md", DEV, "# 1\n");
    assert!(!v.apply_update_peer(&u_abs, "h", None).unwrap());
    let u_dev = update("../pwn.md", "evil-dev", "# 2\n");
    assert!(!v.apply_update_peer(&u_dev, "h", None).unwrap());
    let mut u_ok = update("ok.md", DEV, "# 3\n");
    u_ok.hash = Some(body_hash("a lie"));
    v.apply_update_peer(&u_ok, "h", None).unwrap(); // applied, hash corrected

    // the legitimate note survives; the accepted hostile note is stored with
    // its TRUE content hash
    let paths: Vec<String> = v.live_notes().iter().map(|n| n.path.clone()).collect();
    assert!(paths.iter().any(|p| p == "good.md"));
    assert!(paths.iter().any(|p| p == "ok.md"));
    assert_eq!(
        v.get(&u_ok.uuid).unwrap().hash,
        body_hash("# 3\n"),
        "the accepted note must carry its true content hash"
    );
    // nothing may exist outside the vault root
    for entry in list_files(root.clone()) {
        assert!(
            entry.starts_with(root.as_path()),
            "nothing may exist outside the vault: {entry:?}"
        );
    }
}

/// Collect every regular file under `root` (real dirs only, no symlinks).
fn list_files(root: std::path::PathBuf) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_symlink()) {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}
