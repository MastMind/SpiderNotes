import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import * as api from "./api";
import type { AssetReport, Backlink, Conflict, NoteSummary, OpenResult, PeerInfo, P2pSettings, TagCount } from "./types";
import { formatBytes } from "./format";
import { Dialog } from "./Dialog";
import { Editor } from "./Editor";
import { setMediaPort, setVaultRoot } from "./livePreview";
import { NotesTree, formatWhen } from "./NotesTree";
import { PeersPanel } from "./PeersPanel";
import { THEMES } from "./themes";
import {
  CloseIcon,
  GearIcon,
  GlobeIcon,
  MoveHorizontalIcon,
  NoteIcon,
  PlusIcon,
  SearchIcon,
  SyncIcon,
  WarnIcon,
  WifiIcon,
  WifiOffIcon,
} from "./icons";

function savedVaultPath(): string {
  return localStorage.getItem("sn.vaultPath") || "";
}

function ts(): string {
  return new Date().toLocaleTimeString("ru-RU");
}

export default function App() {
  const [open, setOpen] = useState<OpenResult | null>(null);
  const [pathInput, setPathInput] = useState(savedVaultPath());
  const [notes, setNotes] = useState<NoteSummary[]>([]);
  const [folders, setFolders] = useState<string[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  // The note open at the last quit, snapshotted at mount: the persistence
  // effect below syncs `selected` -> storage, and its mount run (selected is
  // still null) would erase the stored uuid before the async vault-open
  // effect gets to restore it. The snapshot is taken before any effect runs,
  // so restoring always reads the pre-erasure value.
  const [lastNoteAtLoad] = useState(() => localStorage.getItem("sn.lastNote"));
  const [doc, setDoc] = useState("");
  const [dirty, setDirty] = useState(false);
  const [query, setQuery] = useState("");
  const [peers, setPeers] = useState<PeerInfo[]>([]);
  // sync footer data (refreshed with the note list, i.e. after every sync)
  const [p2p, setP2p] = useState<P2pSettings | null>(null);
  const [ssOn, setSsOn] = useState(false);
  // pending sync conflicts (three-way merge leftovers); the note rows show
  // a warning icon, the panel below offers both versions for a decision
  const [conflicts, setConflicts] = useState<Conflict[]>([]);
  const [conflictView, setConflictView] = useState<Conflict | null>(null);
  const [conflictParts, setConflictParts] = useState<{
    ours: string;
    theirs: string;
  } | null>(null);
  // 0.5.7: a save whose edits overlap a concurrent on-disk change (a peer
  // sync, an external editor). Nothing was written; the user picks which
  // version to keep. `disk` is the version the file holds, `mine` the
  // editor's buffer (captured here so the dialog stays correct even if the
  // note is closed in the meantime).
  const [saveConflict, setSaveConflict] = useState<{
    path: string;
    disk: string;
    mine: string;
  } | null>(null);
  const [log, setLog] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  // mass file disappearance — the files of N live notes vanished
  // out-of-band (folder move / cloud client / antivirus); no tombstones
  // until the user confirms, so nothing is deleted on the peers yet
  const [massDisappeared, setMassDisappeared] = useState(0);
  // Linux: the backend auto-restarts a crashed WebKit renderer. This page
  // is the FRESH one after such a restart — the banner tells the user the
  // display came back (and that the notes are intact).
  const [webviewBanner, setWebviewBanner] = useState<string | null>(null);
  // rename dialog: the note being renamed + the new name being typed
  const [renamingUuid, setRenamingUuid] = useState<string | null>(null);
  const [renameName, setRenameName] = useState("");
  // a vault picked via "Change vault…" — opened on the NEXT launch
  const [pendingVault, setPendingVault] = useState<string | null>(() =>
    localStorage.getItem("sn.pendingVaultPath")
  );
  // New-note dialog: name, "encrypt" flag, and (when encrypting) the
  // password typed twice. Replaces the old inline quick-create input.
  const [createOpen, setCreateOpen] = useState(false);
  const [createName, setCreateName] = useState("");
  const [createEncrypt, setCreateEncrypt] = useState(false);
  const [createPass, setCreatePass] = useState("");
  const [createPass2, setCreatePass2] = useState("");
  // Unlock dialog: an encrypted note awaiting its password. `action` is
  // what to do once unlocked (open it, or finish a pending move/delete).
  const [unlockState, setUnlockState] = useState<{
    uuid: string;
    action: "open" | "move" | "delete";
    moveDir?: string | null;
  } | null>(null);
  const [unlockPass, setUnlockPass] = useState("");
  // Encrypted notes unlocked in THIS session (their key is held in the
  // Rust app state); cleared on vault switch. Lets re-opening / moving /
  // deleting skip the password prompt.
  const unlockedRef = useRef<Set<string>>(new Set());
  // The "really delete?" confirmation for a note OR a folder. An in-app
  // dialog, NOT window.confirm: in the WKWebView the native confirm does not
  // reliably block (it can return before the user answers), so a deletion
  // could fire with no working prompt. State-driven, it is always shown and
  // the delete happens only after its explicit answer. For an encrypted note
  // the password dialog comes FIRST; this confirm is the second step.
  const [delConfirm, setDelConfirm] = useState<{
    kind: "note" | "folder";
    id: string; // note uuid or folder path
    label: string; // display path
    noteCount?: number; // folders only
  } | null>(null);
  // Orphan-asset scan result for the settings "Storage" section. Refreshed
  // after autosave (references change with the saved content), after a
  // vault opens and after a note unlocks.
  const [assetReport, setAssetReport] = useState<AssetReport | null>(null);
  const [cleanOpen, setCleanOpen] = useState(false);
  const [searchResults, setSearchResults] = useState<NoteSummary[] | null>(null);
  const [tags, setTags] = useState<TagCount[]>([]);
  const [activeTag, setActiveTag] = useState<string | null>(null);
  const [tagNotes, setTagNotes] = useState<NoteSummary[] | null>(null);
  const [backlinks, setBacklinks] = useState<Backlink[]>([]);
  const [showNet, setShowNet] = useState(
    () => localStorage.getItem("sn.showNet") === "1",
  );
  // Notes list panel; on narrow screens it starts hidden so the editor gets
  // the whole width (the choice is persisted after the first toggle).
  const [showSidebar, setShowSidebar] = useState(() => {
    const v = localStorage.getItem("sn.showSidebar");
    if (v === null) return window.innerWidth > 700;
    return v === "1";
  });
  // Notes-list panel width in px (desktop, drag the divider; 180..420).
  const [sidebarW, setSidebarW] = useState(() => {
    const n = parseInt(localStorage.getItem("sn.sidebarW") || "", 10);
    return Number.isFinite(n) && n >= 180 && n <= 420 ? n : 250;
  });
  const sidebarWRef = useRef(sidebarW);
  sidebarWRef.current = sidebarW;

  const startResize = useCallback((e: React.PointerEvent) => {
    e.preventDefault();
    const startX = e.clientX;
    const startW = sidebarWRef.current;
    const move = (ev: PointerEvent) => {
      const w = Math.max(180, Math.min(420, startW + (ev.clientX - startX)));
      setSidebarW(w);
    };
    const up = () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
      localStorage.setItem("sn.sidebarW", String(sidebarWRef.current));
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
  }, []);

  const resetSidebarW = useCallback(() => {
    setSidebarW(250);
    localStorage.setItem("sn.sidebarW", "250");
  }, []);
  // live preview (markdown rendered inline in the editor); off = raw source
  const [live, setLive] = useState(
    () => localStorage.getItem("sn.live") !== "0",
  );
  // UI theme id (see THEMES in themes.ts); "dark" is the default.
  const [theme, setTheme] = useState<string>(() => {
    const t = localStorage.getItem("sn.theme");
    return THEMES.some((x) => x.id === t) ? (t as string) : "dark";
  });
  // Note text size in px (design setting; 12..18, default 14). Scales only
  // the editor content (--note-fs); the UI chrome keeps its base size.
  const [fontSize, setFontSize] = useState<number>(() => {
    const n = parseInt(localStorage.getItem("sn.fontSize") || "", 10);
    return Number.isFinite(n) && n >= 12 && n <= 18 ? n : 14;
  });
  // Note text font family (design setting): "mono" (default) or "sans"
  // (the bundled Montserrat).
  const [noteFont, setNoteFont] = useState<string>(() =>
    localStorage.getItem("sn.noteFont") === "sans" ? "sans" : "mono"
  );
  // Editor line-number gutter (design setting; on by default).
  const [lineNumbers, setLineNumbers] = useState<boolean>(
    () => localStorage.getItem("sn.lineNumbers") !== "0",
  );
  // Autosave delay in seconds (frontend-only setting; default 2s).
  const [autosaveSecs, setAutosaveSecs] = useState(() => {
    const n = parseInt(localStorage.getItem("sn.autosaveSecs") || "", 10);
    return Number.isFinite(n) && n >= 1 ? n : 2;
  });

  const saveTimer = useRef<number | null>(null);
  const docRef = useRef(doc);
  docRef.current = doc;
  const selectedRef = useRef(selected);
  selectedRef.current = selected;
  const notesRef = useRef(notes);
  notesRef.current = notes;
  const foldersRef = useRef(folders);
  foldersRef.current = folders;
  const dirtyRef = useRef(dirty);
  dirtyRef.current = dirty;
  // 0.5.7: the content the editor was last loaded from — the merge base the
  // backend uses when the file changed on disk (a peer sync, an external
  // editor) before the next save. A stale buffer must merge, not clobber.
  const baseRef = useRef("");
  const autosaveMsRef = useRef(autosaveSecs * 1000);
  autosaveMsRef.current = autosaveSecs * 1000;

  // device short id (as stored in the HLC) -> friendly name, for the note
  // rows: the last editor is usually this device or a known peer.
  const deviceNames = useMemo(() => {
    const m = new Map<string, string>();
    const add = (id: string, name: string) => {
      if (id && name) m.set(id.slice(0, 16), name);
    };
    if (open) add(open.device_id, open.device_name);
    for (const p of peers) add(p.device_id, p.name);
    return m;
  }, [open, peers]);

  // note uuid -> number of pending conflicts (the row warning icon)
  const conflictCount = useMemo(() => {
    const m = new Map<string, number>();
    for (const c of conflicts)
      m.set(c.note_uuid, (m.get(c.note_uuid) ?? 0) + 1);
    return m;
  }, [conflicts]);

  // v0.5.3: the pending conflict on the OPEN note, if any. While present the
  // editor is locked (read-only) until it is resolved.
  const selectedConflict = useMemo(
    () =>
      selected
        ? conflicts.find((c) => c.note_uuid === selected) ?? null
        : null,
    [selected, conflicts],
  );

  const addLog = useCallback((line: string) => {
    setLog((l) => [...l.slice(-99), `${ts()}  ${line}`]);
  }, []);

  const refresh = useCallback(async () => {
    try {
      const [n, t, f, p, s, cf] = await Promise.all([
        api.listNotes(),
        api.allTags(),
        api.listFolders(),
        api.p2pSettings(),
        api.serverSyncStatus(),
        api.listConflicts(),
      ]);
      setNotes(n);
      setTags(t);
      setFolders(f);
      setP2p(p);
      setSsOn(s.enabled);
      // older mocks / a failing call yield null: no conflicts then
      setConflicts(cf ?? []);
    } catch (e) {
      addLog(`list read error: ${e}`);
    }
  }, [addLog]);

  // Show the conflict panel for a specific conflict, loading both versions
  // for comparison.
  const showConflict = useCallback((c: Conflict) => {
    setConflictView(c);
    setConflictParts(null);
    void (async () => {
      const [ours, theirs] = await Promise.all([
        api
          .readNote(c.note_uuid)
          .then((n) => n.content)
          .catch(() => "(this version was deleted)"),
        api.conflictContent(c.id).catch(() => "(version unavailable)"),
      ]);
      setConflictParts({ ours, theirs });
    })();
  }, []);

  // Open the conflict panel for a note (the row's warning icon).
  const openConflict = useCallback(
    (uuid: string) => {
      const c = conflicts.find((x) => x.note_uuid === uuid);
      if (!c) return;
      showConflict(c);
    },
    [conflicts, showConflict],
  );

  // v0.5.3: when a conflict FIRST appears (after a sync), open the resolve
  // dialog automatically — the user should not have to hunt for the warning
  // icon. Conflicts already present at launch (or already seen and closed)
  // are not re-shown.
  const knownConflictsRef = useRef<Set<string> | null>(null);
  useEffect(() => {
    const ids = new Set(conflicts.map((c) => c.id));
    const known = knownConflictsRef.current;
    knownConflictsRef.current = ids;
    if (known === null) return; // initial load: record, don't interrupt
    if (conflictView) return; // a dialog is already on screen
    const fresh = conflicts.filter((c) => !known.has(c.id));
    if (fresh.length) showConflict(fresh[fresh.length - 1]); // newest
  }, [conflicts, conflictView, showConflict]);

  const closeConflict = useCallback(() => {
    setConflictView(null);
    setConflictParts(null);
  }, []);

  // Re-read the currently open note after a sync: the remote side may have
  // changed (or deleted) it, and the editor only follows the `doc` prop.
  const refreshOpenNote = useCallback(async () => {
    const uuid = selectedRef.current;
    if (!uuid) return;
    // Local edits still in flight: they save shortly and the follow-up
    // notes-changed (from the push-sync) reloads the merged content.
    if (dirtyRef.current) return;
    try {
      const note = await api.readNote(uuid);
      // Re-check AFTER the await: a keystroke landing while the read was in
      // flight makes the user dirty again — applying the (stale) disk content
      // would clobber the fresh input, and the pending autosave would then
      // persist the clobber. Check + setDoc below are one synchronous block,
      // so no keystroke can interleave.
      if (dirtyRef.current) return;
      if (note.content !== docRef.current) {
        setDoc(note.content);
        baseRef.current = note.content;
        setDirty(false);
      }
    } catch {
      // The note was deleted remotely: verify against a fresh list and
      // close the editor if it is gone.
      if (dirtyRef.current) return; // fresh input in flight: autosave recreates it
      const list = await api.listNotes().catch(() => null);
      if (list && !list.some((x) => x.uuid === uuid)) {
        setSelected(null);
        setDoc("");
        baseRef.current = "";
      }
    }
  }, []);

  const doResolveConflict = useCallback(
    async (keepTheirs: boolean) => {
      const c = conflictView;
      if (!c) return;
      try {
        await api.resolveConflict(c.id, keepTheirs);
        addLog(
          `conflict ${c.note_path}: kept ${keepTheirs ? `"${c.peer_name}"` : "this device's"} version`,
        );
        closeConflict();
        await refresh();
        // the kept version (esp. "keep theirs") replaces the file: reload the
        // open note so the editor shows it and unlocks
        void refreshOpenNote();
      } catch (e) {
        setError(String(e));
      }
    },
    [conflictView, addLog, closeConflict, refresh, refreshOpenNote],
  );

  // 0.5.7: save-conflict resolutions. "Keep my version" is an explicit
  // overwrite (base=null forces the plain replace); the file's previous
  // bytes stay recoverable from the local snapshot (P1-5). "Keep the
  // on-disk version" adopts the file: the unsaved editor edits are dropped.
  const confirmSaveConflictMine = useCallback(async () => {
    const sc = saveConflict;
    if (!sc) return;
    setSaveConflict(null);
    try {
      const res = await api.saveNote(sc.path, sc.mine, null);
      if (res.t === "merged") {
        setDoc(res.content);
        baseRef.current = res.content;
      } else {
        setDoc(sc.mine);
        baseRef.current = sc.mine;
      }
      setDirty(false);
      addLog(`kept the editor version: ${sc.path}`);
      void refresh();
    } catch (e) {
      setError(String(e));
    }
  }, [saveConflict, addLog, refresh]);

  const confirmSaveConflictDisk = useCallback(() => {
    const sc = saveConflict;
    if (!sc) return;
    setSaveConflict(null);
    setDoc(sc.disk);
    baseRef.current = sc.disk;
    setDirty(false);
    addLog(`kept the on-disk version: ${sc.path}`);
    void refresh();
  }, [saveConflict, addLog, refresh]);

  // Encrypted notes can't show their (ciphertext) content in the conflict
  // panel, so it offers keep-mine / keep-theirs only.
  const conflictEncrypted = useMemo(
    () =>
      conflictView
        ? notes.some((n) => n.uuid === conflictView.note_uuid && n.encrypted)
        : false,
    [conflictView, notes],
  );

  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        let res = await api.vaultStatus();
        // A vault change picked in the settings is applied at launch
        // (in place of the last used path); otherwise the last vault
        // opens automatically — the welcome screen is first-launch only.
        const pending = localStorage.getItem("sn.pendingVaultPath");
        if (!res) {
          const last = pending || savedVaultPath();
          if (last) {
            res = await api.openVault(last);
            if (pending) {
              localStorage.setItem("sn.vaultPath", pending);
              localStorage.removeItem("sn.pendingVaultPath");
              setPendingVault(null);
            }
          }
        }
        if (cancelled || !res) return;
        // a fresh vault: no previously-unlocked notes survive (Rust drops
        // its held keys too, in do_open_vault)
        unlockedRef.current.clear();
        setOpen(res);
        setNotes(res.notes);
        setPeers(res.peers);
        setFolders(res.folders);
        setVaultRoot(res.path);
        setMediaPort(res.media_port);
        // signal a mass file disappearance (no tombstones created)
        setMassDisappeared(res.mass_disappeared ?? 0);
        // arm the restore of the last-open note (consumed by the [notes]
        // effect once this vault's list has landed; restoreRef is declared
        // further down, the closure runs after mount)
        restoreRef.current = lastNoteAtLoad;
        // populate the sync footer (p2p settings + relay state)
        if (!cancelled) {
          void refresh();
          void refreshAssetReportRef.current();
        }
      } catch {
        // not in a Tauri context (plain browser), or the saved/pending
        // path no longer opens — stay on the welcome screen
        if (!cancelled) {
          const p = localStorage.getItem("sn.pendingVaultPath");
          if (p) setPathInput(p);
        }
      }
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  // Persist the open note across launches: the next vault-open re-selects it.
  // Deselecting (closing the note) clears the key — a user who closed the note
  // before quitting gets an empty editor, as asked. The mount run erases the
  // stored uuid, but restoration reads the `lastNoteAtLoad` snapshot instead.
  useEffect(() => {
    if (selected) localStorage.setItem("sn.lastNote", selected);
    else localStorage.removeItem("sn.lastNote");
  }, [selected]);

  useEffect(() => {
    const un1 = listen<PeerInfo[]>("peers-updated", (e) => setPeers(e.payload));
    const un2 = listen("notes-changed", () => {
      void refresh();
      void refreshOpenNote();
    });
    return () => {
      void un1.then((f) => f());
      void un2.then((f) => f());
    };
  }, [refresh, refreshOpenNote]);

  // Linux: if the backend just restarted a crashed renderer, this fresh
  // page should say so. The backend remembers the last restart's moment.
  useEffect(() => {
    let cancelled = false;
    const hideLater = window.setTimeout(
      () => !cancelled && setWebviewBanner(null),
      15000
    );
    void (async () => {
      try {
        const s = await api.webviewStatus();
        if (cancelled) return;
        if (s.gave_up) {
          setWebviewBanner(
            "The display keeps crashing and could not be restarted — restart the app. Your notes are safe."
          );
        } else if (s.last_reloaded_ms > 0 && s.last_reloaded_ms < 60000) {
          setWebviewBanner(
            "The display crashed and was restarted automatically — your notes are safe."
          );
        }
      } catch {
        // not in a Tauri context; ignore
      }
    })();
    return () => {
      cancelled = true;
      window.clearTimeout(hideLater);
    };
  }, []);

  // Apply the persisted advanced settings to the backend early, so the first
  // P2P start (on vault open) already uses the saved port / interval.
  useEffect(() => {
    const applyStored = async () => {
      try {
        const a = parseInt(localStorage.getItem("sn.autosyncSecs") || "", 10);
        if (a > 0) await api.setAutosyncSecs(a);
        const p = parseInt(localStorage.getItem("sn.p2pPort") || "", 10);
        if (p > 0) await api.setP2pPortSetting(p);
        // media download is on unless the user disabled it
        await api.setDownloadMedia(
          localStorage.getItem("sn.downloadMedia") !== "0"
        );
        // background sync (Android foreground service) is on unless disabled
        await api.setBgSync(localStorage.getItem("sn.bgSync") !== "0");
        // relay server: re-enable the stored room (backend state is
        // in-memory, so nothing persists across app restarts)
        const ss = JSON.parse(
          localStorage.getItem("sn.serverSync") || "null"
        ) as { enabled: boolean; host: string; port: number; room: string; secret: string } | null;
        if (ss && ss.enabled && ss.host && ss.room && ss.secret) {
          await api.setServerSync(true, ss.host, ss.port, ss.room, ss.secret);
        }
      } catch {
        // not in a Tauri context; ignore
      }
    };
    void applyStored();
  }, []);

 useEffect(() => {
    localStorage.setItem("sn.showNet", showNet ? "1" : "0");
    localStorage.setItem("sn.live", live ? "1" : "0");
  }, [showNet, live]);

  useEffect(() => {
    localStorage.setItem("sn.showSidebar", showSidebar ? "1" : "0");
  }, [showSidebar]);

  // Returning to the foreground (Android): the multicast socket dies while
  // backgrounded, so rebuild the mDNS daemon right away instead of waiting
  // for the 60s tick — and sync immediately with the last known peers (the
  // in-memory cache survives a background freeze; mDNS re-discovery may lag).
  useEffect(() => {
    let last = 0;
    const onVisible = () => {
      if (document.visibilityState !== "visible") return;
      const now = Date.now();
      if (now - last < 5000) return; // ignore rapid hide/show churn
      last = now;
      void api.mdnsRefresh();
      void api.syncAll().catch(() => {}); // no vault / no peers: ignore
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => document.removeEventListener("visibilitychange", onVisible);
  }, []);

  useEffect(() => {
    localStorage.setItem("sn.theme", theme);
    document.documentElement.dataset.theme = theme;
  }, [theme]);

  // Note text size: only the editor content scales from --note-fs
  // (styles.css); the UI chrome keeps its base --ui-fs.
  useEffect(() => {
    localStorage.setItem("sn.fontSize", String(fontSize));
    document.documentElement.style.setProperty("--note-fs", `${fontSize}px`);
  }, [fontSize]);

  useEffect(() => {
    localStorage.setItem("sn.noteFont", noteFont);
    document.documentElement.dataset.noteFont = noteFont;
  }, [noteFont]);

  useEffect(() => {
    localStorage.setItem("sn.lineNumbers", lineNumbers ? "1" : "0");
  }, [lineNumbers]);

  // Edge swipes (touch): from the screen's left edge, swipe RIGHT to open
  // the notes list; from within the open list, swipe LEFT to close it.
  // A long-press note drag renders a .drag-ghost — while it exists the
  // close-swipe is ignored so a drag never collapses the panel.
  const showSidebarRef = useRef(showSidebar);
  showSidebarRef.current = showSidebar;
  useEffect(() => {
    let start: {
      x: number;
      y: number;
      inSidebar: boolean;
      inText: boolean;
      onNoteRow: boolean;
    } | null = null;
    const onStart = (e: TouchEvent) => {
      const t = e.touches[0];
      if (!t) return;
      const el = e.target as Element | null;
      start = {
        x: t.clientX,
        y: t.clientY,
        inSidebar: !!el?.closest?.(".sidebar"),
        // a horizontal drag starting here moves the caret / scrolls the
        // overlay — never treat it as a navigation swipe. The EDITOR is
        // deliberately NOT excluded: with wrapped lines and no horizontal
        // scroll a horizontal swipe there does nothing, and excluding it
        // would make the list un-openable while a note is open (the editor
        // then covers the whole screen).
        inText: !!el?.closest?.("input, textarea, .panel"),
        // note rows have their own right-to-left swipe (rename/delete
        // actions) — a left swipe starting on a row must not close the
        // list; close it from a folder row, the header or empty space
        onNoteRow: !!el?.closest?.(".tree-li-note"),
      };
    };
    const onEnd = (e: TouchEvent) => {
      const s = start;
      start = null;
      const t = e.changedTouches[0];
      if (!s || !t) return;
      const dx = t.clientX - s.x;
      const dy = t.clientY - s.y;
      if (Math.abs(dx) < 60 || Math.abs(dx) <= 1.5 * Math.abs(dy)) return;
      const isMobile = window.matchMedia("(max-width: 700px)").matches;
      if (
        dx < 0 &&
        s.inSidebar &&
        !s.onNoteRow &&
        showSidebarRef.current &&
        !document.querySelector(".drag-ghost")
      ) {
        setShowSidebar(false);
      } else if (dx > 0 && !showSidebarRef.current) {
        // open: desktop — from the left 24px edge (the rail is right
        // there); mobile — from anywhere on the screen (the rail is
        // hidden), except inside text inputs, the editor or the settings
        // panel, where a horizontal drag has its own meaning
        if (isMobile ? !s.inText : s.x <= 24) {
          setShowSidebar(true);
        }
      }
    };
    window.addEventListener("touchstart", onStart, { passive: true });
    window.addEventListener("touchend", onEnd, { passive: true });
    return () => {
      window.removeEventListener("touchstart", onStart);
      window.removeEventListener("touchend", onEnd);
    };
  }, []);

  // Errors raised by the live preview's media widgets (the "Download…"
  // menu reports copy failures through this event — the widget layer has
  // no access to the error state).
  useEffect(() => {
    const onErr = (e: Event) => {
      const d = (e as CustomEvent).detail;
      setError(typeof d === "string" && d ? d : "something went wrong");
    };
    window.addEventListener("sn-error", onErr);
    return () => window.removeEventListener("sn-error", onErr);
  }, []);

  // First launch: fill the vault path with a platform-appropriate default
  // (desktop: ~/Documents/SpiderNotes; mobile: the app's internal storage).
  useEffect(() => {
    if (!savedVaultPath()) {
      api
        .defaultVaultPath()
        .then(setPathInput)
        .catch(() => setPathInput("~/Documents/SpiderNotes"));
    }
  }, []);

  useEffect(() => {
    const q = query.trim();
    if (!q) {
      setSearchResults(null);
      return;
    }
    let cancelled = false;
    const t = window.setTimeout(async () => {
      try {
        const r = await api.searchNotes(q);
        if (!cancelled) setSearchResults(r);
      } catch {
        if (!cancelled) setSearchResults([]);
      }
    }, 250);
    return () => {
      cancelled = true;
      window.clearTimeout(t);
    };
  }, [query]);

  useEffect(() => {
    if (!open) {
      setTagNotes(null);
      return;
    }
    if (!activeTag) {
      setTagNotes(null);
      return;
    }
    let cancelled = false;
    api
      .notesWithTag(activeTag)
      .then((r) => {
        if (!cancelled) setTagNotes(r);
      })
      .catch(() => {
        if (!cancelled) setTagNotes([]);
      });
    return () => {
      cancelled = true;
    };
  }, [open, activeTag]);

  useEffect(() => {
    if (!selected) {
      setBacklinks([]);
      return;
    }
    let cancelled = false;
    api
      .backlinks(selected)
      .then((r) => {
        if (!cancelled) setBacklinks(r);
      })
      .catch(() => {
        if (!cancelled) setBacklinks([]);
      });
    return () => {
      cancelled = true;
    };
  }, [selected]);

  // Load a note into the editor. For an ENCRYPTED note the Rust side returns
  // the plaintext only while it is unlocked; a locked one must go through
  // the password dialog (selectNote routes it there) before this is called.
  const loadNoteContent = useCallback(async (uuid: string) => {
    try {
      const note = await api.readNote(uuid);
      setSelected(uuid);
      setDoc(note.content);
      baseRef.current = note.content;
      setDirty(false);
      setError("");
    } catch (e) {
      setError(String(e));
    }
  }, []);

  // Drop the held key of the note currently open (encrypted only) so its
  // plaintext does not linger in memory once the user moves on.
  const lockSelectedIfEncrypted = useCallback(() => {
    const cur = selectedRef.current;
    if (!cur) return;
    const n = notesRef.current.find((x) => x.uuid === cur);
    if (n?.encrypted && unlockedRef.current.has(cur)) {
      unlockedRef.current.delete(cur);
      void api.lockNote(cur).catch(() => {});
    }
  }, []);

  // Actual move / delete (no gate, no confirm): the entry points below and
  // confirmUnlock both funnel here after any password has been collected.
  const performMove = useCallback(
    async (uuid: string, destDir: string | null) => {
      const n = notesRef.current.find((x) => x.uuid === uuid);
      if (!n) return;
      const base = n.path.split("/").pop() ?? n.path;
      const newDir = destDir ?? "";
      const curDir = n.path.slice(0, n.path.length - base.length).replace(/\/$/, "");
      if (newDir === curDir) return; // dropped where it already is
      const newPath = newDir ? `${newDir}/${base}` : base;
      try {
        await api.renameNote(uuid, newPath);
        addLog(`moved: ${n.path} -> ${newPath}`);
        await refresh();
      } catch (e) {
        setError(String(e));
      }
    },
    [addLog, refresh],
  );

  // Scan for orphan assets (fire-and-forget). Coalesced: a scan in flight
  // is skipped so rapid autosaves don't stack them up.
  const assetScanBusy = useRef(false);
  const refreshAssetReport = useCallback(async () => {
    if (!open || assetScanBusy.current) return;
    assetScanBusy.current = true;
    try {
      setAssetReport(await api.assetReport());
    } catch {
      // the vault may have been closed in the meantime — ignore
    } finally {
      assetScanBusy.current = false;
    }
  }, [open]);
  const refreshAssetReportRef = useRef(refreshAssetReport);
  refreshAssetReportRef.current = refreshAssetReport;

  const performDelete = useCallback(
    async (uuid: string) => {
      const n = notesRef.current.find((x) => x.uuid === uuid);
      if (!n) return;
      try {
        await api.deleteNote(uuid);
        if (selectedRef.current === uuid) {
          setSelected(null);
          setDoc("");
        }
        addLog(`deleted: ${n.path}`);
        await refresh();
      } catch (e) {
        setError(String(e));
      }
    },
    [addLog, refresh],
  );

  const performDeleteFolder = useCallback(
    async (path: string) => {
      try {
        const deleted = await api.deleteFolder(path);
        addLog(`folder deleted: ${path} (${deleted.length} notes)`);
        // close the editor if the open note lived inside
        const sel = selectedRef.current;
        if (sel && deleted.some((d) => d.uuid === sel)) {
          setSelected(null);
          setDoc("");
        }
        await refresh();
      } catch (e) {
        setError(String(e));
      }
    },
    [addLog, refresh],
  );

  // The in-app "really delete?" dialog (note or folder) was answered.
  const confirmDel = useCallback(() => {
    const dc = delConfirm;
    if (!dc) return;
    setDelConfirm(null);
    if (dc.kind === "note") {
      // the note (if encrypted) was unlocked to allow this and is about to be
      // deleted: drop it from the session set (Rust drops the key in delete_note)
      unlockedRef.current.delete(dc.id);
      void performDelete(dc.id);
    } else {
      void performDeleteFolder(dc.id);
    }
  }, [delConfirm, performDelete, performDeleteFolder]);

  const cancelDel = useCallback(() => {
    const dc = delConfirm;
    if (!dc) return;
    setDelConfirm(null);
    if (dc.kind === "note") {
      // canceled: if we unlocked the note to reach the dialog, lock it again
      // (a no-op for a plain note) so the key does not linger
      void api.lockNote(dc.id).catch(() => {});
      unlockedRef.current.delete(dc.id);
    }
  }, [delConfirm]);

  // Immediate (non-debounced) save of the open document. Runs from the
  // autosave timer, from the hide/exit hooks, from closing the open note and
  // from every note switch, so pending keystrokes are never lost. Returns
  // what happened — the switch paths gate on it (0.7.3 audit): "saved"/
  // "merged"/"clean" allow moving on; "pending" (edits landed while the
  // flush was in flight), "conflict" and "error" keep the user (and the
  // buffer) on the note.
  const flushSave = useCallback(
    async (): Promise<"clean" | "saved" | "merged" | "pending" | "conflict" | "error"> => {
    if (saveTimer.current) {
      window.clearTimeout(saveTimer.current);
      saveTimer.current = null;
    }
    const uuid = selectedRef.current;
    if (!uuid) return "clean";
    if (!dirtyRef.current) return "clean";
    const n = notesRef.current.find((x) => x.uuid === uuid);
    if (!n) return "clean";
    // Snapshot the exact bytes being sent. The result must be applied to
    // THESE — never to whatever the editor holds when the save resolves:
    // keystrokes landing mid-flight used to re-base the merge base on the
    // NEWER buffer, so the next save sent a base that was ahead of the disk
    // and conflicted with it for no reason (the phantom "this device vs
    // disk" dialog on a single-device vault), while the mid-flight keystrokes
    // were silently dropped by the unconditional setDirty(false) below.
    const doc = docRef.current;
    const base = baseRef.current;
    try {
      const res = await api.saveNote(n.path, doc, base);
      if (res.t === "conflict") {
        // The note changed on disk (a peer sync, an external editor) and the
        // changes overlap: nothing was written — ask the user which version
        // to keep instead of letting the stale buffer clobber it. `mine` is
        // the LIVE buffer: edits may have landed while this save was flying.
        setSaveConflict({ path: n.path, disk: res.disk, mine: docRef.current });
        addLog(`save conflict on ${n.path}: choose which version to keep`);
        return "conflict";
      }
      if (selectedRef.current !== uuid) {
        // The editor moved to another note while this save was in flight:
        // the disk holds this snapshot; the newer buffer belongs to the
        // other note's own flush. Nothing to adopt here.
        return res.t === "merged" ? "merged" : "saved";
      }
      if (docRef.current !== doc) {
        // The user typed while the save was in flight. The disk now holds
        // `doc` (or its merge): re-base on the SNAPSHOT — not on the newer
        // buffer, that is the phantom-conflict fix — and keep the newer text
        // dirty; those keystrokes already re-armed the autosave timer, so
        // the next flush saves them against what the disk actually holds.
        // "pending" tells the switch paths to stay put until then.
        baseRef.current = doc;
        addLog(
          res.t === "merged"
            ? `saved (merged with the newer version): ${n.path}`
            : `saved: ${n.path}`,
        );
        void refresh();
        return "pending";
      }
      if (res.t === "merged") {
        // A sync brought newer lines in while the user was typing: the save
        // was merged against the loaded base — switch the editor to the
        // merged result so the buffer and the file agree.
        setDoc(res.content);
        baseRef.current = res.content;
        addLog(`saved (merged with the newer version): ${n.path}`);
      } else {
        baseRef.current = doc;
        addLog(`saved: ${n.path}`);
      }
      setDirty(false);
      void refresh();
      // a saved note may have gained/lost asset references — rescan
      void refreshAssetReport();
      return res.t === "merged" ? "merged" : "saved";
    } catch (e) {
      setError(String(e));
      addLog(`save failed: ${n.path}`);
      return "error";
    }
    },
    [addLog, refresh, refreshAssetReport],
  );

  const selectNote = useCallback(
    async (uuid: string) => {
      // Moving on — switch, wikilink jump, close — must never drop the open
      // note's pending edits (0.7.3 audit): flush FIRST and only move on once
      // the save landed. "pending" means edits landed while the flush was in
      // flight — the re-armed autosave saves them shortly; repeat the click
      // once the status bar settles. A conflict or a save error keeps the
      // user on the note: the dialog / error strip is on screen and the
      // buffer stays for a retry.
      const st = await flushSave();
      if (st === "pending" || st === "conflict" || st === "error") return;
      if (uuid === selectedRef.current) {
        // tapping the open note again closes it (deselect). The notes list
        // stays open — the user is mid-browse and may open another note.
        // The held key is dropped AFTER the save: an encrypted note's save
        // needs the key until its bytes are on disk, and lock_note is a sync
        // command that would otherwise win the race and fail the save.
        lockSelectedIfEncrypted();
        setSelected(null);
        setDoc("");
        setDirty(false);
        return;
      }
      const n = notesRef.current.find((x) => x.uuid === uuid);
      if (!n) return;
      if (n.encrypted && !unlockedRef.current.has(uuid)) {
        // ask for the password first, then open (confirmUnlock continues) —
        // the flush above already saved the note we leave. The dialog is
        // modal and focuses its own input, so the buffer cannot gain edits
        // while it is up.
        setUnlockPass("");
        setUnlockState({ uuid, action: "open" });
        return;
      }
      lockSelectedIfEncrypted();
      await loadNoteContent(uuid);
    },
    [
      loadNoteContent,
      lockSelectedIfEncrypted,
      flushSave,
    ],
  );

  // selectNote's identity churns with its deps (flushSave -> refreshAssetReport
  // depend on `open`), so the restore effect below reaches it through a ref:
  // the ref object is stable and the effect cannot re-fire on the churn.
  const selectNoteRef = useRef(selectNote);
  selectNoteRef.current = selectNote;

  // Re-open the note that was open at the last quit (sn.lastNote). This has
  // to wait for the notes list: selectNote looks the uuid up in `notesRef`,
  // which is only filled by the render that `setNotes` schedules — calling it
  // right after setNotes (as the vault-open paths would) always finds an
  // empty list. The open paths ARM the restore (restoreRef) and the effect
  // consumes it on the first list that follows, once per vault open — a later
  // refresh re-delivering the list cannot re-trigger it (and a device rename,
  // which swaps the `open` object, never arms anything). A uuid no longer in
  // the list (deleted, or from a different vault) is skipped — the editor
  // stays empty, which is also what the user gets after closing the note
  // before quitting.
  const restoreRef = useRef<string | null>(null);
  useEffect(() => {
    const last = restoreRef.current;
    if (!last || !notes.length) return;
    restoreRef.current = null;
    if (notes.some((x) => x.uuid === last)) void selectNoteRef.current(last);
  }, [notes]);

  // The unlock dialog submitted: verify the password, then do the pending
  // action (open the note, or finish the move/delete that triggered it).
  const confirmUnlock = useCallback(async () => {
    const st = unlockState;
    if (!st) return;
    try {
      await api.unlockNote(st.uuid, unlockPass);
      unlockedRef.current.add(st.uuid);
      setUnlockState(null);
      setUnlockPass("");
      // the note's references are readable now — the orphan set shrinks
      void refreshAssetReport();
      if (st.action === "open") {
        lockSelectedIfEncrypted();
        await loadNoteContent(st.uuid);
      } else if (st.action === "move") {
        void performMove(st.uuid, st.moveDir ?? null);
      } else {
        // delete: the confirmation comes AFTER the password, as an in-app
        // dialog (window.confirm is unreliable in the webview). The note
        // stays unlocked while the dialog is open; confirmDel/cancelDel
        // decide the outcome.
        const n = notesRef.current.find((x) => x.uuid === st.uuid);
        if (n) {
          setDelConfirm({ kind: "note", id: st.uuid, label: n.path });
        } else {
          // the note vanished meanwhile: drop the key we just derived
          void api.lockNote(st.uuid).catch(() => {});
          unlockedRef.current.delete(st.uuid);
        }
      }
    } catch (e) {
      setError(String(e)); // wrong password (or unreadable note)
    }
  }, [
    unlockState,
    unlockPass,
    loadNoteContent,
    lockSelectedIfEncrypted,
    performMove,
    refreshAssetReport,
  ]);

  // "Clean up unused assets" dialog: delete exactly the listed orphans.
  const confirmClean = useCallback(async () => {
    const r = assetReport;
    if (!r || !r.orphans.length) return;
    try {
      const freed = await api.deleteAssets(r.orphans);
      setCleanOpen(false);
      addLog(
        `assets cleaned: ${r.orphans.length} file${r.orphans.length > 1 ? "s" : ""} (${formatBytes(freed)} freed)`,
      );
      await refreshAssetReport();
    } catch (e) {
      setError(String(e));
    }
  }, [assetReport, addLog, refreshAssetReport]);


  const scheduleSave = useCallback(() => {
    if (saveTimer.current) window.clearTimeout(saveTimer.current);
    saveTimer.current = window.setTimeout(() => {
      void flushSave();
    }, autosaveMsRef.current);
  }, [flushSave]);

  const onDoc = useCallback(
    (s: string) => {
      setDoc(s);
      setDirty(true);
      scheduleSave();
    },
    [scheduleSave],
  );

  // Flush pending edits when the page goes away: app backgrounded (Android
  // freezes the webview — the autosave timer never fires in the meantime),
  // tab hidden, or the window closing.
  useEffect(() => {
    const onHide = () => {
      if (document.visibilityState === "hidden") void flushSave();
    };
    const onPageHide = () => {
      void flushSave();
    };
    document.addEventListener("visibilitychange", onHide);
    window.addEventListener("pagehide", onPageHide);
    return () => {
      document.removeEventListener("visibilitychange", onHide);
      window.removeEventListener("pagehide", onPageHide);
    };
  }, [flushSave]);

  // Window close is intercepted on the Rust side (the CloseRequested window
  // event handler in lib.rs): the close is prevented, "sn-before-close" is
  // emitted, and the window is force-destroyed after a timeout if we never
  // confirm. Flush here, then confirm with force_close so the last
  // keystrokes always land on disk.
  useEffect(() => {
    let un: (() => void) | undefined;
    void listen("sn-before-close", () => {
      void (async () => {
        await flushSave();
        await api.forceClose().catch(() => {});
      })();
    }).then((u) => {
      un = u;
    });
    return () => {
      void un?.();
    };
  }, [flushSave]);

  const openWikiTarget = useCallback(
    (target: string) => {
      const clean = target.split("#")[0].trim().toLowerCase();
      if (!clean) return;
      const byPath = notesRef.current.find(
        (x) => x.path.toLowerCase() === clean,
      );
      const byPathMd = notesRef.current.find(
        (x) => x.path.toLowerCase() === `${clean}.md`,
      );
      const base = clean.split("/").pop() ?? clean;
      const byBase = notesRef.current.filter(
        (x) => (x.path.split("/").pop() ?? "").toLowerCase() === base,
      );
      const byBaseMd = notesRef.current.filter(
        (x) => (x.path.split("/").pop() ?? "").toLowerCase() === `${base}.md`,
      );
      const n =
        byPath ??
        byPathMd ??
        (byBase.length === 1 ? byBase[0] : null) ??
        (byBaseMd.length === 1 ? byBaseMd[0] : null);
      if (n) void selectNote(n.uuid);
      else addLog(`wikilink: note not found: ${target}`);
    },
    [selectNote, addLog],
  );

  const openTag = useCallback(
    (tag: string) => {
      setActiveTag(tag);
      setQuery("");
    },
    [],
  );

  const openVault = useCallback(async () => {
    setBusy(true);
    setError("");
    try {
      const res = await api.openVault(pathInput);
      localStorage.setItem("sn.vaultPath", pathInput);
      localStorage.removeItem("sn.pendingVaultPath");
      setPendingVault(null);
      // a fresh vault: no previously-unlocked notes survive
      unlockedRef.current.clear();
      setOpen(res);
      setNotes(res.notes);
      setPeers(res.peers);
      setFolders(res.folders);
      setVaultRoot(res.path);
      setMediaPort(res.media_port);
      setMassDisappeared(res.mass_disappeared ?? 0);
      // arm the restore of the last-open note (see the [notes] effect)
      restoreRef.current = lastNoteAtLoad;
      // populate the sync footer (p2p settings + relay state)
      void refresh();
      void refreshAssetReport();
      addLog(
        `vault opened: ${res.path} (P2P port ${res.p2p_port}, device ${res.device_name})`,
      );
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }, [pathInput, addLog, refreshAssetReport, lastNoteAtLoad]);

  // the user confirmed the mass file disappearance — tombstone the
  // missing notes (the deletion now propagates to the peers)
  const confirmMassDisappearance = useCallback(async () => {
    const n = massDisappeared;
    if (!window.confirm(`Delete ${n} notes? Their files are missing and no copy is left on this device. This deletes them on all synced devices.`)) {
      return;
    }
    setBusy(true);
    try {
      const ns = await api.confirmMissingNotes();
      setNotes(ns);
      setMassDisappeared(0);
      addLog(`confirmed mass disappearance: ${n} notes deleted`);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }, [massDisappeared, addLog]);

  // native folder picker -> fills the welcome screen's path field
  const pickVault = useCallback(async () => {
    try {
      const d = await api.pickDirectory();
      if (d) {
        setPathInput(d);
        setError("");
      }
    } catch (e) {
      setError(String(e));
    }
  }, []);

  // native folder picker -> queues a new vault for the NEXT launch
  const changeVault = useCallback(async () => {
    try {
      const d = await api.pickDirectory();
      if (!d) return;
      localStorage.setItem("sn.pendingVaultPath", d);
      setPendingVault(d);
      addLog(`vault change queued: ${d} (applies on next launch)`);
    } catch (e) {
      setError(String(e));
    }
  }, [addLog]);

  // Create a note from the new-note dialog. Plain notes go through the normal
  // save path; encrypted notes derive their key from the password (verified
  // in Rust) and are created already unlocked so the editor shows plaintext.
  const confirmCreate = useCallback(async () => {
    const name = createName.trim();
    if (!name) return;
    const path = name.endsWith(".md") ? name : `${name}.md`;
    // mirror the Create button's disabled condition — Enter in a field calls
    // this directly and would otherwise bypass it (e.g. an EMPTY password,
    // where the two fields "match" and a note is created with none)
    if (createEncrypt && createPass.length < 1) {
      setError("Enter a password");
      return;
    }
    if (createEncrypt && createPass !== createPass2) {
      setError("Passwords do not match");
      return;
    }
    try {
      if (createEncrypt) {
        // the note is created already unlocked (Rust holds its key)
        const created = await api.createEncryptedNote(path, createPass);
        unlockedRef.current.add(created.uuid);
      } else {
        await api.saveNote(path, `# ${path.replace(/\.md$/, "")}\n`);
      }
      setCreateOpen(false);
      setCreateName("");
      setCreateEncrypt(false);
      setCreatePass("");
      setCreatePass2("");
      await refresh();
      const n = notesRef.current.find((x) => x.path === path);
      if (n) void selectNote(n.uuid);
    } catch (e) {
      setError(String(e));
    }
  }, [createName, createEncrypt, createPass, createPass2, refresh, selectNote]);

   // opens the rename dialog (the name field is prefilled with the note's
  // basename; the folder stays where it is — moving is the "Move to…" item)
  const doRenameNote = useCallback((uuid: string) => {
    const n = notesRef.current.find((x) => x.uuid === uuid);
    if (!n) return;
    setRenameName(n.path.replace(/\.md$/, "").split("/").pop() || n.path);
    setRenamingUuid(uuid);
  }, []);

  const confirmRename = useCallback(async () => {
    const uuid = renamingUuid;
    if (!uuid) return;
    const n = notesRef.current.find((x) => x.uuid === uuid);
    const name = renameName.trim().replace(/\.md$/, "");
    setRenamingUuid(null);
    if (!n || !name) return;
    const base = n.path.split("/").pop() || n.path;
    if (name + ".md" === base) return;
    const parent = n.path.includes("/")
      ? n.path.slice(0, n.path.lastIndexOf("/") + 1)
      : "";
    const newPath = parent + name + ".md";
    try {
      await api.renameNote(uuid, newPath, name);
      addLog(`renamed: ${n.path} -> ${newPath}`);
      await refresh();
    } catch (e) {
      setError(String(e));
    }
  }, [renamingUuid, renameName, addLog, refresh]);

  const doCreateFolder = useCallback(
    async (parentDir: string) => {
      const name = window.prompt(
        parentDir ? `New folder in ${parentDir}:` : "New folder:",
      );
      if (!name || !name.trim()) return;
      const clean = name.trim();
      if (clean.includes("/") || clean.includes("\\") || clean === "..") {
        setError("Folder names cannot contain / or \\");
        return;
      }
      const path = parentDir ? `${parentDir}/${clean}` : clean;
      try {
        const created = await api.createFolder(path);
        addLog(`folder created: ${created}`);
        await refresh();
      } catch (e) {
        setError(String(e));
      }
    },
    [addLog, refresh],
  );

  const doRenameFolder = useCallback(
    async (path: string) => {
      const np = window.prompt("New folder path:", path);
      if (!np || np.trim() === path) return;
      try {
        const n = await api.renameFolder(path, np.trim());
        addLog(`folder renamed: ${path} -> ${np.trim()} (${n} notes)`);
        await refresh();
      } catch (e) {
        setError(String(e));
      }
    },
    [addLog, refresh],
  );

  const doDeleteFolder = useCallback(
    async (path: string) => {
      const count = notesRef.current.filter((n) =>
        n.path.startsWith(`${path}/`),
      ).length;
      // in-app confirm (window.confirm is unreliable in the webview)
      setDelConfirm({ kind: "folder", id: path, label: path, noteCount: count });
    },
    [],
  );

  const doMoveFolder = useCallback(
    async (oldPath: string, destDir: string) => {
      const base = oldPath.split("/").pop() ?? oldPath;
      const newPath = destDir ? `${destDir}/${base}` : base;
      if (newPath === oldPath) return; // dropped where it already is
      try {
        const n = await api.renameFolder(oldPath, newPath);
        addLog(`folder moved: ${oldPath} -> ${newPath} (${n} notes)`);
        await refresh();
      } catch (e) {
        setError(String(e));
      }
    },
    [addLog, refresh],
  );

  const doMoveNote = useCallback(
    async (uuid: string, destDir: string | null) => {
      const n = notesRef.current.find((x) => x.uuid === uuid);
      if (!n) return;
      const base = n.path.split("/").pop() ?? n.path;
      const newDir = destDir ?? "";
      const curDir = n.path.slice(0, n.path.length - base.length).replace(/\/$/, "");
      if (newDir === curDir) return; // dropped where it already is
      // encrypted notes: collect the password first, then move
      if (n.encrypted && !unlockedRef.current.has(uuid)) {
        setUnlockPass("");
        setUnlockState({ uuid, action: "move", moveDir: destDir });
        return;
      }
      void performMove(uuid, destDir);
    },
    [performMove],
  );

  const doDeleteNoteByUuid = useCallback(
    async (uuid: string) => {
      const n = notesRef.current.find((x) => x.uuid === uuid);
      if (!n) return;
      // Encrypted and locked: ask for the password FIRST, the "really
      // delete?" confirmation comes after the unlock (confirmUnlock) —
      // the reverse order confused users.
      if (n.encrypted && !unlockedRef.current.has(uuid)) {
        setUnlockPass("");
        setUnlockState({ uuid, action: "delete" });
        return;
      }
      // already unlocked (or not encrypted): straight to the in-app confirm
      setDelConfirm({ kind: "note", id: uuid, label: n.path });
    },
    [],
  );

  const doRestoreNote = useCallback(
    async (uuid: string) => {
      const n = notesRef.current.find((x) => x.uuid === uuid);
      if (!n) return;
      try {
        const restored = await api.restorePreviousVersion(uuid);
        if (!restored) {
          addLog(`restore ${n.path}: no previous version to restore`);
          return;
        }
        addLog(`restored previous version: ${n.path}`);
        await refresh();
        if (selectedRef.current === uuid) {
          await refreshOpenNote();
        }
      } catch (e) {
        setError(String(e));
      }
    },
    [addLog, refresh, refreshOpenNote],
  );

  const doSync = useCallback(
    async (peer: PeerInfo) => {
      setBusy(true);
      try {
        const r = await api.syncWith(peer);
        addLog(
          `P2P ${r.peer_name}: sent ${r.sent}, applied ${r.applied}, skipped ${r.skipped}${r.assets ? `, media ${r.assets}` : ""}`,
        );
      } catch (e) {
        addLog(`P2P ${peer.name}: ${e}`);
      } finally {
        setBusy(false);
      }
    },
    [addLog],
  );

  const doSyncAll = useCallback(async () => {
    setBusy(true);
    try {
      const rs = await api.syncAll();
      if (!rs.length) {
        // Empty report means either no peers at all or peers found but none
        // trusted (untrusted peers are skipped). Point at the real cause.
       addLog(
           peers.length
            ? 'sync: peers found, but none is trusted — press "Trust"'
            : "sync: no peers found (mDNS)",
        );
      }
      for (const r of rs) {
        addLog(
          `P2P ${r.peer_name}: sent ${r.sent}, applied ${r.applied}, skipped ${r.skipped}${r.assets ? `, media ${r.assets}` : ""}`,
        );
      }
    } catch (e) {
      addLog(`sync: ${e}`);
    } finally {
      setBusy(false);
    }
  }, [addLog, peers]);

 

  if (!open) {
    return (
      <div className="welcome">
        <h1>SpiderNotes</h1>
        <p className="muted">
          Markdown notes with P2P sync across your home network
        </p>
        <div className="welcome-card">
          <label>Vault path:</label>
          <input
            className="inp"
            value={pathInput}
            onChange={(e) => setPathInput(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && openVault()}
          />
          <button disabled={busy} onClick={pickVault}>
            Choose folder…
          </button>
          <button disabled={busy} onClick={openVault}>
            Open / create vault
          </button>
          <p className="muted">
            Empty field — default path (on a phone the vault lives in the
            app's internal storage)
          </p>
          {error && <div className="error">{error}</div>}
        </div>
      </div>
    );
  }

  return (
    <div className="layout">
     <header className="topbar">
        <div className="brand">
          SpiderNotes <span className="muted">· {open.device_name}</span>
        </div>
        <div className="top-actions">
          <span className={dirty ? "status dirty" : "status"}>
            {dirty ? "unsaved" : "saved"}
          </span>
        </div>
      </header>

      {pendingVault && (
        <div
          className="pending-vault"
          title="This vault will be opened on the next launch"
        >
          Vault change: {pendingVault} — applied on next launch
        </div>
      )}

      <div className="body">
        {/* Always mounted: the .open class drives the slide-in/out
            transition (unmounting would kill the closing animation). */}
        <aside
          className={showSidebar ? "sidebar open" : "sidebar"}
          style={{ "--sb-w": `${sidebarW}px` } as React.CSSProperties}
          onContextMenu={(e) => {
            // Notes/folders have their own menus (stopPropagation), inputs
            // keep the native one (copy/paste); anywhere else in the panel
            // opens the root menu (New folder)
            const t = e.target as Element | null;
            if (
              t?.closest("input, select, textarea, .tree-item, .tree-dir, .ctx-menu")
            )
              return;
            e.preventDefault();
            window.dispatchEvent(
              new CustomEvent("sn-root-menu", {
                detail: { x: e.clientX, y: e.clientY },
              })
            );
          }}
        >
          {/* Top row: search + note close + settings gear, in the panel's
              top-right corner (on phones the panel covers the top bar,
              so the gear lives here, not in the header). */}
          <div className="side-top">
            <div className="search">
              <SearchIcon className="search-ico" />
              <input
                className="inp"
                placeholder="Search in text..."
                value={query}
                onChange={(e) => setQuery(e.target.value)}
              />
            </div>
            <button
              className="icon-btn"
              title="Hide notes list"
              onClick={() => setShowSidebar(false)}
            >
              <CloseIcon />
            </button>
            <button
              className={showNet ? "icon-btn active" : "icon-btn"}
              title="Network & log"
              onClick={() => setShowNet((v) => !v)}
            >
              <GearIcon />
            </button>
          </div>
          {tags.length > 0 && (
            <div className="tags">
              {tags.map((t) => (
                <button
                  key={t.tag}
                  className={
                    activeTag === t.tag ? "tag active" : "tag"
                  }
                  onClick={() =>
                    setActiveTag(activeTag === t.tag ? null : t.tag)
                  }
                  title={`${t.count} notes`}
                >
                  #{t.tag} <span className="muted">{t.count}</span>
                </button>
              ))}
            </div>
          )}
          <div className="pad newnote">
            <button
              className="wide newnote-btn"
              title="New note"
              onClick={() => {
                setCreateName("");
                setCreateEncrypt(false);
                setCreatePass("");
                setCreatePass2("");
                setCreateOpen(true);
              }}
            >
              <PlusIcon /> New note
            </button>
          </div>
          <div className="tree-wrap">
            <NotesTree
              notes={
                query.trim()
                  ? searchResults ?? []
                  : activeTag
                    ? tagNotes ?? []
                    : notes
              }
              folders={query.trim() || activeTag ? [] : folders}
              allFolders={folders}
              selected={selected}
              onSelect={selectNote}
              onCreateFolder={doCreateFolder}
              onRenameFolder={doRenameFolder}
              onDeleteFolder={doDeleteFolder}
                onMoveNote={(uuid, dir) => void doMoveNote(uuid, dir)}
                  onDeleteNote={(uuid) => void doDeleteNoteByUuid(uuid)}
                  onRenameNote={doRenameNote}
                  onRestoreNote={(uuid) => void doRestoreNote(uuid)}
                 onMoveFolder={(path, dir) => void doMoveFolder(path, dir)}
                 deviceNames={deviceNames}
                 conflictCount={conflictCount}
                 onConflict={openConflict}
             />
            {(query.trim() || activeTag) && (
              <button
                className="wide"
                onClick={() => {
                  setQuery("");
                  setActiveTag(null);
                }}
              >
                Reset filter
              </button>
            )}
          </div>
 
          {selected && backlinks.length > 0 && (
            <div className="backlinks">
              <h3>Backlinks ({backlinks.length})</h3>
              {backlinks.map((b) => (
                 <button
                   key={b.note.uuid}
                   className="backlink"
                   onClick={() => selectNote(b.note.uuid)}
                   title={b.note.path}
                 >
                   {b.note.path}
                   {b.count > 1 && <span className="muted"> ×{b.count}</span>}
                 </button>
               ))}
             </div>
           )}
           {/* Sync status footer: connection mode + last sync time + manual sync */}
           <div className="sync-foot">
             {ssOn ? (
               <GlobeIcon className="sync-ico" />
             ) : p2p?.p2p_running ? (
               <WifiIcon className="sync-ico" />
             ) : (
               <WifiOffIcon className="sync-ico" />
             )}
             <span
               className="muted sync-text"
               title={
                 ssOn
                   ? "Syncing through the relay server"
                   : p2p?.p2p_running
                     ? "Direct sync on the local network (mDNS)"
                     : "No sync connection"
               }
             >
               {ssOn ? "Sync server" : p2p?.p2p_running ? "Local network" : "Offline"}
               {p2p?.last_sync ? ` · ${formatWhen(p2p.last_sync * 1000)}` : ""}
             </span>
             <button
               className="icon-btn"
               title="Sync with all trusted devices now"
               disabled={busy || !peers.length}
               onClick={() => void doSyncAll()}
             >
               <SyncIcon />
             </button>
           </div>
         </aside>

         {/* Drag the divider to resize the notes list (double-click =
             reset); desktop only, hidden while the panel is closed. */}
         <div
           className="resize-handle"
           title="Drag to resize the notes list"
           onPointerDown={startResize}
           onDoubleClick={resetSidebarW}
         />

        <main className="main">
          {/* Always-visible rail: hides/shows the notes list. Sits next to
              the sidebar and glides to the window's left edge when it is
              hidden. */}
          <button
            className="side-rail"
            title={
              showSidebar
                ? "Hide notes list"
                : "Show notes list"
            }
            onClick={() => setShowSidebar((v) => !v)}
          >
            <MoveHorizontalIcon />
          </button>
          <div className="main-content">
            {webviewBanner && (
              <div className="note-locked-banner">
                <WarnIcon size={14} />
                <span>{webviewBanner}</span>
                <button
                  className="icon-btn"
                  title="Dismiss"
                  onClick={() => setWebviewBanner(null)}
                >
                  Close
                </button>
              </div>
            )}
            {massDisappeared > 0 && (
              <div className="note-locked-banner">
                <WarnIcon size={14} />
                <span>
                  {massDisappeared} note files are missing — this looks like a
                  mass disappearance (folder moved / cloud client), not a
                  deletion. Nothing is deleted on your peers until you confirm.
                </span>
                <button
                  className="icon-btn"
                  title="Confirm: delete these notes on all devices"
                  onClick={() => void confirmMassDisappearance()}
                >
                  Delete them…
                </button>
              </div>
            )}
            {selected ? (
            <div className="editor-area">
              {selectedConflict && (
                <div className="note-locked-banner">
                  <WarnIcon size={14} />
                  <span>
                    Sync conflict — editing is locked. Choose a version to keep.
                  </span>
                  <button
                    className="icon-btn"
                    title="Open conflict"
                    onClick={() => showConflict(selectedConflict)}
                  >
                    Resolve…
                  </button>
                </div>
              )}
              {/* Preview / Raw Markdown toggle now lives in the Visual
                  settings section (gear -> Visual settings). */}
              <Editor
                doc={doc}
                onDoc={onDoc}
                notes={notes}
                live={live}
                theme={theme}
                lineNumbers={lineNumbers}
                readOnly={!!selectedConflict}
                onOpenNote={openWikiTarget}
                onOpenTag={openTag}
                onMediaError={setError}
              />
            </div>
          ) : (
            <div className="empty">
               <NoteIcon className="empty-ico" />
               <div className="empty-text">
                 {showSidebar
                   ? "Select a note on the left or create a new one"
                   : "Open the notes list from the left (swipe — on a phone)"}
               </div>
             </div>
          )}
            {error && <div className="error">{error}</div>}
          </div>
        </main>

        {showNet && (
          <PeersPanel
            deviceId={open.device_id}
            deviceName={open.device_name}
            peers={peers}
            busy={busy}
            onSync={doSync}
            onSyncAll={doSyncAll}
            autosaveSecs={autosaveSecs}
            onAutosaveSecs={setAutosaveSecs}
            buildSha={__BUILD_SHA__.slice(0, 7)}
            vaultPath={open.path}
            assetReport={assetReport}
            onCleanAssets={() => setCleanOpen(true)}
            onChangeVault={() => void changeVault()}
            onDeviceRenamed={(name) =>
              setOpen((o) => (o ? { ...o, device_name: name } : o))
            }
            onLog={addLog}
            log={log}
            theme={theme}
            onTheme={setTheme}
            fontSize={fontSize}
            onFontSize={setFontSize}
            lineNumbers={lineNumbers}
            onLineNumbers={setLineNumbers}
            live={live}
            onLive={setLive}
            noteFont={noteFont}
            onNoteFont={setNoteFont}
          onClose={() => setShowNet(false)}
           />
        )}

        {conflictView && (
          <div
            className="conflict-overlay"
            onClick={(e) => {
              if (e.target === e.currentTarget) closeConflict();
            }}
          >
            <div className="conflict-card">
              <div className="conflict-head">
                <WarnIcon className="conflict-warn" size={16} />
                <h2>Sync conflict</h2>
                <button
                  className="icon-btn"
                  title="Close"
                  onClick={closeConflict}
                >
                  <CloseIcon />
                </button>
              </div>
              <div className="muted small">
                {conflictView.note_path} — {conflictView.peer_name} ·{" "}
                {formatWhen(conflictView.created_ms)}
              </div>
             {conflictEncrypted ? (
                <>
                  <p className="muted small conflict-hint">
                    Both devices edited this note. It is encrypted, so the
                    two versions cannot be compared or combined here — pick
                    which one to keep. The other is discarded.
                  </p>
                  <div className="conflict-version">
                    <div className="conflict-chip">This device</div>
                    <button
                      onClick={() => void doResolveConflict(false)}
                    >
                      Keep this version
                    </button>
                  </div>
                  <div className="conflict-version">
                    <div className="conflict-chip">{conflictView.peer_name}</div>
                    <button
                      onClick={() => void doResolveConflict(true)}
                    >
                      Keep this version
                    </button>
                  </div>
                </>
              ) : (
                <>
                  <p className="muted small conflict-hint">
                    Both devices edited this note in ways that cannot be
                    combined automatically. Pick the version to keep — nothing
                    is lost until you decide.
                  </p>
                  <div className="conflict-version">
                    <div className="conflict-chip">This device</div>
                    <pre className="conflict-pre">
                      {conflictParts ? conflictParts.ours : "loading…"}
                    </pre>
                    <button
                      disabled={!conflictParts}
                      onClick={() => void doResolveConflict(false)}
                    >
                      Keep this version
                    </button>
                  </div>
                  <div className="conflict-version">
                    <div className="conflict-chip">{conflictView.peer_name}</div>
                    <pre className="conflict-pre">
                      {conflictParts ? conflictParts.theirs : "loading…"}
                    </pre>
                    <button
                      disabled={!conflictParts}
                      onClick={() => void doResolveConflict(true)}
                    >
                      Keep this version
                    </button>
                  </div>
                </>
              )}
            </div>
          </div>
        )}

        {saveConflict && (
          <div
            className="conflict-overlay"
            onClick={(e) => {
              if (e.target === e.currentTarget) setSaveConflict(null);
            }}
          >
            <div className="conflict-card">
              <div className="conflict-head">
                <WarnIcon className="conflict-warn" size={16} />
                <h2>Save conflict</h2>
                <button
                  className="icon-btn"
                  title="Close"
                  onClick={() => setSaveConflict(null)}
                >
                  <CloseIcon />
                </button>
              </div>
              <div className="muted small">{saveConflict.path}</div>
              <p className="muted small conflict-hint">
                This note changed on disk (a peer sync or an external edit)
                while it was open, and the two sets of changes overlap —
                they cannot be combined automatically. Pick the version to
                keep. “Keep my version” overwrites the file (its previous
                bytes stay in the local snapshot); “Keep the on-disk
                version” drops your unsaved edits.
              </p>
              <div className="conflict-version">
                <div className="conflict-chip">My version (editor)</div>
                <pre className="conflict-pre">{saveConflict.mine}</pre>
                <button onClick={() => void confirmSaveConflictMine()}>
                  Keep my version
                </button>
              </div>
              <div className="conflict-version">
                <div className="conflict-chip">On disk (synced)</div>
                <pre className="conflict-pre">{saveConflict.disk}</pre>
                <button onClick={confirmSaveConflictDisk}>
                  Keep the on-disk version
                </button>
              </div>
            </div>
          </div>
        )}

        {renamingUuid &&
          (() => {
            const n = notesRef.current.find((x) => x.uuid === renamingUuid);
            if (!n) return null;
            const name = renameName.trim().replace(/\.md$/, "");
            const parent = n.path.includes("/")
              ? n.path.slice(0, n.path.lastIndexOf("/") + 1)
              : "";
            return (
              <Dialog
                title="Rename note"
                onClose={() => setRenamingUuid(null)}
                actions={
                  <>
                    <button onClick={() => setRenamingUuid(null)}>
                      Cancel
                    </button>
                    <button
                      disabled={
                        !name ||
                        name + ".md" === (n.path.split("/").pop() || "")
                      }
                      onClick={() => void confirmRename()}
                    >
                      Rename
                    </button>
                  </>
                }
              >
                <div className="muted small">
                  {parent
                    ? `in folder: ${parent.slice(0, -1)}`
                    : "in the vault root"}
                </div>
                <input
                  className="inp"
                  value={renameName}
                  onChange={(e) => setRenameName(e.target.value)}
                  onKeyDown={(e) =>
                    e.key === "Enter" && name && void confirmRename()
                  }
                  placeholder="note name"
             />
              {name && (
                    <div className="muted small">
                      new path: {parent}
                      {name}.md
                    </div>
                )}
              </Dialog>
            );
          })()}

        {createOpen && (
          <Dialog
            title="New note"
            onClose={() => setCreateOpen(false)}
            actions={
              <>
                <button onClick={() => setCreateOpen(false)}>Cancel</button>
                <button
                  disabled={
                    !createName.trim() ||
                    (createEncrypt &&
                      (createPass.length < 1 || createPass !== createPass2))
                  }
                  onClick={() => void confirmCreate()}
                >
                  Create
                </button>
              </>
            }
          >
            <input
              className="inp"
              value={createName}
              onChange={(e) => setCreateName(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && void confirmCreate()}
              placeholder="note name"
            />
            <label className="dlg-check">
              <input
                type="checkbox"
                checked={createEncrypt}
                onChange={(e) => setCreateEncrypt(e.target.checked)}
              />
              Encrypt this note
            </label>
            {createEncrypt && (
              <>
                <input
                  className="inp"
                  type="password"
                  value={createPass}
                  onChange={(e) => setCreatePass(e.target.value)}
                  placeholder="password"
                />
                <input
                  className="inp"
                  type="password"
                  value={createPass2}
                  onChange={(e) => setCreatePass2(e.target.value)}
                  onKeyDown={(e) => e.key === "Enter" && void confirmCreate()}
                  placeholder="repeat password"
                />
                <p className="muted small dlg-warn">
                  The note is encrypted with this password. There is no
                  recovery key — if you lose the password, the note is lost.
                </p>
              </>
            )}
          </Dialog>
        )}

        {unlockState && (
          (() => {
            const n = notesRef.current.find((x) => x.uuid === unlockState.uuid);
            if (!n) return null;
            return (
              <Dialog
                title={`Unlock "${n.path}"`}
                onClose={() => setUnlockState(null)}
                actions={
                  <>
                    <button onClick={() => setUnlockState(null)}>
                      Cancel
                    </button>
                    <button
                      disabled={unlockPass.length < 1}
                      onClick={() => void confirmUnlock()}
                    >
                      Unlock
                    </button>
                  </>
                }
              >
                <p className="muted small">
                  This note is encrypted. Enter its password to{" "}
                  {unlockState.action === "open"
                    ? "open it"
                    : unlockState.action === "move"
                      ? "move it"
                      : "delete it"}
                  .
                </p>
                <input
                  className="inp"
                  type="password"
                  value={unlockPass}
                  onChange={(e) => setUnlockPass(e.target.value)}
                  onKeyDown={(e) =>
                    e.key === "Enter" && void confirmUnlock()
                  }
                  placeholder="password"
                />
              </Dialog>
            );
          })()
        )}

        {delConfirm && (
          <Dialog
            title={delConfirm.kind === "folder" ? "Delete folder" : "Delete note"}
            onClose={cancelDel}
            actions={
              <>
                <button onClick={cancelDel}>Cancel</button>
                <button onClick={() => void confirmDel()}>Delete</button>
              </>
            }
          >
            <p className="muted small">
              {delConfirm.kind === "folder" ? (
                <>
                  Delete folder <b>{delConfirm.label}</b>
                  {delConfirm.noteCount ? (
                    <>
                      {" "}
                      and its {delConfirm.noteCount} note
                      {delConfirm.noteCount > 1 ? "s" : ""}
                    </>
                  ) : null}
                  ? This cannot be undone.
                </>
              ) : (
                <>
                  Delete <b>{delConfirm.label}</b>? This cannot be undone.
                </>
              )}
            </p>
          </Dialog>
        )}

        {cleanOpen && assetReport && (
          <Dialog
            title="Clean up unused assets"
            onClose={() => setCleanOpen(false)}
            actions={
              <>
                <button onClick={() => setCleanOpen(false)}>
                  Cancel
                </button>
                <button
                  disabled={assetReport.orphans.length === 0}
                  onClick={() => void confirmClean()}
                >
                  Delete {assetReport.orphans.length} (
                  {formatBytes(assetReport.orphan_bytes)})
                </button>
              </>
            }
          >
            {assetReport.orphans.length === 0 ? (
              <p className="muted small">
                Every asset is referenced by a note — nothing to clean up.
              </p>
            ) : (
              <>
                <div className="asset-list">
                  {assetReport.orphans.map((p) => (
                    <div className="asset-row" key={p}>
                      <span className="asset-name" title={p}>
                        {p.replace(/^\.?assets\//, "")}
                      </span>
                      <span className="muted small">
                        {formatBytes(
                          assetReport.files.find((f) => f.path === p)
                            ?.size ?? 0,
                        )}
                      </span>
                    </div>
                  ))}
                </div>
                {assetReport.encrypted_unchecked > 0 && (
                  <p className="muted small dlg-warn">
                    {assetReport.encrypted_unchecked} locked encrypted note
                    {assetReport.encrypted_unchecked > 1 ? "s" : ""} could not
                    be checked — an asset used only inside one of them would
                    be deleted. Unlock it and rescan if in doubt.
                  </p>
                )}
              </>
            )}
          </Dialog>
        )}
      </div>
    </div>
  );
}


