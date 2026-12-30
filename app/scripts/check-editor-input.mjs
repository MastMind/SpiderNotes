// Browser-level check for editor input handling (post-0.7.3 editor bugs):
//
//  1. Ctrl+A selects the whole note — for ANY keyboard layout and even when
//     the keydown never reaches the editor (focus elsewhere). CM6's keymap
//     matches on event.key, which is LAYOUT-DEPENDENT: with a Cyrillic
//     layout Ctrl+A arrives as "Ctrl-ф" and never matches the "Mod-a"
//     binding (w3c-keyname's keyCode fallback covers special keys only,
//     not letters). The app-level safety net must catch it by the physical
//     key (e.code === "KeyA") and select the doc itself.
//  2. text drag&drop into the editor is a NO-OP: the doc must not change.
//     History: a dragged fragment got re-inserted without the original
//     being removed ("the note started over from the fragment") — the
//     corruption that 0.7.x sync then faithfully propagated. The drop is
//     swallowed (return true -> preventDefault + CM's built-in dropText is
//     skipped) and an internal drag never even starts (dragstart is
//     cancelled, so no engine-native text move can run either).
//  3. drops that must KEEP working: a bare URL becomes a link card; a media
//     file is imported into .assets/ and inserted as ![](...).
//
// Runs the real bundle (vite build) in headless Chromium with a mocked
// Tauri IPC.
// Requires: chromium (or chrome) on PATH and a fresh `vite build`.
// Run: node app/scripts/check-editor-input.mjs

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

// --- mock vault: one plain note with a known doc ---
const hlc = { ms: 1, counter: 0, device: "local" };
const UA = "00000000-0000-0000-0000-00000000000";
const NOTE = "# alpha\n\nпервая строка\nвторая строка\n";
const notesList = [
  { uuid: UA + "1", path: "a.md", hlc, hash: "", deleted: false, title: "alpha", preview: "first line" },
];
const disk0 = { "a.md": NOTE };

const mock = `
localStorage.setItem("sn.autosaveSecs", "3600"); // no autosave churn during the check
window.__invokeLog = [];
window.__disk = ${JSON.stringify(disk0)};
const notesList = ${JSON.stringify(notesList)};
const hlc = ${JSON.stringify(hlc)};
window.__TAURI_INTERNALS__ = {
  invoke: async (cmd, args) => {
    window.__invokeLog.push(cmd);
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
        return { uuid: n.uuid, path: n.path, content: window.__disk[n.path], hlc, deleted: false };
      }
      case "save_note": {
        window.__disk[args.path] = args.content;
        return { t: "saved", summary: notesList.find((x) => x.path === args.path) };
      }
      case "import_media_file": return ".assets/" + args.name;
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
      case "create_folder": return args.path;
      case "rename_folder": return 0;
      case "delete_folder": return [];
      case "search_notes": return [];
      case "backlinks": return [];
      case "all_tags": return [];
      case "notes_with_tag": return [];
      case "delete_note": return { uuid: args.uuid, path: "?", hlc, hash: "", deleted: true };
      case "rename_note": return { uuid: args.uuid, path: args.newPath, hlc, hash: "", deleted: false };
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
await new Promise((r) => server.listen(8128, r));

const chromeBin = process.env.CHROME_BIN || "chromium";
const chrome = spawn(chromeBin, [
  "--headless=new", "--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage",
  "--remote-debugging-port=9228", "--window-size=1280,800", "about:blank",
], { stdio: ["ignore", "pipe", "pipe"] });
chrome.stderr.on("data", () => {});

let targets = null;
for (let i = 0; i < 40; i++) {
  await new Promise((r) => setTimeout(r, 500));
  try {
    targets = await (await fetch("http://127.0.0.1:9228/json")).json();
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
await send("Page.navigate", { url: "http://127.0.0.1:8128/" });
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
await openNote("a.md");

// helpers ---------------------------------------------------------------
const selInfo = () =>
  evalJs(`(() => {
    const v = document.querySelector(".cm-content")?.snView;
    if (!v) return null;
    const s = v.state.selection.main;
    return { a: s.anchor, h: s.head, len: v.state.doc.length };
  })()`);
const fullSel = (s) => !!s && s.a === 0 && s.h === s.len && s.len > 0;
const docText = () =>
  evalJs(`document.querySelector(".cm-content")?.snView?.state.doc.toString() ?? null`);
const resetSel = () =>
  evalJs(`(() => {
    const v = document.querySelector(".cm-content")?.snView;
    if (v) v.dispatch({ selection: { anchor: 3, head: 3 } });
    return 1;
  })()`);
const focusEditor = () =>
  evalJs(`(() => {
    const c = document.querySelector(".cm-content");
    c.focus();
    return document.activeElement === c;
  })()`);
const blurEditor = () =>
  evalJs(`(() => {
    if (document.activeElement) document.activeElement.blur();
    return document.activeElement ? document.activeElement.tagName : "none";
  })()`);

// A trusted Ctrl+A via CDP. `key` is the LAYOUT character (event.key);
// code/keyCode stay on the physical key, exactly like a real keyboard.
const ctrlA = async (key = "a") => {
  await send("Input.dispatchKeyEvent", {
    type: "rawKeyDown", key, code: "KeyA",
    windowsVirtualKeyCode: 65, nativeVirtualKeyCode: 65, modifiers: 2,
  });
  await send("Input.dispatchKeyEvent", {
    type: "keyUp", key, code: "KeyA",
    windowsVirtualKeyCode: 65, nativeVirtualKeyCode: 65,
  });
  await sleep(150);
};

// A synthetic drop/dragstart carrying `setup`-built DataTransfer data.
const synthDrop = (setup) =>
  evalJs(`(() => {
    const c = document.querySelector(".cm-content");
    const r = c.getBoundingClientRect();
    const dt = new DataTransfer();
    ${setup}
    const ev = new DragEvent("drop", {
      bubbles: true, cancelable: true, dataTransfer: dt,
      clientX: Math.round(r.left) + 10, clientY: Math.round(r.top) + 10,
    });
    c.dispatchEvent(ev);
    return ev.defaultPrevented;
  })()`);
const synthDragstart = () =>
  evalJs(`(() => {
    const c = document.querySelector(".cm-content");
    const dt = new DataTransfer();
    const ev = new DragEvent("dragstart", { bubbles: true, cancelable: true, dataTransfer: dt });
    c.dispatchEvent(ev);
    return ev.defaultPrevented;
  })()`);

// ---- 1. Ctrl+A, editor focused, latin layout: the whole doc ----
await focusEditor();
await resetSel();
await ctrlA("a");
let s = await selInfo();
check("Ctrl+A (focused, latin) selects the whole doc", fullSel(s), JSON.stringify(s));

// ---- 2. Ctrl+A, editor focused, CYRILLIC layout (event.key="ф") ----
await resetSel();
await ctrlA("ф");
s = await selInfo();
check("Ctrl+A selects the whole doc on a non-latin layout", fullSel(s), JSON.stringify(s));

// ---- 3. Ctrl+A when the keydown never reaches the editor (focus on body) ----
await resetSel();
await blurEditor();
await ctrlA("a");
s = await selInfo();
const refocused = await evalJs(`document.activeElement === document.querySelector(".cm-content")`);
check("Ctrl+A selects the doc even when the editor was not focused", fullSel(s), JSON.stringify(s));
check("the safety net re-focuses the editor", refocused === true, String(refocused));

// ---- 4. a text drag&drop is a no-op ----
await resetSel();
const docBefore = await docText();
const dropPrevented = await synthDrop(
  `dt.setData("Text", "ВСТАВКА-ДРАГ"); dt.setData("text/plain", "ВСТАВКА-ДРАГ");`,
);
await sleep(250);
const docAfterDrop = await docText();
check("a text drop does not change the doc", docAfterDrop === docBefore,
  JSON.stringify({ before: String(docBefore).slice(0, 24), after: String(docAfterDrop).slice(0, 48) }));
check("the text drop is swallowed (preventDefault, built-in skipped)", dropPrevented === true, String(dropPrevented));

// ---- 5. an internal drag never even starts ----
await resetSel();
const dsPrevented = await synthDragstart();
const docAfterDs = await docText();
check("dragstart inside the editor is cancelled", dsPrevented === true, String(dsPrevented));
check("dragstart leaves the doc alone", docAfterDs === docBefore);

// ---- 6. a URL drop still becomes a link card ----
await resetSel();
await synthDrop(`dt.setData("text/uri-list", "https://example.com/page");`);
await sleep(250);
const docUrl = await docText();
check("a dropped URL still becomes a link card",
  String(docUrl).includes("[example.com](https://example.com/page)"), String(docUrl).slice(-56));

// ---- 7. a media file drop still imports into .assets/ ----
await resetSel();
await synthDrop(
  `dt.items.add(new File([new Uint8Array([1, 2, 3])], "photo.png", { type: "image/png" }));`,
);
await sleep(700);
const docFile = await docText();
check("a dropped image still imports and inserts ![](...)",
  String(docFile).includes("![photo](.assets/photo.png)"), String(docFile).slice(-56));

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
console.log(fail ? `\n${fail} FAILURES` : "all editor-input checks pass");
process.exit(fail ? 1 : 0);