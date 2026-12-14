use super::*;
use super::trash::MAX_TRASH_BYTES;
use crate::NoteUpdate;

fn tmpdir() -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "spidernotes-vault-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}
struct Guard(PathBuf);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mk_vault() -> (Vault, Guard) {
    let dir = tmpdir();
    let dev = DeviceIdentity::generate("test-device").unwrap();
    let v = Vault::open(&dir, dev).unwrap();
    (v, Guard(dir))
}

#[test]
fn split_path_becomes_conflict_not_silent_loss() {
    // Two disconnected devices create the same path with different uuids
    // (the "triangle" split). Instead of one silently winning and the
    // other being destroyed, each device keeps its OWN live note and
    // records the peer's version as a conflict (never a silent loss).
    let (mut a, ga) = mk_vault();
    let sa = a.write("shared.md", "A version").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let (mut b, gb) = mk_vault();
    let sb = b.write("shared.md", "B version").unwrap();
    assert_ne!(sa.uuid, sb.uuid);

    // a receives b's note at the same path: a keeps its own live and
    // records b's version as a conflict
    a.apply_update(&sb.to_update(Some("B version".into())), "b").unwrap();
    assert!(!a.get(&sa.uuid).unwrap().deleted, "a's note must stay live");
    assert_eq!(
        a.live_notes().iter().filter(|n| n.path == "shared.md").count(),
        1
    );
    assert!(
        std::fs::read_to_string(ga.0.join("shared.md"))
            .unwrap()
            .contains("A version"),
        "a's content must survive"
    );
    let ca = a.conflicts();
    assert_eq!(ca.len(), 1, "peer's version recorded as a conflict");
    assert_eq!(ca[0].note_uuid, sa.uuid, "conflict keyed by the live note");
    assert!(a.conflict_content(&ca[0].id).unwrap().contains("B version"));

    // symmetric for b
    b.apply_update(&sa.to_update(Some("A version".into())), "a").unwrap();
    assert!(!b.get(&sb.uuid).unwrap().deleted, "b's note must stay live");
    assert!(
        std::fs::read_to_string(gb.0.join("shared.md"))
            .unwrap()
            .contains("B version"),
        "b's content must survive"
    );
    let cb = b.conflicts();
    assert_eq!(cb.len(), 1);
    assert_eq!(cb[0].note_uuid, sb.uuid);
    assert!(b.conflict_content(&cb[0].id).unwrap().contains("A version"));
}

#[test]
fn delete_note_with_pending_conflict_clears_it() {
    // A and B create the same path (split -> conflict on A). Deleting A's
    // own note removes the file and clears the now-moot conflict.
    let (mut a, ga) = mk_vault();
    let sa = a.write("shared.md", "A version").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let (mut b, _gb) = mk_vault();
    let sb = b.write("shared.md", "B version").unwrap();
    a.apply_update(&sb.to_update(Some("B version".into())), "b").unwrap();
    assert_eq!(a.conflicts().len(), 1, "split became a conflict");
    // deleting A's own note removes the file and clears the conflict
    a.delete(&sa.uuid).unwrap();
    let raw = std::fs::read_to_string(ga.0.join("shared.md"));
    assert!(raw.is_err(), "file gone after delete");
    assert!(a.get(&sa.uuid).unwrap().deleted);
    assert!(a.conflicts().is_empty(), "moot conflict cleared on delete");
}

#[test]
fn write_read_roundtrip() {
    let (mut v, _) = mk_vault();
    let s = v.write("notes/hello.md", "# Hello\n\nworld").unwrap();
    let n = v.read(&s.uuid).unwrap();
    // raw file content (frontmatter included)
    assert!(n.content.contains("# Hello\n\nworld"));
    assert!(n.content.contains("spidernotes-id:"));
    assert_eq!(v.live_notes().len(), 1);
}

#[test]
fn write_same_path_keeps_uuid() {
    let (mut v, _) = mk_vault();
    let a = v.write("x.md", "v1").unwrap();
    let b = v.write("x.md", "v2").unwrap();
    assert_eq!(a.uuid, b.uuid);
    assert_ne!(a.hlc, b.hlc);
}

#[test]
fn delete_tombstones() {
    let (mut v, _) = mk_vault();
    let s = v.write("x.md", "v1").unwrap();
    v.delete(&s.uuid).unwrap();
    let notes = v.notes();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].deleted);
    assert!(!v.root().join("x.md").exists());
}

#[test]
fn rename_keeps_uuid() {
    let (mut v, _) = mk_vault();
    let s = v.write("a.md", "v1").unwrap();
    let r = v.rename(&s.uuid, "sub/b.md", None).unwrap();
    assert_eq!(r.uuid, s.uuid);
    assert_eq!(r.path, "sub/b.md");
    assert!(v.root().join("sub/b.md").exists());
}

#[test]
fn rename_with_new_title_updates_content_and_hash() {
    let (mut v, _) = mk_vault();
    let s = v.write("a.md", "# Old\nbody text\n").unwrap();
    let r = v.rename(&s.uuid, "b.md", Some("New")).unwrap();
    assert_eq!(r.title, "New");
    assert_ne!(r.hash, s.hash);
    let raw = std::fs::read_to_string(v.root().join("b.md")).unwrap();
    assert!(raw.contains("# New\n"));
    assert!(!raw.contains("# Old"));
    // a move without a title keeps the content byte-identical
    let m = v.rename(&r.uuid, "c.md", None).unwrap();
    assert_eq!(m.title, "New");
    assert_eq!(m.hash, r.hash);
}

#[test]
fn rename_encrypted_rejects_title_change() {
    let dir = tmpdir();
    let dev = DeviceIdentity::generate("d").unwrap();
    let mut v = Vault::open(&dir, dev).unwrap();
    let encrypted = "---\nspidernotes-id: x\nspidernotes-encrypted: true\n---\nAAAAciphertext\n";
    std::fs::write(dir.join("enc.md"), encrypted).unwrap();
    v.scan_and_repair().unwrap();
    let s = v.find_by_path("enc.md").unwrap();
    let err = v.rename(&s.uuid, "enc2.md", Some("New")).unwrap_err();
    assert!(err.to_string().contains("encrypted"), "{}", err);
    // a plain move of an encrypted note is fine
    let r = v.rename(&s.uuid, "enc2.md", None).unwrap();
    assert_eq!(r.path, "enc2.md");
}

#[test]
fn encrypted_note_roundtrip_via_vault() {
    let (mut v, g) = mk_vault();
    let (file, _key) = crate::crypto::create("# Secret\n\ntop secret", "Secret", "pw")
        .unwrap();
    let s = v.write("secret.md", &file).unwrap();
    assert!(s.encrypted, "summary must flag the note as encrypted");
    assert_eq!(s.title, "Secret", "title comes from the frontmatter");
    assert!(s.preview.is_empty(), "no preview for ciphertext");
    // the on-disk content is ciphertext, not the plaintext
    let raw = std::fs::read_to_string(g.0.join("secret.md")).unwrap();
    assert!(!raw.contains("top secret"));
    assert!(crate::frontmatter::is_encrypted(&raw));
    // reading back still yields the ciphertext file
    let n = v.read(&s.uuid).unwrap();
    assert!(crate::frontmatter::is_encrypted(&n.content));
}

#[test]
fn encrypted_diverged_versions_become_conflict_not_merge() {
    let (mut a, ga) = mk_vault();
    let (file, _key) = crate::crypto::create("# S\n\nbase", "S", "pw").unwrap();
    let sa = a.write("s.md", &file).unwrap();
    a.set_base(&sa.uuid, &file).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let (mut b, _gb) = mk_vault();
    // b adopts a's version (shares the base), then both diverge
    b.apply_update(&sa.to_update(Some(file.clone())), "a").unwrap();
    b.set_base(&sa.uuid, &file).unwrap();

    let fa = crate::crypto::reencrypt(&file, "S", "# S\n\nedit A", &[7; 32]).unwrap();
    let fb = crate::crypto::reencrypt(&file, "S", "# S\n\nedit B", &[9; 32]).unwrap();
    a.write("s.md", &fa).unwrap();
    // b's diverged version arrives: must become a CONFLICT, not a merge
    let sb = b.write("s.md", &fb).unwrap();
    let applied = a.apply_update(&sb.to_update(Some(fb.clone())), "b").unwrap();
    assert!(!applied, "peer's diverged ciphertext must not win/merge");
    // our version stays live, the peer's is kept as a conflict
    let live = a.live_notes().into_iter().find(|n| n.path == "s.md").unwrap();
    assert_eq!(live.uuid, sa.uuid);
    let conflicts = a.conflicts().into_iter().filter(|c| c.note_uuid == sa.uuid);
    assert_eq!(conflicts.count(), 1, "exactly one conflict recorded");
    // resolving "keep theirs" adopts the peer's ciphertext verbatim
    let cid = a
        .conflicts()
        .into_iter()
        .find(|c| c.note_uuid == sa.uuid)
        .unwrap()
        .id;
    a.resolve_conflict_keep_theirs(&cid).unwrap();
    let raw = std::fs::read_to_string(ga.0.join("s.md")).unwrap();
    assert!(crate::frontmatter::is_encrypted(&raw));
    assert!(a.conflicts().is_empty());
}

#[test]
fn scan_indexes_foreign_files() {
    let dir = tmpdir();
    let dev = DeviceIdentity::generate("d").unwrap();
    std::fs::write(dir.join("foreign.md"), "# Foreign").unwrap();
    std::fs::create_dir_all(dir.join("deep")).unwrap();
    std::fs::write(dir.join("deep/nested.md"), "nested").unwrap();
    let mut v = Vault::open(&dir, dev).unwrap();
    assert_eq!(v.live_notes().len(), 2);
    // frontmatter id was added to the files
    let c = std::fs::read_to_string(dir.join("foreign.md")).unwrap();
    assert!(c.contains("spidernotes-id:"));
    // removing a file tombstones it
    std::fs::remove_file(dir.join("foreign.md")).unwrap();
    v.scan_and_repair().unwrap();
    let gone = v
        .notes()
        .into_iter()
        .find(|n| n.path == "foreign.md")
        .unwrap();
    assert!(gone.deleted);
}

#[test]
fn apply_update_writes_file() {
    let (mut v, g) = mk_vault();
    let u = NoteUpdate {
        uuid: Uuid::new_v4(),
        path: "from-peer.md".into(),
        // a real peer's HLC carries its 16-hex short device id
        hlc: Hlc::from_parts(123, 0, "a1b2c3d4e5f60718".into()),
        hash: Some("h".into()),
        deleted: false,
        content: Some("# From peer".into()),
        assets: None,
        base_hash: None,
        forced: false,
        crdt: None,
    };
    assert!(v.apply_update(&u, "peer").unwrap());
    let content = std::fs::read_to_string(g.0.join("from-peer.md")).unwrap();
    assert!(content.contains("# From peer"));
}

#[test]
fn search_finds_text() {
    let (mut v, _) = mk_vault();
    v.write("a.md", "apple pie").unwrap();
    v.write("b.md", "banana").unwrap();
    let r = v.search("apple");
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].path, "a.md");
}

#[test]
fn create_and_list_folders() {
    let (mut v, g) = mk_vault();
    v.create_folder("a/b").unwrap();
    v.create_folder("c").unwrap();
    assert_eq!(
        v.list_folders(),
        vec!["a".to_string(), "a/b".to_string(), "c".to_string()]
    );
    assert!(g.0.join("a/b").is_dir());
    // bad names are rejected
    assert!(v.create_folder("").is_err());
    assert!(v.create_folder("/").is_err());
    assert!(v.create_folder("a/../b").is_err());
    assert!(v.create_folder("a//b").is_err());
    assert!(v.create_folder(".spidernotes").is_err());
    assert!(v.create_folder("a/.spidernotes").is_err());
    // dot-prefixed names are rejected anywhere in the path
    assert!(v.create_folder(".secret").is_err());
    assert!(v.create_folder("a/.inner").is_err());
    assert!(v.write(".hidden.md", "H").is_err());
    assert!(v.write("a/.hidden.md", "H").is_err());
}

#[test]
fn hidden_notes_are_listed_out_but_still_work() {
    let (mut v, g) = mk_vault();
    // dot files/folders that EXIST (created before the rule or placed
    // there by hand) are still indexed and synced, just hidden
    std::fs::write(g.0.join(".draft.md"), "draft body text\n").unwrap();
    std::fs::create_dir_all(g.0.join(".archive")).unwrap();
    std::fs::write(g.0.join(".archive/old.md"), "archived note\n").unwrap();
    v.scan_and_repair().unwrap();
    assert_eq!(v.live_notes().len(), 2);
    assert!(v.visible_notes().is_empty());
    assert!(v.search("archived").is_empty());
    assert!(!v
        .list_folders()
        .iter()
        .any(|f| f.split('/').any(|c| c.starts_with('.'))));
    // creating hidden entries is rejected
    assert!(v.write(".new.md", "x").is_err());
    assert!(v.write("vis/.inner.md", "x").is_err());
    let t = v.write("t.md", "t").unwrap();
    assert!(v.rename(&t.uuid, ".archive/t.md", None).is_err());
    assert!(v.rename_folder("vis", ".archive2").is_err());
    // an existing hidden note can still be saved (autosave) ...
    let u = v.find_by_path(".draft.md").unwrap().uuid;
    v.write(".draft.md", "draft body text v2\n").unwrap();
    assert_eq!(
        v.get(&u).unwrap().hash,
        crate::note::body_hash("draft body text v2\n")
    );
    // ... and renamed out of the hidden state
    v.rename(&u, "draft.md", None).unwrap();
    let vis = v.visible_notes();
    assert_eq!(vis.len(), 2); // draft.md + t.md
    assert!(v
        .visible_notes()
        .iter()
        .any(|s| s.path == "t.md"));
}

#[test]
fn rename_folder_moves_notes_and_bumps_hlc() {
    let (mut v, g) = mk_vault();
    let s = v.write("work/a.md", "A").unwrap();
    let t = v.write("work/sub/b.md", "B").unwrap();
    let n = v.rename_folder("work", "office").unwrap();
    assert_eq!(n, 2);
    assert_eq!(v.get(&s.uuid).unwrap().path, "office/a.md");
    assert_eq!(v.get(&t.uuid).unwrap().path, "office/sub/b.md");
    assert!(v.get(&s.uuid).unwrap().hlc > s.hlc, "moved note must enter sync deltas");
    assert!(g.0.join("office/a.md").exists());
    assert!(!g.0.join("work").exists());
}

#[test]
fn rename_folder_moves_tombstones_too() {
    let (mut v, g) = mk_vault();
    let s = v.write("old/a.md", "A").unwrap();
    v.write("old/b.md", "B").unwrap();
    v.delete(&s.uuid).unwrap();
    // the folder survives (b.md inside) and its tombstone moves with it
    v.rename_folder("old", "new").unwrap();
    let ts = v.get(&s.uuid).unwrap();
    assert!(ts.deleted);
    assert_eq!(ts.path, "new/a.md");
    assert!(g.0.join("new/b.md").exists());
    assert!(!g.0.join("old").exists());
}

#[test]
fn delete_folder_removes_all_notes() {
    let (mut v, g) = mk_vault();
    let a = v.write("f/a.md", "A").unwrap();
    let b = v.write("f/nest/b.md", "B").unwrap();
    v.write("root.md", "R").unwrap();
    let deleted = v.delete_folder("f").unwrap();
    assert_eq!(deleted.len(), 2);
    assert!(v.get(&a.uuid).unwrap().deleted);
    assert!(v.get(&b.uuid).unwrap().deleted);
    assert!(!g.0.join("f").exists());
    assert!(g.0.join("root.md").exists());
}

#[test]
fn moving_or_deleting_last_note_keeps_empty_dir() {
    let (mut v, g) = mk_vault();
    let s = v.write("dir/a.md", "A").unwrap();
    v.rename(&s.uuid, "top.md", None).unwrap();
    assert!(g.0.join("dir").exists(), "empty folder must stay after a move");
    let t = v.write("dir2/b.md", "B").unwrap();
    v.delete(&t.uuid).unwrap();
    assert!(g.0.join("dir2").exists(), "empty folder must stay after a delete");
}

#[test]
fn remote_move_removes_old_file() {
    // A moves a note into a folder; B applies the update. The old file
    // must vanish on B and a rescan must NOT resurrect it at the old path
    // (frontmatter id would otherwise re-index it with a fresh HLC).
    let (mut a, _ga) = mk_vault();
    let s = a.write("x.md", "v1").unwrap();
    let (mut b, _gb) = mk_vault();
    b.apply_update(&s.to_update(Some("v1".into())), "a").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let m = a.rename(&s.uuid, "dir/x.md", None).unwrap();
    b.apply_update(&m.to_update(Some("v1".into())), "a").unwrap();
    assert_eq!(b.get(&s.uuid).unwrap().path, "dir/x.md");
    let dir_b = b.root();
    assert!(!dir_b.join("x.md").exists(), "old file must be removed");
    assert!(dir_b.join("dir/x.md").exists());
    b.scan_and_repair().unwrap();
    assert_eq!(
        b.get(&s.uuid).unwrap().path,
        "dir/x.md",
        "rescan must not resurrect the old path"
    );
}

/// A "share" between two vaults: `a` sends the note at `path` to `b`
/// (the way a sync would: a remembers the sent version as the merge
/// base, b adopts it verbatim and stores it as its base too).
fn share(a: &mut Vault, b: &mut Vault, path: &str) -> (Uuid, String) {
    let s = a
        .live_notes()
        .into_iter()
        .find(|n| n.path == path)
        .unwrap();
    let content = std::fs::read_to_string(a.root().join(path)).unwrap();
    a.set_base(&s.uuid, &content).unwrap();
    assert!(b.apply_update(&s.to_update(Some(content.clone())), "a").unwrap());
    (s.uuid, content)
}

#[test]
fn disjoint_remote_edits_auto_merge() {
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "l1\nl2\nl3\nl4").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    // both edit disjoint lines (B later -> B's version is newer)
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "L1\nl2\nl3\nl4").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "l1\nl2\nl3\nL4").unwrap();

    // A receives B's newer version: both diverged from the base ->
    // disjoint edits are combined, nothing is dropped
    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(a
        .apply_update(&sb.to_update(Some(theirs.clone())), "b")
        .unwrap());
    let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(merged.contains("L1") && merged.contains("L4"), "{merged}");
    assert!(a.conflicts().is_empty());

    // B receives A's merged version and converges to the same content
    let sa = a.get(&s.uuid).unwrap();
    assert!(b
        .apply_update(&sa.to_update(Some(merged.clone())), "a")
        .unwrap());
    let merged_b = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(
        merged_b.contains("L1") && merged_b.contains("L4"),
        "{merged_b}"
    );
    assert_eq!(s.uuid, b.get(&s.uuid).unwrap().uuid);
}

#[test]
fn stale_remote_version_with_disjoint_edit_is_merged_not_dropped() {
    let (mut a, ga) = mk_vault();
    a.write("n.md", "l1\nl2\nl3").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    // B edits line 3; A edits line 1 LATER (A's version is newer)
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "l1\nl2\nL3b").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "L1a\nl2\nl3").unwrap();

    // A receives B's OLDER version: it loses LWW, but its disjoint edit
    // must be merged in, not silently dropped
    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
    let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(merged.contains("L1a") && merged.contains("L3b"), "{merged}");
    assert!(a.conflicts().is_empty());
}

#[test]
fn overlapping_edits_conflict_without_silent_loss() {
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "a\nb\nc").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    // both rewrite the same line differently (B later -> B is newer)
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "a\nB1\nc").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "a\nB2\nc").unwrap();

    // A receives B's overlapping version: OURS stays live, THEIRS is kept
    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(!a
        .apply_update(&sb.to_update(Some(theirs.clone())), "b")
        .unwrap());
    let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(ours.contains("B1"), "local version must stay live");
    let cs = a.conflicts();
    assert_eq!(cs.len(), 1);
    assert_eq!(cs[0].note_uuid, s.uuid);
    assert_eq!(cs[0].peer_name, "b");
    assert!(a.conflict_content(&cs[0].id).unwrap().contains("B2"));

    // re-syncing the same version does not stack duplicates
    assert!(!a
        .apply_update(&sb.to_update(Some(theirs.clone())), "b")
        .unwrap());
    assert_eq!(a.conflicts().len(), 1);

    // "keep ours": the note is unchanged, and the rejected version does
    // not come back as a new conflict on the next sync
    a.resolve_conflict_keep_ours(&cs[0].id).unwrap();
    assert!(a.conflicts().is_empty());
    assert!(!a
        .apply_update(&sb.to_update(Some(theirs)), "b")
        .unwrap());
    assert!(
        a.conflicts().is_empty(),
        "a rejected version must not come back"
    );
    assert!(std::fs::read_to_string(ga.0.join("n.md"))
        .unwrap()
        .contains("B1"));
}

#[test]
fn unverified_base_never_silently_lwws() {
    // Regression for the v0.5.0 LWW gap: an older version of the app did
    // not advance the SENDER's merge base, so after A's version was
    // adopted by B, A's base (V0) lags behind B's base (A's edit V1).
    // In that state B edits the SAME line A edited: B's base equals A's
    // CURRENT CONTENT, so B's version is a VERIFIED descendant (B started
    // from exactly what A holds now — A's edit is inside the base, and
    // B's change deliberately supersedes it): A adopts it. That is not a
    // silent LWW — A has nothing unique to lose. (True concurrency — A
    // also editing after the desync — still conflicts: see
    // `unverified_base_with_local_edit_still_conflicts`.)
    let (mut a, ga) = mk_vault();
    let _s = a.write("n.md", "l1\nl2\nl3").unwrap();
    let (mut b, gb) = mk_vault();
    let (uuid, _v0_file) = share(&mut a, &mut b, "n.md");

    // A edits line 2; B adopts A's version (B's base becomes V1), while
    // A's base stays V0 — the state an older app version leaves behind.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sa = a.write("n.md", "l1\nA2\nl3").unwrap();
    let a_file = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(b.apply_update(&sa.to_update(Some(a_file)), "a").unwrap());
    let ha = a.get(&uuid).unwrap().base_hash.clone();
    let hb = b.get(&uuid).unwrap().base_hash.clone();
    assert_ne!(ha, hb, "precondition: the bases must disagree");

    // B edits the SAME line (differently) on top of A's version.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "l1\nB2\nl3").unwrap();

    // A receives B's version: B's base (V1) IS A's current content ->
    // verified descendant, adopted (A's content is B's base: A has no
    // unique edit since the shared version).
    let theirs_b = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(a.apply_update(&sb.to_update(Some(theirs_b)), "b").unwrap());
    assert!(
        std::fs::read_to_string(ga.0.join("n.md"))
            .unwrap()
            .contains("B2"),
        "B's verified descendant must be adopted"
    );
    assert!(a.conflicts().is_empty(), "nothing unique to lose: no conflict");

    // B receives A's version — after the adoption above it is the SAME
    // version B already holds (same content, same HLC): nothing to
    // decide, no conflict, both sides converged.
    let sa2 = a.get(&uuid).unwrap();
    let theirs_a = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(!b.apply_update(&sa2.to_update(Some(theirs_a)), "a").unwrap());
    assert!(
        std::fs::read_to_string(gb.0.join("n.md"))
            .unwrap()
            .contains("B2"),
        "B's version must stay live"
    );
    assert!(b.conflicts().is_empty(), "identical versions need no decision");
}

#[test]
fn unverified_base_with_local_edit_still_conflicts() {
    // The true v0.5.0 gap, and the case the refinement above must NOT
    // relax: A's base lags AND A edited AFTER the desync. Then the
    // peer's base is neither A's base nor A's content — the common
    // ancestor is genuinely unverified, both sides edited the same
    // line concurrently: always ask, never silently pick a winner.
    let (mut a, ga) = mk_vault();
    let _s = a.write("n.md", "l1\nl2\nl3").unwrap();
    let (mut b, gb) = mk_vault();
    let (uuid, _v0) = share(&mut a, &mut b, "n.md");

    // A edits line 2; B adopts (B's base -> A's edit), A's base stays V0.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sa = a.write("n.md", "l1\nA2\nl3").unwrap();
    let a_file = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(b.apply_update(&sa.to_update(Some(a_file)), "a").unwrap());

    // TRUE concurrency: A and B now edit the SAME line, both on top of
    // A's edit.
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "l1\nA2x\nl3").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "l1\nB2\nl3").unwrap();

    // A: B's base (A2) is neither A's stale base (V0) nor A's content
    // (A2x) -> unverified -> conflict, ours stays live.
    let theirs_b = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(!a.apply_update(&sb.to_update(Some(theirs_b)), "b").unwrap());
    assert!(
        std::fs::read_to_string(ga.0.join("n.md"))
            .unwrap()
            .contains("A2x"),
        "A's version must stay live"
    );
    let ca = a.conflicts();
    assert_eq!(ca.len(), 1, "concurrent same-line edits must conflict");
    assert!(a.conflict_content(&ca[0].id).unwrap().contains("B2"));

    // B receives A's concurrent version: symmetric — conflict, ours stays live.
    let sa2 = a.get(&uuid).unwrap();
    let theirs_a = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(!b.apply_update(&sa2.to_update(Some(theirs_a)), "a").unwrap());
    assert!(
        std::fs::read_to_string(gb.0.join("n.md"))
            .unwrap()
            .contains("B2"),
        "B's version must stay live"
    );
    let cb = b.conflicts();
    assert_eq!(cb.len(), 1, "both sides must be asked");
    assert_eq!(cb[0].note_uuid, uuid);
    assert!(b.conflict_content(&cb[0].id).unwrap().contains("A2x"));
}

// --- 0.6 (H1): the `forced` flag is self-reported ---

#[test]
fn forced_flag_without_pending_conflict_is_not_honored() {
    // H1: an unconditional forced adopt lets ANY peer silently overwrite
    // ANY note — the flag rides on an LWW-winning update and bypasses
    // the merge and conflict guards entirely (verbatim adopt + CRDT
    // state replacement). It is honored only against a pending conflict
    // the receiver actually holds for that uuid FROM THAT DEVICE: the
    // "keep ours" resolution the flag exists to propagate.
    let (mut v, env) = mk_vault();
    let s0 = v.write("n.md", "shared\n").unwrap();
    v.set_base(&s0.uuid, &std::fs::read_to_string(env.0.join("n.md")).unwrap())
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let s = v.write("n.md", "ours\n").unwrap(); // local edit: ours != base

    // the attacker's update: newer HLC, arbitrary content, forced=true —
    // this vault holds NO pending conflict at all
    let mut u = s.to_update(Some("attack\n".to_string()));
    u.hlc = Hlc::from_parts(s.hlc.ms + 10_000, 0, "deadbeefdeadbeef".into());
    u.forced = true;
    u.crdt = None; // no CRDT state: the legacy path must guard this

    let applied = v.apply_update(&u, "attacker").unwrap();
    let file = std::fs::read_to_string(env.0.join("n.md")).unwrap();
    assert!(
        file.contains("ours"),
        "H1: forced without a pending conflict silently overwrote the note: {file:?}"
    );
    assert!(
        !applied,
        "an unproved forced update must not be applied verbatim"
    );
    assert_eq!(
        v.conflicts().len(),
        1,
        "the peer's version reaches the user as an ordinary conflict"
    );
}

#[test]
fn forced_update_from_the_conflicting_device_is_adopted() {
    // The legitimate flow the flag exists for (and H1 must not break):
    // B holds a pending conflict from A; A's user resolves "keep ours";
    // A's forced push — same device id — is adopted verbatim and the
    // now-moot conflict is dropped.
    let (mut a, ga) = mk_vault();
    let (mut b, gb) = mk_vault();
    a.write("n.md", "l1\nl2\nl3").unwrap();
    let (uuid, _v0) = share(&mut a, &mut b, "n.md");

    // true concurrency -> B records a conflict from A
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "l1\nA2\nl3").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    b.write("n.md", "l1\nB2\nl3").unwrap();
    let sa = a.get(&uuid).unwrap();
    let theirs_a = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(!b.apply_update(&sa.to_update(Some(theirs_a.clone())), "a").unwrap());
    assert_eq!(
        b.conflicts().len(),
        1,
        "precondition: B holds a pending conflict from A"
    );

    // A's user resolved "keep ours": A pushes with forced=true (fresh
    // HLC, the SAME device id the conflict was recorded under)
    let mut u = sa.to_update(Some(theirs_a));
    u.hlc = Hlc::from_parts(sa.hlc.ms + 10_000, 0, sa.hlc.device.clone());
    u.forced = true;
    assert!(
        b.apply_update(&u, "a").unwrap(),
        "a forced push from the conflicting device must be adopted"
    );
    assert!(std::fs::read_to_string(gb.0.join("n.md"))
        .unwrap()
        .contains("A2"));
    assert!(
        b.conflicts().is_empty(),
        "the adopted resolution moots the conflict"
    );
}

// --- 0.6 (H2): a MISSING base_hash claim is also unverified ---

#[test]
fn missing_base_hash_is_unverified_and_never_silently_merges() {
    // H2: an older or hostile peer simply OMITS the base_hash field;
    // merging against a base the peer never confirmed is the v0.5.0
    // silent-loss gap — lines our base holds that the peer's version
    // never had read as peer deletions and vanish from the live note.
    // An unverified ancestor never auto-resolves (the v0.5.1 rule):
    // the user decides.
    let (mut v, env) = mk_vault();
    let s0 = v.write("n.md", "l1\nl2\nl3").unwrap();
    v.set_base(&s0.uuid, &std::fs::read_to_string(env.0.join("n.md")).unwrap())
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let s = v.write("n.md", "l1\nl2\nl3\nl4").unwrap(); // local edit: ours != base

    // the peer's version: no l2 (a "deletion" from a base the peer may
    // never have held), base_hash NOT claimed, newer HLC
    let mut u = s.to_update(Some("l1\nl3\n".to_string()));
    u.hlc = Hlc::from_parts(s.hlc.ms + 10_000, 0, "deadbeefdeadbeef".into());
    u.base_hash = None;
    u.crdt = None;

    let applied = v.apply_update(&u, "p").unwrap();
    let file = std::fs::read_to_string(env.0.join("n.md")).unwrap();
    assert!(
        file.contains("l2"),
        "H2: l2 silently vanished through an unverified (unclaimed) base: {file:?}"
    );
    assert!(
        !applied,
        "an unverified base must not silently merge — the user decides"
    );
    assert_eq!(
        v.conflicts().len(),
        1,
        "the peer's version is preserved as a conflict"
    );
}

#[test]
fn reconcile_bases_heals_stale_base_and_restores_auto_merge() {
    let (mut a, ga) = mk_vault();
    a.write("n.md", "l1\nl2\nl3\nl4").unwrap();
    let (mut b, gb) = mk_vault();
    let (uuid, _v0_file) = share(&mut a, &mut b, "n.md");

    // Simulate the old-binary desync: A's base points at an older version
    // than the one both sides actually hold (content is still identical).
    a.set_base(&uuid, "an older version").unwrap();
    let (ha, hb) = (a.notes(), b.notes());
    assert_ne!(
        ha.iter().find(|x| x.uuid == uuid).unwrap().base_hash,
        hb.iter().find(|x| x.uuid == uuid).unwrap().base_hash,
        "precondition: the bases must disagree"
    );

    // Byte-identical content IS the newest shared version: reconcile
    // advances the stale base.
    a.reconcile_bases(&hb);
    let (ha2, _hb2) = (a.notes(), b.notes());
    assert_eq!(
        ha2.iter().find(|x| x.uuid == uuid).unwrap().base_hash,
        hb.iter().find(|x| x.uuid == uuid).unwrap().base_hash,
        "the stale base must be healed to the shared content"
    );

    // With the base verified again, disjoint edits auto-merge as before.
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "L1\nl2\nl3\nl4").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "l1\nl2\nl3\nL4").unwrap();
    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
    let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(merged.contains("L1") && merged.contains("L4"), "{merged}");
    assert!(
        a.conflicts().is_empty(),
        "healed base: disjoint edits must auto-merge, not conflict"
    );
    let _ = gb;
}

#[test]
fn crlf_vault_disjoint_edits_auto_merge() {
    // Cross-platform: the shared note was rewritten with CRLF endings on
    // a Windows device (external edit, picked up by the scan). Both sides
    // then edit DISJOINT lines through the app (which stores LF): the
    // merge must combine them cleanly — line endings are not a divergence.
    let (mut a, ga) = mk_vault();
    a.write("n.md", "l1\nl2\nl3\nl4").unwrap();
    let (mut b, gb) = mk_vault();
    let (_uuid, v0) = share(&mut a, &mut b, "n.md");

    // both copies gain CRLF endings externally (the text is unchanged)
    let crlf = v0.replace('\n', "\r\n");
    std::fs::write(ga.0.join("n.md"), &crlf).unwrap();
    std::fs::write(gb.0.join("n.md"), &crlf).unwrap();
    a.scan_and_repair().unwrap();
    b.scan_and_repair().unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "L1\nl2\nl3\nl4").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "l1\nl2\nl3\nL4").unwrap();

    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
    let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(merged.contains("L1") && merged.contains("L4"), "{merged}");
    assert!(!merged.contains('\r'), "the merged file must be LF");
    assert!(a.conflicts().is_empty(), "line endings must not cause a conflict");
    let _ = gb;
}

#[test]
fn crlf_file_adopts_remote_edit_without_conflict() {
    // A's copy was rewritten CRLF externally (text unchanged, base still
    // the LF version). B edits through the app. A must adopt B's edit
    // cleanly — the CRLF copy is textually the shared base, not a
    // divergence.
    let (mut a, ga) = mk_vault();
    a.write("n.md", "l1\nl2\nl3").unwrap();
    let (mut b, _gb) = mk_vault();
    let (_uuid, v0) = share(&mut a, &mut b, "n.md");

    let crlf = v0.replace('\n', "\r\n");
    std::fs::write(ga.0.join("n.md"), &crlf).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "l1\nB2\nl3").unwrap();

    let theirs = std::fs::read_to_string(b.root().join("n.md")).unwrap();
    assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
    let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(ours.contains("B2"), "B's edit must be adopted");
    assert!(!ours.contains('\r'), "the adopted file must be LF");
    assert!(a.conflicts().is_empty(), "no conflict for a line-ending-only difference");
}

#[test]
fn resolve_keep_theirs_adopts_peer_version() {
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "a\nb\nc").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "a\nB1\nc").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "a\nB2\nc").unwrap();
    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(!a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
    let cs = a.conflicts();
    assert_eq!(cs.len(), 1);

    // "keep theirs": the peer's version becomes the note, under a fresh
    // HLC that beats the peer's (so it propagates on the next sync)
    a.resolve_conflict_keep_theirs(&cs[0].id).unwrap();
    assert!(std::fs::read_to_string(ga.0.join("n.md"))
        .unwrap()
        .contains("B2"));
    assert!(a.conflicts().is_empty());
    assert!(a.get(&s.uuid).unwrap().hlc > sb.hlc);
}

#[test]
fn resolve_keep_ours_pushes_verbatim_and_suppresses_resend() {
    // The mirror of keep-theirs: "keep ours" must (1) never let the
    // peer's rejected version come back — not re-conflicted, not folded
    // back in by a later loser-path merge — and (2) be pushed verbatim
    // (forced), so the peer adopts OUR version instead of a merge.
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "a\nb\nc").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    // same-line edit on both sides -> a conflict on A
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "a\nA1\nc").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "a\nB1\nc").unwrap();
    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(!a.apply_update(&sb.to_update(Some(theirs.clone())), "b").unwrap());
    assert_eq!(a.conflicts().len(), 1);

    // The mirror image a bidirectional session always leaves: B has seen
    // A's divergent version too (a pending conflict on B's side). H1
    // honors the `forced` flag against exactly that conflict — the
    // resolution propagates to the device it was recorded on.
    let sa = a.get(&s.uuid).unwrap();
    let a_file = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    b.apply_update(&sa.to_update(Some(a_file)), "a").unwrap();
    assert!(!b.conflicts().is_empty(), "B must hold the conflict from A");

    // "keep ours": fresh HLC that beats the peer, forced flag, and the
    // base advanced to our content (the shared version from now on)
    a.resolve_conflict_keep_ours(&a.conflicts()[0].id).unwrap();
    assert!(a.conflicts().is_empty());
    assert!(a.is_forced(&s.uuid));
    assert!(a.get(&s.uuid).unwrap().hlc > sb.hlc, "the resolution must beat the peer");
    assert_eq!(
        a.get(&s.uuid).unwrap().base_hash.as_deref(),
        Some(
            body_hash(&std::fs::read_to_string(ga.0.join("n.md")).unwrap())
                .as_str()
        ),
        "the base must become our resolved content"
    );

    // our forced version is adopted VERBATIM by a diverged peer: no
    // merge. (H1: the peer holds the pending conflict from us — the
    // mirror image above — so the flag is honored, and the adopted
    // version moots exactly that conflict.)
    let mut c = b.clone();
    let mut forced = a
        .notes()
        .into_iter()
        .find(|n| n.uuid == s.uuid)
        .unwrap()
        .to_update(Some(
            std::fs::read_to_string(ga.0.join("n.md")).unwrap(),
        ));
    forced.forced = true;
    assert!(c.apply_update(&forced, "a").unwrap());
    let cfile = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(cfile.contains("A1"), "the peer must adopt our version: {cfile}");
    assert!(!cfile.contains("B1"), "the peer's rejected edit must not survive a merge");
    assert!(c.conflicts().is_empty());

    // once the peer holds our exact version, the flag clears
    let peer_summary = c.get(&s.uuid).unwrap().clone();
    a.clear_forced_adopted(&[peer_summary]);
    assert!(!a.is_forced(&s.uuid));

    // a later DISJOINT local edit, then the peer re-sends its rejected
    // version: dropped, not merged back, not re-asked
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "L0\nA1\nc").unwrap();
    assert!(!a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
    let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(ours.contains("A1") && ours.contains("L0"), "{ours}");
    assert!(!ours.contains("B1"), "the rejected edit must not be merged back");
    assert!(a.conflicts().is_empty(), "a suppressed version must not re-ask");
}

#[test]
fn forced_adopt_then_descendant_edit_merges_cleanly() {
    // After a forced "keep ours" adoption the peer's base is OUR content.
    // The peer's later edit (on top of it) must merge/adopt cleanly on
    // our side — not conflict.
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "a\nb\nc\nd").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "a\nA\nc\nd").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "a\nB\nc\nd").unwrap();
    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
    // The mirror image a bidirectional session always leaves: B has seen
    // A's divergent version too — the pending conflict H1 requires
    // before it honors the `forced` flag.
    let sa = a.get(&s.uuid).unwrap();
    let a_file = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    b.apply_update(&sa.to_update(Some(a_file)), "a").unwrap();
    assert!(!b.conflicts().is_empty(), "B must hold the conflict from A");
    a.resolve_conflict_keep_ours(&a.conflicts()[0].id).unwrap();

    // B adopts the forced version ...
    let mut forced = a
        .notes()
        .into_iter()
        .find(|n| n.uuid == s.uuid)
        .unwrap()
        .to_update(Some(
            std::fs::read_to_string(ga.0.join("n.md")).unwrap(),
        ));
    forced.forced = true;
    assert!(b.apply_update(&forced, "a").unwrap());
    assert!(b.conflicts().is_empty());
    // ... then edits a DIFFERENT line on top of it
    std::thread::sleep(std::time::Duration::from_millis(20));
    let s2 = b.write("n.md", "a\nA\nc\nD4").unwrap();
    let theirs2 = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(a.apply_update(&s2.to_update(Some(theirs2)), "b").unwrap());
    assert!(a.conflicts().is_empty(), "a descendant of our content is verified, not a conflict");
    let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(ours.contains("A") && ours.contains("D4"), "{ours}");
}

#[test]
fn peer_base_equal_to_our_content_verifies_their_version() {
    // A's base sidecar lags (the state an older build leaves), but A's
    // CONTENT equals the peer's base: the peer's version is a proven
    // descendant of ours — adopt it, do not conflict.
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "a\nb\nc\nd").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");
    let v0_file = std::fs::read_to_string(ga.0.join("n.md")).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));
    let sa = a.write("n.md", "a\nA\nc\nd").unwrap();
    let theirs_a = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    // B adopts A's edit (B's base becomes A's edit) ...
    assert!(b.apply_update(&sa.to_update(Some(theirs_a)), "a").unwrap());
    // ... and A's base is rewound to the old state
    a.set_base(&s.uuid, &v0_file).unwrap();

    // B edits a DIFFERENT line on top of A's edit
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "a\nA\nc\nD4").unwrap();
    let theirs_b = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(a.apply_update(&sb.to_update(Some(theirs_b)), "b").unwrap());
    assert!(
        a.conflicts().is_empty(),
        "their base IS our content: a verified descendant"
    );
    let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(ours.contains("A") && ours.contains("D4"), "{ours}");
}

#[test]
fn identical_remote_edit_is_not_a_conflict() {
    let (mut a, ga) = mk_vault();
    let _s = a.write("n.md", "a\nb\nc").unwrap();
    let (mut b, _gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    // both sides make the EXACT same edit -> identical hunks, no conflict
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "a\nB\nc").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "a\nB\nc").unwrap();
    let theirs = std::fs::read_to_string(_gb.0.join("n.md")).unwrap();
    assert!(a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap());
    assert!(a.conflicts().is_empty());
    assert!(std::fs::read_to_string(ga.0.join("n.md")).unwrap().contains("a\nB\nc"));
}

#[test]
fn asset_report_and_guarded_delete() {
    let (mut v, g) = mk_vault();
    v.write("n.md", "# n\n![p](assets/p.png)\n").unwrap();
    std::fs::create_dir_all(g.0.join("assets")).unwrap();
    std::fs::write(g.0.join("assets/p.png"), b"12345").unwrap();
    std::fs::write(g.0.join("assets/old.png"), b"12").unwrap();
    // an encrypted note whose plaintext references ONLY the orphan
    let (file, _key) =
        crate::crypto::create("# s\n![old](assets/old.png)\n", "s", "pw").unwrap();
    v.write("s.md", &file).unwrap();

    // locked: the orphan is listed, the encrypted note is unchecked
    let r = v.asset_report(&[]);
    assert_eq!(r.files.len(), 2);
    assert_eq!(r.encrypted_unchecked, 1);
    assert_eq!(r.orphans, vec!["assets/old.png".to_string()]);
    assert_eq!(r.orphan_bytes, 2);

    // unlocked: its reference counts, nothing left orphaned
    let su = v.find_by_path("s.md").unwrap().uuid;
    let (plain, _key) =
        crate::crypto::unlock(&v.read(&su).unwrap().content, "pw").unwrap();
    let r2 = v.asset_report(&[(su, plain)]);
    assert_eq!(r2.encrypted_unchecked, 0);
    assert!(r2.orphans.is_empty());

    // deletion frees bytes and is guarded to assets/
    assert_eq!(v.delete_assets(&["assets/old.png".to_string()]).unwrap(), 2);
    assert!(!g.0.join("assets/old.png").exists());
    assert!(v.delete_assets(&["n.md".to_string()]).is_err());
    assert!(v.delete_assets(&["assets/../n.md".to_string()]).is_err());
    assert!(g.0.join("n.md").exists());
}

#[test]
fn assets_dir_is_migrated_to_hidden_on_open() {
    let dir = tmpdir();
    let dev = DeviceIdentity::generate("test-device").unwrap();
    // the PRE-migration state: a visible assets/ dir, notes that
    // reference it (both `assets/` and `./assets/` spellings) and an
    // encrypted note whose ciphertext keeps the legacy reference
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("assets/pic.png"), b"12345").unwrap();
    std::fs::write(dir.join("assets/deep.mp4"), b"1234567890").unwrap();
    let id = Uuid::new_v4();
    std::fs::write(
        dir.join("n.md"),
        format!("---\nspidernotes-id: {id}\n---\n\n# n\n![p](assets/pic.png)\n![d](./assets/deep.mp4)\n"),
    )
    .unwrap();
    let (file, _key) =
        crate::crypto::create("# s\n![p](assets/pic.png)\n", "s", "pw").unwrap();
    std::fs::write(dir.join("s.md"), &file).unwrap();

    let v = Vault::open(&dir, dev.clone()).unwrap();
    // the dir moved and the plaintext references were rewritten
    assert!(dir.join(".assets/pic.png").exists());
    assert!(dir.join(".assets/deep.mp4").exists());
    assert!(!dir.join("assets").exists());
    let content = std::fs::read_to_string(dir.join("n.md")).unwrap();
    assert!(content.contains("![p](.assets/pic.png)"));
    assert!(content.contains("![d](./.assets/deep.mp4)"));
    // the encrypted note is untouched (ciphertext is never rewritten)
    let raw_s = std::fs::read_to_string(dir.join("s.md")).unwrap();
    assert!(!raw_s.contains(".assets/"));
    // the rewritten note's index hash matches the new content
    assert_eq!(v.get(&id).unwrap().hash, crate::note::body_hash(&content));
    // the report sees the moved files; the LEGACY reference inside the
    // still-locked encrypted note counts as a use, so no orphans
    let r = v.asset_report(&[]);
    assert_eq!(r.files.len(), 2);
    assert_eq!(r.encrypted_unchecked, 1);
    assert!(r.orphans.is_empty(), "legacy refs must count as uses: {:?}", r.orphans);
    // opening again is a no-op
    let v2 = Vault::open(&dir, dev).unwrap();
    assert_eq!(v2.asset_report(&[]).files.len(), 2);
    assert!(!dir.join("assets").exists());
}

#[test]
fn migration_is_skipped_when_assets_holds_a_note() {
    let dir = tmpdir();
    let dev = DeviceIdentity::generate("test-device").unwrap();
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("assets/pic.png"), b"12345").unwrap();
    // a markdown file in the assets dir is a real note: renaming the
    // dir under the scan-skipped .assets would tombstone it
    let id = Uuid::new_v4();
    std::fs::write(
        dir.join("assets/notes.md"),
        format!("---\nspidernotes-id: {id}\n---\n\n# in assets\n"),
    )
    .unwrap();
    let v = Vault::open(&dir, dev).unwrap();
    // the dir was NOT renamed ...
    assert!(dir.join("assets").exists());
    assert!(!dir.join(".assets").exists());
    // ... and the note is still indexed and live
    assert!(!v.get(&id).unwrap().deleted);
    // the scanner still covers the legacy dir
    assert_eq!(v.asset_report(&[]).files.len(), 1);
}

/// Golden rule: a diverged local version must never be silently destroyed.
/// True if `needle` is still recoverable — in a live note file or in a
/// stored conflict version.
fn recoverable(v: &Vault, needle: &str) -> bool {
    for n in v.live_notes() {
        if let Ok(c) = std::fs::read_to_string(v.root().join(&n.path)) {
            if c.contains(needle) {
                return true;
            }
        }
    }
    for c in v.conflicts() {
        if let Ok(ct) = v.conflict_content(&c.id) {
            if ct.contains(needle) {
                return true;
            }
        }
    }
    false
}

#[test]
fn peer_reverting_to_base_must_not_erase_our_divergent_edit() {
    // P0-1: base=v0. A diverges to v1. B edits then reverts (content back
    // to v0) and its save mints a NEWER HLC. A's divergent edit must
    // survive: the three-way result of (base, ours=v1, theirs==base) is ours.
    let (mut a, ga) = mk_vault();
    let _s = a.write("n.md", "a\nb\nc").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "a\nB1\nc").unwrap(); // A diverges
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "a\nb\nc").unwrap(); // B reverts to base, newer HLC

    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    let _applied = a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
    let ours = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(
        ours.contains("B1"),
        "A's divergent edit was silently erased by B's revert to base: {ours:?}"
    );
}

#[test]
fn rename_must_not_erase_concurrent_edit() {
    // P0-2: base=v0 at x.md. B edits x.md. A renames x.md -> y.md with a
    // NEWER HLC. A move cannot be three-way-merged with an edit, so when B
    // applies the rename B's concurrent edit must be preserved (conflict),
    // not silently destroyed.
    let (mut a, _ga) = mk_vault();
    let s = a.write("x.md", "a\nb\nc").unwrap();
    let (mut b, _gb) = mk_vault();
    share(&mut a, &mut b, "x.md");

    std::thread::sleep(std::time::Duration::from_millis(20));
    b.write("x.md", "a\nBedit\nc").unwrap(); // B edits (older HLC)
    std::thread::sleep(std::time::Duration::from_millis(20));
    let ra = a.rename(&s.uuid, "y.md", None).unwrap(); // A renames (newer HLC)

    let a_content = std::fs::read_to_string(a.root().join("y.md")).unwrap();
    let _applied = b.apply_update(&ra.to_update(Some(a_content)), "a").unwrap();
    assert!(
        recoverable(&b, "Bedit"),
        "B's concurrent edit was silently destroyed by A's newer rename"
    );
}

#[test]
fn delete_must_not_erase_concurrent_edit() {
    // P0-3: base=v0. A edits (older HLC). B deletes (newer HLC). When A
    // applies B's newer delete, A's concurrent edit must be preserved
    // (delete-vs-edit keeps the edit), not silently destroyed.
    let (mut a, _ga) = mk_vault();
    let s = a.write("x.md", "a\nb\nc").unwrap();
    let (mut b, _gb) = mk_vault();
    share(&mut a, &mut b, "x.md");

    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("x.md", "a\nAedit\nc").unwrap(); // A edits (older HLC)
    std::thread::sleep(std::time::Duration::from_millis(20));
    let db = b.delete(&s.uuid).unwrap(); // B deletes (newer HLC)

    let _applied = a.apply_update(&db.to_update(None), "b").unwrap();
    assert!(
        recoverable(&a, "Aedit"),
        "A's concurrent edit was silently destroyed by B's newer delete"
    );
}

#[test]
fn rename_onto_occupied_path_must_not_destroy_victim() {
    // P0-4: B has a live note at work/ideas.md (uuid B). A renames its own
    // note onto that path with a NEWER HLC. When B applies the rename, B's
    // existing note (the victim) must not be silently destroyed.
    let (mut a, _ga) = mk_vault();
    let sa = a.write("old.md", "A content").unwrap();
    let (mut b, _gb) = mk_vault();
    let _sb = b.write("work/ideas.md", "B content").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let ra = a.rename(&sa.uuid, "work/ideas.md", None).unwrap(); // newer HLC

    let a_content = std::fs::read_to_string(a.root().join("work/ideas.md")).unwrap();
    let _applied = b.apply_update(&ra.to_update(Some(a_content)), "a").unwrap();
    assert!(
        recoverable(&b, "B content"),
        "B's note at the destination path was silently destroyed by A's rename"
    );
}

#[test]
fn no_base_diverged_versions_become_conflict_not_silent_loss() {
    // P1-2: a note shared WITHOUT a recorded base (pre-base sync, or a
    // manually copied file). Both devices diverge. When the newer diverged
    // version arrives, the older one must NOT be silently overwritten —
    // it becomes a conflict (both preserved).
    let (mut a, _ga) = mk_vault();
    let sa = a.write("n.md", "line1\nline2\nline3").unwrap();
    let (mut b, gb) = mk_vault();
    b.apply_update(&sa.to_update(Some("line1\nline2\nline3".into())), "a").unwrap();
    // simulate "no base" (e.g. pre-base sync): remove b's base sidecar
    let base_path = gb.0.join(".spidernotes").join("base").join(sa.uuid.to_string());
    let _ = std::fs::remove_file(&base_path);

    // both diverge on different lines; b's edit is newer
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "Aline1\nline2\nline3").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "line1\nline2\nBline3").unwrap();

    // a receives b's newer diverged version: no base -> conflict, not a
    // silent LWW overwrite of a's edit
    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    let _applied = a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
    assert!(
        recoverable(&a, "Aline1"),
        "a's diverged edit was silently lost (no base -> LWW overwrite)"
    );
}

#[test]
fn mass_file_disappearance_is_held_for_confirmation() {
    // the vault's files vanish out-of-band (folder moved outside,
    // cloud client, antivirus, partial restore) — this is NOT the user
    // deleting 50 notes. No tombstone (which would destroy the local
    // CRDT copies and propagate the loss to every peer) until the user
    // confirms; the scan returns an explicit "mass disappearance"
    // signal instead of silently deleting.
    let (mut v, _g) = mk_vault();
    for i in 0..50 {
        v.write(&format!("n{i}.md"), &format!("note {i}")).unwrap();
    }
    for i in 0..50 {
        std::fs::remove_file(v.root().join(format!("n{i}.md"))).unwrap();
    }
    let report = v.scan_and_repair().unwrap();
    assert_eq!(
        report.mass_disappeared, 50,
        "the scan must signal the mass disappearance"
    );
    assert_eq!(
        v.notes().iter().filter(|s| !s.deleted).count(),
        50,
        "no tombstone before the user confirms"
    );
    // the confirmation tombstones exactly the missing notes
    assert_eq!(v.tombstone_missing_notes().unwrap(), 50);
    assert!(
        v.notes().iter().all(|s| s.deleted),
        "after confirmation the missing notes are tombstoned"
    );
}

#[test]
fn few_missing_files_still_tombstone_as_before() {
    // boundary: below the threshold (<= 5 notes or <= 20% of live
    // notes) the legacy behavior is kept — a missing file is a deletion.
    let (mut v, _g) = mk_vault();
    for i in 0..20 {
        v.write(&format!("n{i}.md"), &format!("note {i}")).unwrap();
    }
    for i in 0..3 {
        std::fs::remove_file(v.root().join(format!("n{i}.md"))).unwrap();
    }
    let report = v.scan_and_repair().unwrap();
    assert_eq!(report.mass_disappeared, 0, "3 of 20 is below the mass threshold");
    assert_eq!(
        v.notes().iter().filter(|s| !s.deleted).count(),
        17,
        "below the threshold, missing files are tombstoned as before"
    );
}

#[test]
fn local_delete_without_base_keeps_file_in_trash() {
    // a local delete of a note with no base used to remove_file with
    // no preservation. The file must land in .spidernotes/trash/<uuid>/
    // (30-day retention) instead of vanishing.
    let (mut v, _g) = mk_vault();
    let s = v.write("note.md", "keep me").unwrap();
    assert!(v.read_base(&s.uuid).is_none(), "precondition: no base");
    v.delete(&s.uuid).unwrap();
    assert!(!v.root().join("note.md").exists(), "the file is deleted from the vault");
    let trash = v.root().join(".spidernotes").join("trash").join(s.uuid.to_string());
    let entries: Vec<PathBuf> =
        std::fs::read_dir(&trash).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(entries.len(), 1, "the deleted file must land in the trash");
    assert!(
        std::fs::read_to_string(&entries[0]).unwrap().contains("keep me"),
        "the trash copy must hold the file content"
    );
}

#[test]
fn remote_delete_without_base_keeps_file_in_trash() {
    // a peer's delete arriving for a note with no base (pre-base
    // sync / manually copied file) used to remove_file the local copy
    // with no preservation — the conflict store only kept DIVERGED
    // edits. The file must land in the trash.
    let (mut a, _ga) = mk_vault();
    let s = a.write("n.md", "line1\nline2").unwrap();
    let (mut b, gb) = mk_vault();
    let _ = b.apply_update(&s.to_update(Some("line1\nline2".into())), "a").unwrap();
    // simulate "no base" (e.g. pre-base sync): remove b's base sidecar
    let base_path = gb.0.join(".spidernotes").join("base").join(s.uuid.to_string());
    let _ = std::fs::remove_file(&base_path);

    let db = b.delete(&s.uuid).unwrap(); // B deletes (newer)
    let _applied = a.apply_update(&db.to_update(None), "b").unwrap();

    assert!(!a.root().join("n.md").exists(), "the file is deleted from the vault");
    let trash = a.root().join(".spidernotes").join("trash").join(s.uuid.to_string());
    let entries: Vec<PathBuf> =
        std::fs::read_dir(&trash).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(entries.len(), 1, "the remotely deleted file must land in the trash");
    assert!(
        std::fs::read_to_string(&entries[0]).unwrap().contains("line1"),
        "the trash copy must hold the file content"
    );
}

#[test]
fn crash_between_doc_save_and_file_write_keeps_the_merge() {
    // A applies B's disjoint edit. The merged CRDT doc is persisted
    // (save_crdt) and the process dies before the markdown file is
    // written. Reopening must roll the file FORWARD from the doc (the
    // intent journal) — the old behavior realigned the doc to the file,
    // rolling the merge back as fresh local ops that then propagated
    // the rollback to the peer.
    let (mut a, ga) = mk_vault();
    let _s = a.write("n.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10").unwrap();
    let (mut b, _gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    // one sync round: exchange the full CRDT states so both devices
    // hold the SAME history (the real sync loop does this — the
    // identical-content canonical adoption unifies the bootstraps)
    let sa = a.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
    let ca = std::fs::read_to_string(a.root().join("n.md")).unwrap();
    let mut ua = sa.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&sa.uuid);
    let _ = b.apply_update(&ua, "a").unwrap();
    let sb = b.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
    let cb = std::fs::read_to_string(b.root().join("n.md")).unwrap();
    let mut ub = sb.to_update(Some(cb));
    ub.crdt = b.crdt_full_state(&sb.uuid);
    let _ = a.apply_update(&ub, "b").unwrap();

    // both sides edit disjoint lines offline
    a.write("n.md", "l1\nl2\nA3\nl4\nl5\nl6\nl7\nl8\nl9\nl10").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    b.write("n.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nB9\nl10").unwrap();

    // A applies B's edit: the merge happens (Merged branch), the doc is
    // saved, then a crash before the file write (the update carries the
    // full CRDT state, as the real sync loop does)
    let sb = b.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
    let theirs = std::fs::read_to_string(b.root().join("n.md")).unwrap();
    let mut update = sb.to_update(Some(theirs));
    update.crdt = b.crdt_full_state(&sb.uuid);
    a.crdt_fault_after_doc_save = true;
    let res = a.apply_update(&update, "b");
    a.crdt_fault_after_doc_save = false;
    assert!(res.is_err(), "the injected crash must fire");
    assert!(
        !std::fs::read_to_string(a.root().join("n.md")).unwrap().contains("B9"),
        "precondition: the file was not written before the crash"
    );

    // reopen, then sync: the intent journal rolls the file forward
    // from the doc, and the merge reaches the peer
    let mut a =
        Vault::open(&ga.0, DeviceIdentity::generate("test-device").unwrap()).unwrap();
    let sb = b.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
    let theirs = std::fs::read_to_string(b.root().join("n.md")).unwrap();
    let mut update = sb.to_update(Some(theirs));
    update.crdt = b.crdt_full_state(&sb.uuid);
    let _ = a.apply_update(&update, "b").unwrap();

    let file = std::fs::read_to_string(a.root().join("n.md")).unwrap();
    assert!(
        file.contains("B9"),
        "B's edit must survive the crash (intent roll-forward): {file}"
    );
    assert!(
        file.contains("A3"),
        "A's edit must survive the crash (intent roll-forward): {file}"
    );
    assert!(
        file.contains("l1") && file.contains("l10"),
        "the rest of the content must be intact: {file}"
    );

    // and the peer holds the same merged content (no rollback ops)
    let sa = a.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
    let ca = std::fs::read_to_string(a.root().join("n.md")).unwrap();
    let mut update = sa.to_update(Some(ca));
    update.crdt = a.crdt_full_state(&sa.uuid);
    let _ = b.apply_update(&update, "a").unwrap();
    let fb = std::fs::read_to_string(b.root().join("n.md")).unwrap();
    assert_eq!(file, fb, "both sides must hold the merged content");
    assert!(a.conflicts().is_empty() && b.conflicts().is_empty());
}

#[test]
fn truncated_seed_does_not_merge_cleanly_with_duplicated_tail() {
    // A's seed file is truncated (a crash mid-write / corruption).
    // Both devices edit the same line that lives in the truncated tail.
    // The merge must NOT run against the truncated seed — against it,
    // both sides "insert" the whole tail at the same position, the
    // three-way calls that clean, and the result carries the tail twice
    // (A6 and B6 side by side). The seed's hash mismatch means "no
    // verified base" = conflict (or the legacy sidecar decides), never
    // a fake clean merge.
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8").unwrap();
    let (mut b, _gb) = mk_vault();
    // B adopts A's history (unknown-note adoption — shared history)
    let mut ua = s.to_update(Some(std::fs::read_to_string(ga.0.join("n.md")).unwrap()));
    ua.crdt = a.crdt_full_state(&s.uuid);
    let _ = b.apply_update(&ua, "a").unwrap();
    // A keeps the legacy base sidecar (intact) for the fallback path
    a.set_base(&s.uuid, &std::fs::read_to_string(ga.0.join("n.md")).unwrap())
        .unwrap();

    // truncate A's seed file: everything from l5 on vanishes from the
    // base
    let seed = ga.0.join(".spidernotes").join("crdt").join(format!("{}.seed", s.uuid));
    let c = std::fs::read_to_string(&seed).unwrap();
    // cut at the end of the l4 line (no trailing newline): the truncated
    // base is a clean prefix, so both sides' tail edits look like
    // same-position inserts against it
    let cut = c.find("l5\n").expect("seed must contain l5") - 1;
    std::fs::write(&seed, &c[..cut]).unwrap();

    // both devices edit the same line in the truncated tail
    a.write("n.md", "l1\nl2\nl3\nl4\nl5\nA6\nl7\nl8").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    b.write("n.md", "l1\nl2\nl3\nl4\nl5\nB6\nl7\nl8").unwrap();

    // sync, both directions (with the CRDT state, as the real loop does)
    let sa = a.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
    let ca = std::fs::read_to_string(a.root().join("n.md")).unwrap();
    let mut ua = sa.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&sa.uuid);
    let sb = b.live_notes().into_iter().find(|n| n.path == "n.md").unwrap();
    let cb = std::fs::read_to_string(b.root().join("n.md")).unwrap();
    let mut ub = sb.to_update(Some(cb));
    ub.crdt = b.crdt_full_state(&sb.uuid);
    let _ = b.apply_update(&ua, "a").unwrap();
    let _ = a.apply_update(&ub, "b").unwrap();

    // no duplicated tail: A6 and B6 must not coexist in either file
    for (v, tag) in [(&a, "a"), (&b, "b")] {
        let c = std::fs::read_to_string(v.root().join("n.md")).unwrap();
        assert!(
            !(c.contains("A6") && c.contains("B6")),
            "{tag}: the truncated seed produced a fake clean merge with a duplicated tail: {c}"
        );
    }
    // the acceptable outcome is a conflict (the base cannot be verified)
    assert!(
        !a.conflicts().is_empty() || !b.conflicts().is_empty(),
        "a conflict must be recorded when the base cannot be verified"
    );
}

#[test]
#[ignore = "benchmark: 3000-note first sync (run with --ignored --nocapture)"]
fn bench_first_sync_3000_notes() {
    // the pre-0.5.4 manifest (JSON of ALL notes) was reloaded and
    // re-saved — 2 fsyncs per save — on EVERY note of a sync
    // (save_crdt, write_seed, record_shared, load_or_bootstrap_crdt):
    // O(N^2) manifest IO for the first sync of a big vault. This
    // benchmark measures the first sync (device B receives all N of
    // A's notes): wall time + fsync count. Run:
    //   cargo test -p spidernotes-core --release -- --ignored --nocapture
    const N: usize = 3000;
    let (mut a, _env_a) = mk_vault();
    for i in 0..N {
        a.write(&format!("n{i:04}.md"), &format!("line1\nline{i}\nline3"))
            .unwrap();
    }
    let (mut b, _env_b) = mk_vault();
    let updates: Vec<_> = a
        .live_notes()
        .into_iter()
        .map(|s| {
            let content = std::fs::read_to_string(a.root().join(&s.path)).unwrap();
            let mut u = s.to_update(Some(content));
            u.crdt = a.crdt_full_state(&s.uuid);
            u
        })
        .collect();

    crate::fsutil::test_reset_fsync_count();
    let start = std::time::Instant::now();
    for u in &updates {
        b.apply_update(u, "a").unwrap();
    }
    let elapsed = start.elapsed();
    let fsyncs = crate::fsutil::test_fsync_count();
    eprintln!("BENCH N={N} first-sync: time={elapsed:?} fsyncs={fsyncs}");
    assert_eq!(b.live_notes().len(), N, "all notes must arrive");
}

#[test]
fn scan_refreshes_hash_of_externally_modified_file() {
    // P1-8: a note edited OUTSIDE the app (another editor / cloud sync)
    // must be detected by scan_and_repair: its hash must be refreshed so
    // the edit is pushed to peers instead of being silently lost.
    let (mut v, g) = mk_vault();
    let s = v.write("n.md", "original content").unwrap();
    let hash_before = s.hash.clone();
    // externally modify the file
    std::fs::write(g.0.join("n.md"), "externally modified content").unwrap();
    v.scan_and_repair().unwrap();
    let s2 = v.get(&s.uuid).unwrap();
    assert_ne!(
        s2.hash, hash_before,
        "scan must refresh the hash of an externally modified live note"
    );
}

#[test]
fn overwrite_snapshots_previous_version_and_restores_it() {
    // P1-5: when a note is overwritten by a local save, the previous
    // version is kept as a local snapshot and restore_previous brings it
    // back (the safety net for "I pasted over the whole note").
    let (mut v, _g) = mk_vault();
    let s1 = v.write("n.md", "version one").unwrap();
    let s2 = v.write("n.md", "version two").unwrap();
    assert_eq!(s1.uuid, s2.uuid);
    let restored = v
        .restore_previous(&s2.uuid)
        .unwrap()
        .expect("a snapshot of the replaced version must exist");
    assert_eq!(
        restored.hash, s1.hash,
        "restore must bring back exactly the previous version"
    );
    let n = v.read(&s2.uuid).unwrap();
    assert!(
        n.content.contains("version one"),
        "restored content must be the previous one"
    );
}

#[test]
fn new_note_has_nothing_to_restore() {
    let (mut v, _g) = mk_vault();
    let s = v.write("n.md", "first and only version").unwrap();
    assert!(
        v.restore_previous(&s.uuid)
            .unwrap()
            .is_none(),
        "a note that was never overwritten has no previous version"
    );
}

#[test]
fn remote_adopt_snapshots_replaced_version() {
    // P1-5: a peer's version replacing our copy (adopt) must also leave
    // the replaced version restorable.
    let (mut a, _ga) = mk_vault();
    let s = a.write("n.md", "shared base version").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "peer's new version").unwrap();
    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    // A is still on the shared base -> it adopts B's version
    a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
    assert_ne!(
        a.get(&s.uuid).unwrap().hash, s.hash,
        "adopt must actually replace the content"
    );
    let restored = a
        .restore_previous(&s.uuid)
        .unwrap()
        .expect("adopt must snapshot the version it replaced");
    assert_eq!(restored.hash, s.hash);
}

#[test]
fn merged_result_snapshots_pre_merge_version() {
    // P1-5: a clean three-way merge replaces our pre-merge version —
    // that version must be restorable.
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "l1\nl2\nl3").unwrap();
    let (mut b, gb) = mk_vault();
    share(&mut a, &mut b, "n.md");

    std::thread::sleep(std::time::Duration::from_millis(20));
    let sa2 = a.write("n.md", "A1\nl2\nl3").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let sb = b.write("n.md", "l1\nl2\nB3").unwrap();

    let theirs = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    a.apply_update(&sb.to_update(Some(theirs)), "b").unwrap();
    let merged = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(merged.contains("A1") && merged.contains("B3"), "{merged}");
    let restored = a
        .restore_previous(&s.uuid)
        .unwrap()
        .expect("the merge must snapshot our pre-merge version");
    assert_eq!(restored.hash, sa2.hash);
}

#[test]
fn reappeared_file_does_not_resurrect_deleted_note() {
    // P1-11: a deleted note's file reappears on disk (stale cloud copy,
    // backup restore, manual re-copy). Auto-resurrecting it with a fresh
    // (newest) HLC would override the delete and propagate that choice to
    // every peer. Instead (golden rule: keep both): the tombstone stays
    // (the delete wins) and the file is indexed as a NEW note — the
    // content is preserved, nothing is auto-chosen for the old identity.
    let (mut v, g) = mk_vault();
    let s = v.write("n.md", "deleted note content").unwrap();
    let file_before = std::fs::read_to_string(g.0.join("n.md")).unwrap();
    v.delete(&s.uuid).unwrap();
    assert!(v.get(&s.uuid).unwrap().deleted);

    // a stale copy of the deleted file (id in the frontmatter included)
    // reappears at the same path
    std::fs::write(g.0.join("n.md"), &file_before).unwrap();
    v.scan_and_repair().unwrap();

    assert!(
        v.get(&s.uuid).unwrap().deleted,
        "the tombstone must survive: the delete is not auto-overridden"
    );
    let live: Vec<_> = v
        .live_notes()
        .into_iter()
        .filter(|n| n.path == "n.md")
        .collect();
    assert_eq!(
        live.len(),
        1,
        "the reappeared file is kept — as a new note"
    );
    assert_ne!(live[0].uuid, s.uuid, "the dead identity is not reused");
    assert!(v
        .read(&live[0].uuid)
        .unwrap()
        .content
        .contains("deleted note content"));
}

#[test]
fn copy_of_deleted_file_at_new_path_gets_fresh_identity() {
    // P1-11: a copy of a deleted note's file at a NEW path must not steal
    // the deleted note's uuid from the frontmatter either — that would
    // resurrect the delete with a fresh HLC under a different path.
    let (mut v, g) = mk_vault();
    let s = v.write("orig.md", "orig content").unwrap();
    let file = std::fs::read_to_string(g.0.join("orig.md")).unwrap();
    v.delete(&s.uuid).unwrap();

    std::fs::create_dir_all(g.0.join("sub")).unwrap();
    std::fs::write(g.0.join("sub/copy.md"), &file).unwrap();
    v.scan_and_repair().unwrap();

    assert!(v.get(&s.uuid).unwrap().deleted, "tombstone stays");
    let live: Vec<_> = v
        .live_notes()
        .into_iter()
        .filter(|n| n.path == "sub/copy.md")
        .collect();
    assert_eq!(live.len(), 1, "the copy is kept");
    assert_ne!(live[0].uuid, s.uuid, "the dead identity is not reused");
}

#[test]
fn conflict_not_recorded_when_sidecar_cannot_be_written() {
    // P1-10: a conflict entry without its content is a silent loss — the
    // peer's version is marked "kept" but unreadable, and the dedup key
    // would block re-creating it. When the sidecar cannot be written the
    // conflict must NOT be recorded: the peer still holds the version and
    // re-sends it on the next sync, where storage is retried.
    let (mut a, ga) = mk_vault();
    let _sa = a.write("n.md", "A version").unwrap();
    let (mut b, _gb) = mk_vault();
    let sb = b.write("n.md", "B version").unwrap();

    // make the sidecar dir impossible to create (a file in the way)
    let conf_dir = ga.0.join(".spidernotes").join("conflicts");
    std::fs::write(&conf_dir, b"blocker").unwrap();

    a.apply_update(&sb.to_update(Some("B version".into())), "b")
        .unwrap();
    assert!(
        a.conflicts().is_empty(),
        "a conflict must not be recorded when its content cannot be stored"
    );
    assert!(
        std::fs::read_to_string(ga.0.join("n.md"))
            .unwrap()
            .contains("A version"),
        "our live version must stay"
    );

    // the obstacle is gone: the next sync records the conflict normally
    std::fs::remove_file(&conf_dir).unwrap();
    a.apply_update(&sb.to_update(Some("B version".into())), "b")
        .unwrap();
    assert_eq!(
        a.conflicts().len(),
        1,
        "the version is picked up when storage works again"
    );
    assert!(a
        .conflict_content(&a.conflicts()[0].id)
        .unwrap()
        .contains("B version"));
}

#[test]
fn conflict_not_recorded_when_list_cannot_be_saved() {
    // P1-10: if conflicts.json cannot be persisted, the in-memory entry
    // would be lost on the next open (a half-recorded conflict). Roll it
    // back — list entry AND sidecar — so the next sync retries cleanly.
    let (mut a, ga) = mk_vault();
    let _sa = a.write("n.md", "A version").unwrap();
    let (mut b, _gb) = mk_vault();
    let sb = b.write("n.md", "B version").unwrap();

    // make conflicts.json impossible to write (a directory in the way)
    std::fs::create_dir_all(ga.0.join(".spidernotes").join("conflicts.json"))
        .unwrap();

    a.apply_update(&sb.to_update(Some("B version".into())), "b")
        .unwrap();
    assert!(
        a.conflicts().is_empty(),
        "the conflict must be rolled back when the list cannot be saved"
    );
    let sidecars = std::fs::read_dir(ga.0.join(".spidernotes").join("conflicts"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(sidecars, 0, "no orphaned sidecar left behind");
}

#[test]
fn stale_base_anchor_does_not_conflict_when_we_hold_no_unique_ops() {
    // Regression (the field incident): a passive device holds the
    // peer's LATEST content, but its base anchor is STALE (a shared
    // record whose state vector was lost — a pre-0.5.4 record, or a
    // sync that died between the doc save and the shared-record
    // write). It holds NO unique ops, so the peer's newer history is
    // a strict superset of its own: adopt it as-is. Previously the
    // three-way ran against the stale seed and every peer edit on a
    // line touched since the anchor became a spurious conflict
    // (two peer edits -> two conflicts on a device that never wrote).
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "l1\nl2\nl3").unwrap();
    let (mut b, _gb) = mk_vault();

    // one exchange: b (unknown to the note) adopts a's full state
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = s.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();

    // a edits line 3 (a long session); b adopts it cleanly
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "l1\nl2\nL3a").unwrap();
    let sa = a.get(&s.uuid).unwrap();
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = sa.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();
    assert!(
        std::fs::read_to_string(_gb.0.join("n.md"))
            .unwrap()
            .contains("L3a")
    );
    assert!(b.conflicts().is_empty());

    // stale b's anchor: the shared record loses its state vector
    // (crdt_base_for now falls back to the ORIGINAL seed — the
    // bootstrap content "l1\nl2\nl3", not b's current file)
    let dev_a = a.index.device.as_ref().unwrap().id.clone();
    b.manifest
        .notes
        .get_mut(&s.uuid)
        .unwrap()
        .shared_sv
        .remove(&dev_a);
    b.manifest_mutated();

    // a edits the SAME line again; b holds no unique ops -> adopt
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "l1\nl2\nL3b").unwrap();
    let sa = a.get(&s.uuid).unwrap();
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = sa.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();
    assert!(
        b.conflicts().is_empty(),
        "a device with no unique ops must not conflict: {:?}",
        b.conflicts()
    );
    assert!(
        std::fs::read_to_string(_gb.0.join("n.md"))
            .unwrap()
            .contains("L3b")
    );

    // and the next edit of the session: still no second conflict
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "l1\nl2\nL3c").unwrap();
    let sa = a.get(&s.uuid).unwrap();
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = sa.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();
    assert_eq!(
        b.conflicts().len(),
        0,
        "every version must not pile up a new conflict"
    );
    assert!(
        std::fs::read_to_string(_gb.0.join("n.md"))
            .unwrap()
            .contains("L3c")
    );
}

#[test]
fn colliding_peer_state_is_not_persisted_and_our_edits_survive() {
    // A well-behaved peer cannot send items under OUR session client id
    // — the only sources are another session that drew the same random
    // 32-bit id (birthday collision) or a corrupt state. When such a
    // state arrives on the MERGE path (both sides diverged, the doc is
    // KEPT, not replaced), integrating it mixes two histories under one
    // writer: same (client, clock) items resolve to the first-integrated
    // one and edits are dropped silently. The three-way content decision
    // still stands (it is derived from the FILES, not the doc), but the
    // colliding STATE must never be persisted or recorded as shared —
    // otherwise the corruption is durable and re-broadcast to every
    // other peer.
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "l1\nl2\nl3").unwrap();
    let (mut b, _gb) = mk_vault();

    // shared CRDT history: b adopts a's state
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = s.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();

    // both sides diverge: a appends A4, b rewrites line 2
    std::thread::sleep(std::time::Duration::from_millis(20));
    a.write("n.md", "l1\nl2\nl3\nA4").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    b.write("n.md", "l1\nL2b\nl3").unwrap();

    let sa = a.get(&s.uuid).unwrap();
    let a_state = a.crdt_full_state(&s.uuid).unwrap();
    let client_b = b.crdt_client();
    let before_state = b.crdt_full_state(&s.uuid).unwrap();
    let before_sv = b.manifest.notes.get(&s.uuid).unwrap().sv.clone();

    // forge what a birthday-colliding session would send: items under
    // b's OWN client id (a long text so their clock passes b's), plus
    // a's history
    let extra: String = (0..50).map(|i| format!("EXTRA{}\n", i)).collect();
    let fake_dir = tmpdir();
    let fake_path = fake_dir.join("fake.crdt");
    let mut fake =
        crate::crdt::NoteDoc::bootstrap(&fake_path, client_b, &extra).unwrap();
    fake.apply_remote(&a_state).unwrap();
    let forged = fake.full_state();
    let forged_text = fake.content();

    // b applies it: b's HLC is newer (!winning), both diverged -> the
    // merge path keeps b's doc (unlike a full adopt, which is safe by
    // construction: it replaces the history under a fresh client)
    let mut ua = sa.to_update(Some(forged_text.clone()));
    ua.crdt = Some(forged);
    b.apply_update(&ua, "a").unwrap();

    // the content decision stands: the three-way combines everything —
    // b's edit, a's edit, and the peer's lines; nothing is dropped
    let file = std::fs::read_to_string(_gb.0.join("n.md")).unwrap();
    assert!(file.contains("L2b"), "b's edit must survive: {file}");
    assert!(file.contains("A4"), "a's edit must survive: {file}");
    assert!(file.contains("EXTRA49"), "the peer's lines must be present: {file}");
    // the colliding state was NOT persisted: the doc on disk is the
    // pre-update one, and the manifest SV did not advance our client
    let after_state = b.crdt_full_state(&s.uuid).unwrap();
    assert_eq!(
        before_state, after_state,
        "the colliding state must not be persisted to the doc"
    );
    let e = b.manifest.notes.get(&s.uuid).unwrap();
    assert_eq!(
        e.sv, before_sv,
        "the manifest SV must not change: a colliding state was not applied"
    );
}

#[test]
fn stale_editor_autosave_does_not_clobber_peer_edit() {
    // Field report: two devices, one note, edits in two different places.
    // Device A has the note OPEN in the editor: its buffer holds the
    // pre-sync text. A sync pulls B's line-10 edit into A's file while
    // the buffer is dirty (the editor reload skips dirty notes, by
    // design — to protect in-flight input). A's pending autosave then
    // writes the STALE buffer: `write` diffs it against the POST-sync
    // file, so the diff is a silent DELETE of B's line, recorded as A's
    // CRDT op and propagated to B. Result: B's edit vanishes from BOTH
    // devices — "the last sent version wins", no conflict.
    let base = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10";
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", base).unwrap();
    let (mut b, gb) = mk_vault();

    // A opens the note in the editor: the base the editor will pass on
    // save is the file content it was loaded from (frontmatter included)
    let editor_base = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(editor_base.contains(base));

    // one exchange: b adopts a's state (shared history from then on)
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = s.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();

    // a edits line 1 (autosaved), b edits line 10 (different places)
    std::thread::sleep(std::time::Duration::from_millis(20));
    let a_edit = editor_base.replace("l1\n", "L1\n");
    a.write("n.md", &a_edit).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let cb = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    b.write("n.md", &cb.replace("l10", "L10b")).unwrap();

    // full exchange both ways -> both files hold both edits
    let sa = a.get(&s.uuid).unwrap();
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = sa.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();
    let sb = b.get(&s.uuid).unwrap();
    let cb = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    let mut ub = sb.to_update(Some(cb));
    ub.crdt = b.crdt_full_state(&s.uuid);
    a.apply_update(&ub, "b").unwrap();
    let fa = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let fb = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    assert!(fa.contains("L1") && fa.contains("L10b"), "a: {fa}");
    assert!(fb.contains("L1") && fb.contains("L10b"), "b: {fb}");

    // A's editor buffer = the PRE-sync text (a's own edit, no L10b):
    // it survived the sync (dirty notes are not reloaded) and its
    // autosave fires now. The editor passes the content it was loaded
    // from — the save merges against it instead of replacing the
    // post-sync file.
    let out = a
        .write_with_base("n.md", &a_edit, Some(&editor_base))
        .unwrap();
    match &out {
        WriteOutcome::Merged { content, .. } => {
            assert!(
                content.contains("L1") && content.contains("L10b"),
                "the merge must keep both edits: {content}"
            );
        }
        other => panic!("expected a clean merge, got {other:?}"),
    }
    let fa = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(
        fa.contains("L1") && fa.contains("L10b"),
        "a's file must hold both edits: {fa}"
    );

    // the next exchange propagates the merged save
    let sa = a.get(&s.uuid).unwrap();
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = sa.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();

    // the peer's edit must survive the stale autosave on BOTH devices
    assert!(
        std::fs::read_to_string(gb.0.join("n.md"))
            .unwrap()
            .contains("L10b"),
        "b's edit must survive a's stale autosave: {}",
        std::fs::read_to_string(gb.0.join("n.md")).unwrap()
    );
}

#[test]
fn write_with_base_overlapping_edits_writes_nothing_and_asks() {
    // The editor and the file changed the SAME lines since the editor
    // loaded the note: the merge is impossible, so nothing is written
    // and the outcome carries the disk version — the caller asks the
    // user which version to keep (never a silent overwrite either way).
    let base = "l1\nl2\nl3";
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", base).unwrap();
    let (mut b, gb) = mk_vault();
    // the editor loaded the note before b's edit arrived
    let editor_base = std::fs::read_to_string(ga.0.join("n.md")).unwrap();

    // shared history: b adopts a's state
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = s.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();

    // b rewrites line 1 and it reaches a (a's file now holds B1)
    std::thread::sleep(std::time::Duration::from_millis(20));
    b.write("n.md", "B1\nl2\nl3").unwrap();
    let sb = b.get(&s.uuid).unwrap();
    let cb = std::fs::read_to_string(gb.0.join("n.md")).unwrap();
    let mut ub = sb.to_update(Some(cb));
    ub.crdt = b.crdt_full_state(&s.uuid);
    a.apply_update(&ub, "b").unwrap();
    let before = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(before.contains("B1"));

    // a's editor (still on the loaded base) rewrote line 1 its own way
    let a_edit = editor_base.replace("l1\n", "A1\n");
    let out = a
        .write_with_base("n.md", &a_edit, Some(&editor_base))
        .unwrap();
    match out {
        WriteOutcome::Conflict { disk } => {
            assert_eq!(disk, before, "the disk version must be returned as-is");
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
    // nothing was written: the file still holds b's version
    assert_eq!(
        std::fs::read_to_string(ga.0.join("n.md")).unwrap(),
        before,
        "a conflicting save must not touch the file"
    );
    assert!(a.conflicts().is_empty(), "this is a save conflict, not a sync conflict");
}

#[test]
fn write_with_base_unchanged_file_keeps_plain_write() {
    // base == current file (no concurrent change): a plain write,
    // outcome Saved, nothing merged.
    let (mut a, ga) = mk_vault();
    a.write("n.md", "l1\nl2").unwrap();
    let base = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let out = a
        .write_with_base("n.md", &base.replace("l1\n", "L1\n"), Some(&base))
        .unwrap();
    match out {
        WriteOutcome::Saved(_) => {}
        other => panic!("expected a plain save, got {other:?}"),
    }
    let after = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    assert!(
        after.contains("L1\nl2"),
        "the plain write must land: {after}"
    );
}

#[test]
fn write_with_base_none_base_replaces_even_when_file_changed() {
    // No base (the caller does not know what it started from): the old
    // unconditional write semantics — used for the explicit
    // "keep my version" resolution and for programmatic writes.
    let (mut a, ga) = mk_vault();
    a.write("n.md", "l1\nl2").unwrap();
    // the file changes out-of-band
    let p = ga.0.join("n.md");
    let c = std::fs::read_to_string(&p).unwrap();
    std::fs::write(&p, c.replace("l2", "external\nl2")).unwrap();
    let out = a.write_with_base("n.md", "L1\nl2", None).unwrap();
    match out {
        WriteOutcome::Saved(_) => {}
        other => panic!("expected a plain save, got {other:?}"),
    }
    let after = std::fs::read_to_string(&p).unwrap();
    assert!(after.contains("L1") && after.contains("l2"));
    assert!(!after.contains("external"), "no base: the write replaces");
}

#[test]
fn record_shared_write_failure_keeps_manifest_consistent() {
    // A failed shared-record write must not leave the manifest claiming
    // a record the file does not hold: read_shared would then reject it
    // on every sync (hash mismatch) and crdt_base_for would fall back
    // to the stale seed — a silent, permanent anchor degradation.
    let (mut a, ga) = mk_vault();
    let s = a.write("n.md", "l1\nl2").unwrap();
    let (mut b, _gb) = mk_vault();
    let ca = std::fs::read_to_string(ga.0.join("n.md")).unwrap();
    let mut ua = s.to_update(Some(ca));
    ua.crdt = a.crdt_full_state(&s.uuid);
    b.apply_update(&ua, "a").unwrap();
    let dev_a = a.index.device.as_ref().unwrap().id.clone();
    let before = b.manifest.notes.get(&s.uuid).unwrap().shared.clone();
    assert!(!before.is_empty(), "precondition: a shared record exists");
    // make the record path unwritable: a directory in the way
    let p = b.crdt_shared_path(&s.uuid, &dev_a);
    std::fs::remove_file(&p).unwrap();
    std::fs::create_dir_all(&p).unwrap();
    b.record_shared(&s.uuid, &dev_a, "NEW CONTENT", &[]);
    let after = b.manifest.notes.get(&s.uuid).unwrap().shared.clone();
    assert_eq!(
        before, after,
        "a failed record write must not update the manifest"
    );
}

// --- 0.5.9: peer input validation (path traversal / device format) ---
// A peer's NoteUpdate.path and hlc.device become FILE PATHS (note
// writes, remote deletes, shared-record keys). An honest peer only ever
// sends vault-relative `.md` paths and 16/64-hex device ids; anything
// else must be rejected wholesale — no file operation, no index entry,
// no clock absorption.

fn peer_update_with(path: &str, device: &str) -> NoteUpdate {
    NoteUpdate {
        uuid: Uuid::new_v4(),
        path: path.into(),
        hlc: Hlc::from_parts(crate::hlc::now_ms().saturating_add(1000), 0, device.into()),
        hash: None,
        deleted: false,
        content: Some("# Evil\n".into()),
        assets: None,
        base_hash: None,
        forced: false,
        crdt: None,
    }
}

const VALID_SHORT_DEV: &str = "a1b2c3d4e5f60718";

#[test]
fn peer_path_validator_rules() {
    assert!(is_valid_peer_note_path("a.md"));
    assert!(is_valid_peer_note_path("a/b/c.md"));
    assert!(is_valid_peer_note_path(".hidden/n.md"));
    assert!(!is_valid_peer_note_path(""));
    assert!(!is_valid_peer_note_path("  "));
    assert!(!is_valid_peer_note_path("/abs.md"));
    assert!(!is_valid_peer_note_path("../x.md"));
    assert!(!is_valid_peer_note_path("a/../b.md"));
    assert!(!is_valid_peer_note_path("a/./b.md"));
    assert!(!is_valid_peer_note_path("a//b.md"));
    assert!(!is_valid_peer_note_path("a/b.md/"));
    assert!(!is_valid_peer_note_path(".spidernotes/x.md"));
    assert!(!is_valid_peer_note_path("a/.assets/x.md"));
    assert!(!is_valid_peer_note_path("C:/x.md"));
    assert!(!is_valid_peer_note_path("C:x.md"));
    assert!(!is_valid_peer_note_path("\\\\share/x.md"));
    assert!(!is_valid_peer_note_path("a/b.txt"));
    assert!(!is_valid_peer_note_path("a\0b.md"));
    assert!(!is_valid_peer_note_path(&"a".repeat(4097)));
    assert!(is_valid_peer_note_path(&format!("a/{}.md", "b".repeat(4090))));

    // --- 0.5.10 (P1): the validator must behave identically on every OS.
    // On Windows '\' is a separator and device names are reserved, so the
    // rules below reject inputs that the old '/'-only split let through.
    // R1: any backslash (honest peers always send '/')
    assert!(!is_valid_peer_note_path("a\\..\\..\\x.md"));
    assert!(!is_valid_peer_note_path("\\x.md"));
    assert!(!is_valid_peer_note_path("a\\b.md"));
    // R2: any ':' in any component (not just a leading drive letter)
    assert!(!is_valid_peer_note_path("x/a:b.md"));
    assert!(!is_valid_peer_note_path("a/b:c.md"));
    // R3: Windows reserved device names, with or without extension,
    // case-insensitive (a substring is NOT reserved)
    assert!(!is_valid_peer_note_path("CON/b.md"));
    assert!(!is_valid_peer_note_path("con.md"));
    assert!(!is_valid_peer_note_path("Nul.md"));
    assert!(!is_valid_peer_note_path("COM1/b.md"));
    assert!(!is_valid_peer_note_path("lpt9.md"));
    assert!(!is_valid_peer_note_path("prn/b.md"));
    assert!(is_valid_peer_note_path("connect/b.md")); // not a reserved stem
    assert!(is_valid_peer_note_path("console.md"));
    // R4: a component ending in '.' or ' ' (Windows strips them)
    assert!(!is_valid_peer_note_path("a ./b.md"));
    assert!(!is_valid_peer_note_path("a./b.md"));
    // R5: reserved dirs, case-insensitive
    assert!(!is_valid_peer_note_path(".SPIDERNOTES/x.md"));
    assert!(!is_valid_peer_note_path("a/.Assets/x.md"));
    // R6: control characters U+0000-U+001F
    assert!(!is_valid_peer_note_path("a\tb.md"));
    assert!(!is_valid_peer_note_path("a\nb.md"));
    assert!(!is_valid_peer_note_path("a\x1fb.md"));
}

#[test]
fn device_id_format_rules() {
    assert!(is_valid_device_id(&"a1b2c3d4".repeat(8)));
    assert!(is_valid_device_id(&"0123456789abcdef".repeat(4)));
    assert!(!is_valid_device_id(&"a1b2c3d4".repeat(7))); // 56
    assert!(!is_valid_device_id(&"a1b2c3d4e".repeat(7))); // 63
    assert!(!is_valid_device_id(&"g1b2c3d4".repeat(8))); // 'g' not hex
    assert!(!is_valid_device_id(&"A1B2C3D4".repeat(8))); // uppercase
    assert!(!is_valid_device_id(&"a1b2 c3d4".repeat(8))); // space
    assert!(is_valid_short_device_id("a1b2c3d4e5f60718"));
    assert!(!is_valid_short_device_id("a1b2c3d4e5f6071")); // 15
    assert!(!is_valid_short_device_id("a1b2c3d4e5f607189")); // 17
    assert!(!is_valid_short_device_id("A1B2C3D4E5F60718")); // uppercase
    assert!(is_valid_hlc_device("a1b2c3d4e5f60718"));
    assert!(is_valid_hlc_device(&"a1b2c3d4".repeat(8)));
    assert!(!is_valid_hlc_device("evil"));
}

#[test]
fn peer_update_with_absolute_path_cannot_write_outside_vault() {
    let (mut v, _g) = mk_vault();
    let target = std::env::temp_dir().join(format!("sn-traversal-abs-{}", Uuid::new_v4()));
    let u = peer_update_with(&target.display().to_string(), VALID_SHORT_DEV);
    let applied = v.apply_update_peer(&u, "evil", None).unwrap();
    assert!(!applied, "an absolute peer path must be rejected");
    assert!(
        !target.exists(),
        "peer update wrote OUTSIDE the vault: {}",
        target.display()
    );
    assert_eq!(v.notes().len(), 0, "a rejected update must not enter the index");
    let _ = std::fs::remove_file(&target);
}

#[test]
fn peer_update_with_dotdot_path_cannot_escape_vault() {
    let (mut v, g) = mk_vault();
    let outside_name = format!("sn-traversal-dd-{}.md", Uuid::new_v4());
    let outside = g.0.parent().unwrap().join(&outside_name);
    let u = peer_update_with(&format!("../{outside_name}"), VALID_SHORT_DEV);
    let applied = v.apply_update_peer(&u, "evil", None).unwrap();
    assert!(!applied, "a '..' peer path must be rejected");
    assert!(!outside.exists(), "peer update escaped the vault: {}", outside.display());
    assert_eq!(v.notes().len(), 0);
}

#[test]
fn peer_update_with_traversal_hlc_device_is_rejected() {
    // hlc.device becomes the shared-record file key
    // (crdt/shared/<uuid>-<device>): a traversal there reaches
    // .spidernotes/index.json (vault bricked) or any sibling file.
    let (mut v, g) = mk_vault();
    let u = peer_update_with("note.md", "../../../../index.json");
    let applied = v.apply_update_peer(&u, "evil", None).unwrap();
    assert!(!applied, "a non-hex hlc.device must be rejected");
    assert_eq!(v.notes().len(), 0, "a rejected update must not enter the index");
    // nothing may have been written outside the crdt/shared dir
    let shared_dir = crate::crdt::Manifest::dir(&g.0).join("shared");
    if shared_dir.exists() {
        for e in std::fs::read_dir(&shared_dir).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            assert!(!name.contains(".."), "stray shared record escaped: {name}");
        }
    }
}

#[test]
fn peer_update_with_nonhex_hlc_device_is_rejected() {
    let (mut v, _g) = mk_vault();
    let u = peer_update_with("note.md", "evil-device-name");
    let applied = v.apply_update_peer(&u, "evil", None).unwrap();
    assert!(!applied, "a non-hex hlc.device must be rejected");
    assert_eq!(v.notes().len(), 0);
}

#[test]
fn peer_update_with_overlong_path_is_rejected() {
    let (mut v, _g) = mk_vault();
    let u = peer_update_with(&"a".repeat(5000), VALID_SHORT_DEV);
    let applied = v.apply_update_peer(&u, "evil", None).unwrap();
    assert!(!applied, "an overlong peer path must be rejected");
    assert_eq!(v.notes().len(), 0);
}

// --- 0.5.9: H4 — a peer's pathological HLC must not poison the clock ---

#[test]
fn peer_update_with_max_ms_cannot_poison_device_clock() {
    // hlc.ms = u64::MAX used to be absorbed into the persisted device
    // clock verbatim (never self-healing): every later local note
    // became a permanent LWW winner, and the poison propagated to
    // every peer syncing the affected note.
    let (mut v, _g) = mk_vault();
    let mut u = peer_update_with("n.md", VALID_SHORT_DEV);
    u.hlc.ms = u64::MAX;
    v.apply_update_peer(&u, "evil", None).unwrap();
    let now = crate::hlc::now_ms() as u128;
    let clock = v.index.device_clock.clone().unwrap();
    assert!(
        clock.ms as u128 <= now + Hlc::MAX_FUTURE_MS,
        "the persisted device clock must stay within now+24h, got {}",
        clock.ms
    );
    // the next local note gets a sane timestamp too
    let s = v.write("m.md", "local").unwrap();
    assert!(
        s.hlc.ms as u128 <= now + Hlc::MAX_FUTURE_MS + 10_000,
        "local notes must not carry the poisoned timestamp"
    );
}

// --- 0.5.9: M10 — a peer's declared hash must match the content ---

#[test]
fn peer_update_with_mismatched_hash_stores_the_content_hash() {
    // The sender always sets the declared hash to body_hash of the exact
    // bytes it sends. A peer that declares a hash that does NOT match its
    // content is lying (or corrupted). The index must store the CONTENT
    // hash: a stored declared hash lets the peer make a Noop match
    // different content, or collide with a suppressed version's key.
    let (mut v, _g) = mk_vault();
    let content = "# T\npeer content A\n";
    let lying = body_hash("totally different content");
    assert_ne!(lying, body_hash(content), "test sanity: the lie must differ");
    let u = NoteUpdate {
        uuid: Uuid::new_v4(),
        path: "n.md".into(),
        hlc: Hlc::from_parts(crate::hlc::now_ms().saturating_add(1000), 0, VALID_SHORT_DEV.into()),
        hash: Some(lying.clone()),
        deleted: false,
        content: Some(content.into()),
        assets: None,
        base_hash: None,
        forced: false,
        crdt: None,
    };
    let applied = v.apply_update_peer(&u, "liar", None).unwrap();
    assert!(applied, "a new note from a peer must be applied");
    let stored = v.get(&u.uuid).unwrap().hash.clone();
    assert_eq!(
        stored,
        body_hash(content),
        "the index must store the CONTENT hash, not the peer's declared hash"
    );
    assert_ne!(stored, lying, "the lying declared hash must not be stored");
}

// --- 0.5.9: M12 — the trash must not grow without bound ---

#[test]
fn trash_respects_the_byte_budget() {
    let (mut v, _g) = mk_vault();
    assert_eq!(v.trash_bytes(), 0);
    // deleting a note lands its file in the trash (30-day retention)
    let s = v.write("n.md", "x").unwrap();
    v.delete(&s.uuid).unwrap();
    let used = v.trash_bytes();
    assert!(used > 0, "the deleted file must be in the trash");
    // the gate: a file that just fits the remaining budget is allowed,
    // one byte over is rejected (against the real 1 GiB budget)
    assert!(v.fits_in_trash(MAX_TRASH_BYTES - used, MAX_TRASH_BYTES), "just fits");
    assert!(
        !v.fits_in_trash(MAX_TRASH_BYTES - used + 1, MAX_TRASH_BYTES),
        "one byte over the budget must be rejected"
    );
}

// 0.5.9 (L1): a trashed file is the user's content — owner read/write only
#[cfg(unix)]
#[test]
fn trashed_file_is_0600() {
    use std::os::unix::fs::PermissionsExt;
    let (mut v, g) = mk_vault();
    let s = v.write("n.md", "secret").unwrap();
    v.delete(&s.uuid).unwrap();
    let dir = g.0.join(crate::index::Index::DIR).join("trash").join(s.uuid.to_string());
    let entry = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .next()
        .expect("the deleted file must be in the trash");
    let mode = entry.metadata().unwrap().permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o600,
        "trashed files must be 0600, got {:03o}",
        mode & 0o777
    );
}

// 0.5.9 (L3): a symlinked directory inside the vault must not be walked.
// Following it would index (and sync to peers) `.md` files that live
// OUTSIDE the vault (an untrusted archive or a local attacker plants the
// link; the target is arbitrary).
#[cfg(unix)]
#[test]
fn walk_does_not_follow_symlinked_dirs() {
    use std::os::unix::fs::symlink;
    let (mut v, g) = mk_vault();
    v.write("real.md", "real note").unwrap();
    // a sensitive note OUTSIDE the vault
    let outside =
        std::env::temp_dir().join(format!("sn-outside-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.md"), b"secret external note").unwrap();
    // a symlink inside the vault pointing at it
    let link = g.0.join("link");
    symlink(&outside, &link).unwrap();
    let _report = v.scan_and_repair().unwrap();
    let paths: Vec<String> = v.live_notes().iter().map(|n| n.path.clone()).collect();
    assert!(
        paths.iter().any(|p| p == "real.md"),
        "the real note must be indexed"
    );
    assert!(
        !paths.iter().any(|p| p.starts_with("link/")),
        "a symlinked dir must not be walked into: {paths:?}"
    );
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&outside);
}
