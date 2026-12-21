// Browser-level check for the autosave / note-switch contract (0.7.3 audit):
//
//  1. moving on to another note (tree click, wikilink jump — the same
//     selectNote path) flushes the open note's pending edits FIRST, and the
//     switch happens only after the save landed.
//  2. a save conflict keeps the user on the note: the buffer is not dropped
//     (the dialog is already on screen; the click can be repeated after the
//     resolution).
//  3. the merge base sent with a save is the snapshot that was actually on
//     disk when the save resolved: typing while a save is in flight must not
//     re-base the editor AHEAD of the disk (the phantom "this device vs
//     disk" conflict on a single-device vault) and must not lose keystrokes.
//  4. closing an encrypted note serializes save -> lock: the held key is
//     dropped only after the bytes are on disk (lock_note is a sync command
//     and would otherwise win the race and fail the in-flight save).
//
// Runs the real bundle (vite build) in headless Chromium with a mocked
// Tauri IPC that mimics the backend's save_note contract:
//   base == null      -> plain replace
//   disk == base      -> saved (the write happens)
//   disk != base      -> conflict (the mock does NOT three-way merge; every
//                        divergence is a conflict — conservative)
// The disk state lives in window.__disk / window.__plain; the script can
// diverge it mid-test to simulate a peer sync / an external editor. The
// autosave debounce is shortened to 1s via localStorage (sn.autosaveSecs).
//
// Requires: chromium (or chrome) on PATH and a fresh `vite build`.
// Run: node app/scripts/check-autosave.mjs

import { readFileSync } from "node:fs";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { extname } from "node:path";
import { fileURLToPath } from "node:url";
import path from "node:path";

const appDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const DIST = path.join(appDir, "dist");
try {
  readFileSync(path.join(DIST, "index.html"));
} catch {
  console.error("dist/ not found — run `vite build` first");
  process.exit(2);
}

// --- mock vault: two plain notes + one encrypted note ---
const hlc = { ms: 1, counter: 0, device: "local" };
const UA = "00000000-0000-0000-0000-00000000000";
const notesList = [
  { uuid: UA + "1", path: "a.md", hlc, hash: "", deleted: false, title: "alpha", preview: "first line" },
  { uuid: UA + "2", path: "b.md", hlc, hash: "", deleted: false, title: "beta", preview: "second line" },
  { uuid: UA + "3", path: "c.md", hlc, hash: "", deleted: false, title: "secret", preview: "", encrypted: true },
];
const plain0 = {
  "a.md": "# alpha\n\nfirst line\n",
  "b.md": "# beta\n\nsecond line\n",
  "c.md": "# secret note\n\nhidden text\n",
};
const disk0 = { "a.md": plain0["a.md"], "b.md": plain0["b.md"], "c.md": "CIPHERTEXT-BLOB" };

const mock = `
localStorage.setItem("sn.autosaveSecs", "1"); // 1s debounce: a snappy check
window.__invokeLog = [];
window.__invokeArgs = [];
window.__saves = [];        // every save_note attempt: {path, content, base, result}
window.__disk = ${JSON.stringify(disk0)};   // what the files hold (c.md: ciphertext)
window.__plain = ${JSON.stringify(plain0)}; // plaintext view (c.md's editor content)
window.__unlocked = [];     // uuids whose key is currently held
window.__saveDelayMs = 0;   // simulated slow disk (the save resolves late)
const notesList = ${JSON.stringify(notesList)};
const hlc = ${JSON.stringify(hlc)};
window.__TAURI_INTERNALS__ = {
  invoke: async (cmd, args) => {
    window.__invokeLog.push(cmd);
    window.__invokeArgs.push({ cmd, args });
    switch (cmd) {
      case "vault_status": return null;
      case "default_vault_path": return "/mock/vault";
      case "open_vault":
        return { path: "/mock/vault", p2p_port: 8788, device_id: "localdev", device_name: "mock", notes: notesList, peers: [], folders: [], media_port: 0 };
      case "list_notes": return notesList;
      case "list_folders": return [];
      case "read_note": {
        const n = notesList.find((x) => x.uuid === args.uuid);
        if (!n) throw new Error("unknown note " + args.uuid);
        if (n.encrypted && !window.__unlocked.includes(n.uuid))
          throw new Error("note is locked: enter its password first");
        return {
          uuid: n.uuid, path: n.path,
          content: n.encrypted ? window.__plain[n.path] : window.__disk[n.path],
          hlc, deleted: false,
        };
      }
      case "save_note": {
        // The delay models the backend waiting on the sync gate: a lock_note
        // (a sync command) that arrives meanwhile is processed FIRST.
        if (window.__saveDelayMs) await new Promise((r) => setTimeout(r, window.__saveDelayMs));
        const n = notesList.find((x) => x.path === args.path);
        const enc = !!(n && n.encrypted);
        const cur = enc ? window.__plain[args.path] : window.__disk[args.path];
        const rec = { path: args.path, content: args.content, base: args.base };
        window.__saves.push(rec);
        if (enc && !window.__unlocked.includes(n.uuid)) {
          rec.result = "error";
          throw new Error("note is locked: enter its password first");
        }
        if (args.base != null && args.base !== cur) {
          rec.result = "conflict";
          return { t: "conflict", disk: cur };
        }
        if (enc) window.__plain[args.path] = args.content;
        else window.__disk[args.path] = args.content;
        rec.result = "saved";
        return { t: "saved", summary: n };
      }
      case "unlock_note": {
        if (args.password !== "secret") throw new Error("wrong password");
        if (!window.__unlocked.includes(args.uuid)) window.__unlocked.push(args.uuid);
        return window.__plain["c.md"];
      }
      case "lock_note": {
        window.__unlocked = window.__unlocked.filter((u) => u !== args.uuid);
        return null;
      }
      case "delete_note": return { uuid: args.uuid, path: "?", hlc, hash: "", deleted: true };
      case "rename_note": return { uuid: args.uuid, path: args.newPath, hlc, hash: "", deleted: false };
      case "create_folder": return args.path;
      case "rename_folder": return 0;
      case "delete_folder": return [];
      case "search_notes": return [];
      case "backlinks": return [];
      case "all_tags": return [];
      case "notes_with_tag": return [];
      case "device_info": return { id: "localdev", name: "mock" };
      case "list_peers": return [];
      case "list_trusted": return [];
      case "trust_device": return [];
      case "untrust_device": return [];
      case "sync_with": return { peer_name: "?", sent: 0, applied: 0, skipped: 0 };
      case "sync_all": return [];
      case "p2p_settings": return { autosync_secs: 30, p2p_port: 8788, p2p_port_setting: 8788, p2p_running: true, last_sync: null, download_media: true };
      case "server_sync_status": return { enabled: false, connected: false, status: "server sync is off" };
      case "set_bg_sync": return null;
      case "set_autosync_secs": return args.secs;
      case "set_p2p_port_setting": return args.port;
      case "restart_p2p": return 8788;
      case "mdns_refresh": return null;
      case "get_sync_log": return [];
      case "list_conflicts": return [];
      case "conflict_content": return "";
      case "resolve_conflict": return null;
      case "asset_report": return { files: [], orphans: [], encrypted_unchecked: 0, total_bytes: 0, orphan_bytes: 0 };
      case "delete_assets": return 0;
      case "webview_status": return null;
      case "confirm_missing_notes": return [];
      case "restore_previous_version": return null;
      case "import_media_file": return "";
      case "plugin:event|listen": return 1;
      case "plugin:event|unlisten": return null;
      default: return null;
    }
  },
  transformCallback: (cb) => {
    const id = Math.floor(Math.random() * 1e9);
    window.__cbs = window.__cbs || {};
    window.__cbs[id] = cb;
    return id;
  },
  unregisterCallback: (id) => { delete window.__cbs[id]; },
  convertFileSrc: (p) => "asset://" + p,
};
// @tauri-apps/api/event's unlisten() calls into the event plugin's internals
window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
`;

const MIME = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml", ".png": "image/png", ".woff2": "font/woff2" };
const server = createServer((req, res) => {
  let p = req.url.split("?")[0];
  if (p === "/") p = "/index.html";
  try {
    const body = readFileSync(path.join(DIST, p));
    res.writeHead(200, { "Content-Type": MIME[extname(p)] || "application/octet-stream" });
    res.end(body);
  } catch {
    res.writeHead(404);
    res.end("not found");
  }
});
await new Promise((r) => server.listen(8127, r));

const chromeBin = process.env.CHROME_BIN || "chromium";
const chrome = spawn(chromeBin, [
  "--headless=new", "--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage",
  "--remote-debugging-port=9227", "--window-size=1280,800", "about:blank",
], { stdio: ["ignore", "pipe", "pipe"] });
chrome.stderr.on("data", () => {});

let targets = null;
for (let i = 0; i < 40; i++) {
  await new Promise((r) => setTimeout(r, 500));
  try {
    targets = await (await fetch("http://127.0.0.1:9227/json")).json();
    if (targets.some((t) => t.type === "page")) break;
  } catch {}
}
if (!targets) { console.error("chromium did not start"); process.exit(2); }

const page = targets.find((t) => t.type === "page");
const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise((r, j) => { ws.onopen = r; ws.onerror = () => j(new Error("ws error")); });

let idc = 0;
const pending = new Map();
const exceptions = [];
ws.onmessage = (m) => {
  const msg = JSON.parse(m.data);
  if (msg.id && pending.has(msg.id)) { pending.get(msg.id)(msg); pending.delete(msg.id); }
  else if (msg.method === "Runtime.exceptionThrown") {
    const d = msg.params.exceptionDetails;
    exceptions.push(`${d.exception?.description || d.text}`);
  }
};
const send = (method, params = {}) =>
  new Promise((res) => {
    const id = ++idc;
    pending.set(id, res);
    ws.send(JSON.stringify({ id, method, params }));
  });

await send("Runtime.enable");
await send("Page.enable");
await send("Page.addScriptToEvaluateOnNewDocument", { source: mock });
await send("Page.navigate", { url: "http://127.0.0.1:8127/" });
await new Promise((r) => setTimeout(r, 3000));

const evalJs = (expression) =>
  send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true }).then((m) => {
    if (m.result?.exceptionDetails)
      console.log("EVAL-EXC:", m.result.exceptionDetails.exception?.description || m.result.exceptionDetails.text);
    return m.result?.result?.value;
  });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let fail = 0;
const check = (label, cond, extra = "") => {
  console.log(`${cond ? "ok  " : "FAIL"} ${label}${extra ? ` — ${extra}` : ""}`);
  if (!cond) fail++;
};

// open the vault (first launch: vault_status null -> the welcome screen)
const opened = await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll("button")).find(b => /open.*vault/i.test(b.textContent));
  if (!b) return "no button";
  b.click();
  return "clicked";
})()`);
if (opened !== "clicked") { console.log("FAIL: vault button not found"); process.exit(1); }
await sleep(1500);

// helpers ---------------------------------------------------------------
// Open a note from the tree and let it settle (the editor mounts with the
// note's content; any programmatic doc sync re-arms the 1s autosave timer).
const openNote = async (title) => {
  const r = await evalJs(`(() => {
    const b = document.querySelector('button.tree-item[title="${title}"]');
    if (!b) return "no-item";
    b.click();
    return "clicked";
  })()`);
  if (r !== "clicked") { console.log(`FAIL: cannot open ${title} (${r})`); process.exit(1); }
  await sleep(1700);
};
// Type into the editor (cursor at pos 0 on load: insertText prefixes).
const typeInto = async (text) => {
  await evalJs(`(() => { document.querySelector(".cm-content").focus(); return 1; })()`);
  await send("Input.insertText", { text });
  await sleep(150);
};
const editorDoc = () =>
  evalJs(`document.querySelector(".cm-content")?.snView?.state.doc.toString() ?? null`);
// Fresh page (mock state resets), vault auto-reopens, no note restored.
const resetPage = async () => {
  await evalJs(`localStorage.removeItem("sn.lastNote")`);
  await send("Page.reload", { ignoreCache: true });
  await sleep(2500);
  for (let i = 0; i < 16; i++) {
    const n = await evalJs(`document.querySelectorAll("button.tree-item").length`);
    if (n >= 3) return true;
    await sleep(250);
  }
  return false;
};

// ---- 1. switching notes flushes the pending edit FIRST ----
await openNote("a.md");
await typeInto("typed-in-A");
await sleep(100); // well within the 1s debounce — switch before it fires
await evalJs(`document.querySelector('button.tree-item[title="b.md"]').click()`);
await sleep(900);
const p1 = await evalJs(`(() => {
  const args = window.__invokeArgs;
  let saveIdx = -1, readBIdx = -1;
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (saveIdx < 0 && a.cmd === "save_note" && a.args.path === "a.md" && String(a.args.content).includes("typed-in-A")) saveIdx = i;
    if (readBIdx < 0 && a.cmd === "read_note" && a.args.uuid === "${UA}2") readBIdx = i;
  }
  const doc = document.querySelector(".cm-content")?.snView?.state.doc.toString() ?? "";
  return { saveIdx, readBIdx, docIsB: doc.includes("# beta"), disk: window.__disk["a.md"] };
})()`);
check("switching notes saves the pending edit of the note left", p1.saveIdx >= 0, JSON.stringify(p1));
check("the save lands BEFORE the new note is read (ordered, not racy)", p1.saveIdx >= 0 && p1.readBIdx > p1.saveIdx, JSON.stringify(p1));
check("the typed text reached the disk", String(p1.disk).startsWith("typed-in-A"), String(p1.disk).slice(0, 24));
check("the editor moved on to the clicked note", p1.docIsB === true);

// ---- 2. typing while a save is in flight: no lost keystrokes, no phantom
//         "this device vs disk" conflict (the base must stay on the disk) ----
await resetPage();
await openNote("a.md");
await evalJs(`window.__saveDelayMs = 600`);
await typeInto("S1");
await evalJs(`window.dispatchEvent(new Event("pagehide"))`); // flush #1 in flight
await sleep(150);
await typeInto("S2"); // lands WHILE the save is in flight
await sleep(750); // flush #1 resolves: the disk holds S1's content
await sleep(1300); // the keystroke's own timer fires flush #2 (+600ms resolve)
await typeInto("S3");
await evalJs(`window.dispatchEvent(new Event("pagehide"))`); // flush #3
await sleep(800);
const p2 = await evalJs(`(() => ({
  dialog: !!document.querySelector(".conflict-card"),
  disk: window.__disk["a.md"],
  saves: window.__saves.filter((x) => x.path === "a.md").map((x) => ({ c: x.content, b: x.base, r: x.result })),
}))()`);
const aSaves = p2.saves;
let chainOk = aSaves.length >= 3;
for (let i = 1; i < aSaves.length; i++) {
  if (aSaves[i].b !== aSaves[i - 1].c) chainOk = false;
}
check("all three edits reach the disk (none lost to an in-flight save)",
  String(p2.disk).startsWith("S1S2S3"), JSON.stringify({ disk: String(p2.disk).slice(0, 16), saves: aSaves.map((s) => s.r) }));
check("no phantom save conflict on a single-device vault", p2.dialog === false, JSON.stringify(aSaves.map((s) => ({ c: String(s.c).slice(0, 6), b: s.b === null ? null : String(s.b).slice(0, 6), r: s.r }))));
check("every save re-bases on what the previous save wrote", chainOk, JSON.stringify(aSaves.map((s) => ({ c: String(s.c).slice(0, 6), b: String(s.b).slice(0, 6), r: s.r }))));

// ---- 3. a save conflict keeps the user on the note (buffer not dropped) ----
await resetPage();
await openNote("b.md");
// the disk diverges behind the editor's back (a peer sync / an external edit)
await evalJs(`window.__disk["b.md"] = "# beta\\n\\nEXTERNAL EDIT\\n"`);
await typeInto("mine");
await sleep(1400); // the debounce fires -> the save conflicts -> the dialog
const p3a = await evalJs(`(() => ({
  dialog: !!document.querySelector(".conflict-card"),
  head: document.querySelector(".conflict-card h2")?.textContent ?? "",
  mine: document.querySelector(".conflict-pre")?.textContent ?? "",
}))()`);
check("a diverged disk surfaces the save-conflict dialog", p3a.dialog === true && p3a.head === "Save conflict", JSON.stringify(p3a.head));
check("the dialog's 'my version' holds the typed text", String(p3a.mine).startsWith("mine"), String(p3a.mine).slice(0, 16));
// now try to switch away while the conflict is unresolved
await evalJs(`document.querySelector('button.tree-item[title="a.md"]').click()`);
await sleep(700);
const p3 = await evalJs(`(() => ({
  doc: document.querySelector(".cm-content")?.snView?.state.doc.toString() ?? "",
  dialog: !!document.querySelector(".conflict-card"),
}))()`);
check("switching during a save conflict keeps the user on the note", String(p3.doc).startsWith("mine"), String(p3.doc).slice(0, 16));
check("the conflict dialog stays up", p3.dialog === true);
// resolve: "Keep my version" forces the write — leaves a clean state behind
await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll(".conflict-card button")).find((x) => x.textContent.trim() === "Keep my version");
  b && b.click();
})()`);
await sleep(500);

// ---- 4. closing an encrypted note: save BEFORE the key is dropped ----
await resetPage();
await evalJs(`window.__saveDelayMs = 300`); // a slow save: the lock race window
await evalJs(`document.querySelector('button.tree-item[title="c.md"]').click()`);
await sleep(400);
const p4dlg = await evalJs(`document.querySelector(".dlg .dlg-title")?.textContent ?? ""`);
check("opening the encrypted note asks for the password", /Unlock/.test(String(p4dlg)), String(p4dlg));
await evalJs(`(() => {
  const inp = document.querySelector(".dlg input.inp");
  if (!inp) return;
  const set = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set;
  set.call(inp, "secret");
  inp.dispatchEvent(new Event("input", { bubbles: true }));
})()`);
await sleep(200);
await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll(".dlg-actions button")).find((x) => x.textContent.trim() === "Unlock");
  b && !b.disabled && b.click();
})()`);
await sleep(900); // unlock + read + load
const p4load = await editorDoc();
check("the unlocked note's plaintext is in the editor", String(p4load).startsWith("# secret note"), String(p4load).slice(0, 24));
await typeInto("edit-in-c");
// tap the open note to close it while the save will be slow
await evalJs(`document.querySelector('button.tree-item[title="c.md"]').click()`);
await sleep(900);
const p4 = await evalJs(`(() => ({
  plain: window.__plain["c.md"],
  err: document.querySelector(".error")?.textContent ?? "",
  editorGone: !document.querySelector(".cm-content"),
  unlocked: window.__unlocked.length,
}))()`);
check("closing an encrypted note saves BEFORE dropping the key", String(p4.plain).startsWith("edit-in-c"), JSON.stringify({ plain: String(p4.plain).slice(0, 16), err: p4.err.slice(0, 40) }));
check("the save did not fail with 'note is locked'", !/locked/i.test(String(p4.err)), String(p4.err).slice(0, 60));
check("the editor closed and the key was dropped", p4.editorGone === true && p4.unlocked === 0, JSON.stringify({ editorGone: p4.editorGone, unlocked: p4.unlocked }));

console.log("\n=== EXCEPTIONS ===");
if (exceptions.length) {
  fail++;
  exceptions.slice(0, 10).forEach((l) => console.log("  " + l.slice(0, 400)));
} else {
  console.log("  (none)");
}

ws.close();
server.close();
chrome.kill("SIGKILL");
console.log(fail ? `\n${fail} FAILURES` : "all autosave checks pass");
process.exit(fail ? 1 : 0);