// Browser-level check for the notes tree: folders, hidden .md, drag&drop
// (HTML5 DnD), context menus (right-click + touch long-press) and the
// edge-swipe gestures that open/close the sidebar.
//
// Runs the real bundle (vite build) in headless Chromium with a mocked
// Tauri IPC, dispatches synthetic mouse/touch/drag events and asserts on
// the rendered DOM and the invoked commands.
//
// Requires: chromium (or chrome) on PATH and a fresh `vite build`.
// Run: node app/scripts/check-tree-browser.mjs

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

// --- mock vault: notes across folders + empty folders ---
const realNotes = {
  "root.md": "---\nspidernotes-id: n0000000-0000-0000-0000-000000000001\n---\n\n# root\n",
  "work/idea.md": "---\nspidernotes-id: n0000000-0000-0000-0000-000000000002\n---\n\n# idea\n",
  "work/meeting.md": "---\nspidernotes-id: n0000000-0000-0000-0000-000000000003\n---\n\n# meeting\nWeekly sync notes\n",
  "home/recipe.md": "---\nspidernotes-id: n0000000-0000-0000-0000-000000000004\n---\n\n# recipe\n",
};
const mockFolders = ["work", "home", "empty-folder"];
const hlc = { ms: 1, counter: 0, device: "local" };
// JS port of crates/core title_preview(): first ATX heading, else the first
// non-empty line after the frontmatter; preview = next non-empty line
// (whitespace collapsed, capped at 80 chars + …).
function titlePreview(content) {
  let body = content.split("\n");
  if (content.startsWith("---")) {
    const end = body.findIndex((l, i) => i > 0 && l.trim() === "---");
    if (end >= 0) body = body.slice(end + 1);
  }
  let ti = -1;
  for (let i = 0; i < body.length; i++) {
    if (/^\s*#{1,6}(?:$|[\s\t])/.test(body[i])) { ti = i; break; }
  }
  if (ti < 0) ti = body.findIndex((l) => l.trim() !== "");
  if (ti < 0) return { title: "", preview: "" };
  let title = body[ti].trimStart().replace(/^#+[\s\t]?/, "").replace(/#+\s*$/, "").trim();
  let preview = "";
  for (let i = ti + 1; i < body.length; i++) {
    if (body[i].trim()) {
      preview = body[i].trim().split(/\s+/).join(" ");
      const chars = [...preview];
      if (chars.length > 80) preview = chars.slice(0, 80).join("") + "…";
      break;
    }
  }
  return { title, preview };
}
const notesList = Object.entries(realNotes).map(([p, content]) => ({
  uuid: content.match(/spidernotes-id:\s*(\S+)/)?.[1] ?? p,
  path: p,
  hlc,
  hash: "",
  deleted: false,
  ...titlePreview(content),
}));

const mock = `
window.__invokeLog = [];
window.__invokeArgs = [];
window.__mockNotesList = ${JSON.stringify(notesList)};
window.__mockFolders = ${JSON.stringify(mockFolders)};
const hlc = ${JSON.stringify(hlc)};
window.__TAURI_INTERNALS__ = {
  invoke: async (cmd, args) => {
    window.__invokeLog.push(cmd);
    window.__invokeArgs.push({ cmd, args });
    switch (cmd) {
      case "vault_status": return null;
      case "default_vault_path": return "/mock/vault";
      case "open_vault":
        return { path: "/mock/vault", p2p_port: 8788, device_id: "localdev", device_name: "mock", notes: window.__mockNotesList, peers: [], folders: window.__mockFolders };
      case "list_notes": return window.__mockNotesList;
      case "list_folders": return window.__mockFolders;
      case "read_note": {
        const n = window.__mockNotesList.find((x) => x.uuid === args.uuid);
        if (!n) throw new Error("unknown note " + args.uuid);
        return { uuid: n.uuid, path: n.path, content: "body of " + n.path, hlc, deleted: false };
      }
      case "save_note": return { uuid: "x", path: args.path, hlc, hash: "", deleted: false };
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
      case "p2p_settings": return { autosync_secs: 30, p2p_port: 8788, p2p_port_setting: 8788, p2p_running: true, last_sync: null };
      case "server_sync_status": return { enabled: false, connected: false, status: "server sync is off" };
      case "set_bg_sync": return null;
      case "set_autosync_secs": return args.secs;
      case "set_p2p_port_setting": return args.port;
      case "restart_p2p": return 8788;
      case "mdns_refresh": return null;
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
await new Promise((r) => server.listen(8125, r));

const chromeBin = process.env.CHROME_BIN || "chromium";
const chrome = spawn(chromeBin, [
  "--headless=new", "--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage",
  "--remote-debugging-port=9225", "--window-size=1280,800", "about:blank",
], { stdio: ["ignore", "pipe", "pipe"] });
chrome.stderr.on("data", () => {});

let targets = null;
for (let i = 0; i < 40; i++) {
  await new Promise((r) => setTimeout(r, 500));
  try {
    targets = await (await fetch("http://127.0.0.1:9225/json")).json();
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
await send("Page.navigate", { url: "http://127.0.0.1:8125/" });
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

// open the vault
const opened = await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll("button")).find(b => /open.*vault/i.test(b.textContent));
  if (!b) return "no button";
  b.click();
  return "clicked";
})()`);
if (opened !== "clicked") { console.log("FAIL: vault button not found"); process.exit(1); }
await sleep(1500);

// ---- 1. folders render, .md hidden, counts, rich rows ----
const t1 = await evalJs(`(() => {
  const dirs = Array.from(document.querySelectorAll("summary.tree-dir"));
  const dirNames = dirs.map(d => d.querySelector(".dir-name")?.textContent);
  const counts = dirs.map(d => d.querySelector(".dir-count")?.textContent);
  const items = Array.from(document.querySelectorAll("button.tree-item"));
  const idea = items.find(b => b.title === "work/idea.md");
  const rootNote = items.find(b => b.title === "root.md");
  const meeting = items.find(b => b.title === "work/meeting.md");
  const mdVisible = items.some(b => /\\.md$/.test((b.querySelector(".row-title")?.textContent || "").trim()));
  return {
    dirNames,
    counts,
    hasIdea: !!idea,
    ideaText: idea?.querySelector(".row-title")?.textContent.trim(),
    hasRoot: !!rootNote,
    rootText: rootNote?.querySelector(".row-title")?.textContent.trim(),
    meetingPreview: meeting?.querySelector(".row-preview")?.textContent.trim(),
    meetingPreviewColor: meeting ? getComputedStyle(meeting.querySelector(".row-preview")).color : "n/a",
    meetingMeta: meeting?.querySelector(".row-meta")?.textContent.trim(),
    mutedVar: getComputedStyle(document.documentElement).getPropertyValue("--muted").trim(),
    ideaTitleBold: idea ? getComputedStyle(idea.querySelector(".row-title")).fontWeight : "n/a",
    ideaTitleFg: idea ? getComputedStyle(idea.querySelector(".row-title")).color : "n/a",
    rowFg: idea ? getComputedStyle(idea).color : "n/a",
    mdVisible,
  };
})()`);
check("folders listed", JSON.stringify(t1.dirNames) === JSON.stringify(["empty-folder", "home", "work"]), JSON.stringify(t1.dirNames));
check("folder counts (empty/home/work = 0/1/2)", JSON.stringify(t1.counts) === JSON.stringify(["0", "1", "2"]), JSON.stringify(t1.counts));
check("nested note rendered (work/idea.md)", t1.hasIdea);
check(".md hidden from note title", t1.ideaText === "idea" && t1.rootText === "root", `idea='${t1.ideaText}' root='${t1.rootText}'`);
check("no '.md' visible in any row title", !t1.mdVisible);
check("rich row: preview line from the note body", t1.meetingPreview === "Weekly sync notes", `preview='${t1.meetingPreview}'`);
check("rich row: device · time meta line", /^local · /.test(t1.meetingMeta || ""), `meta='${t1.meetingMeta}'`);
check("rich row: title bold, preview in muted color",
  Number(t1.ideaTitleBold) >= 600 && t1.ideaTitleFg === t1.rowFg && t1.meetingPreviewColor !== "n/a" && t1.meetingPreviewColor !== t1.rowFg,
  `bold=${t1.ideaTitleBold} previewColor=${t1.meetingPreviewColor} fg=${t1.rowFg}`);

// ---- 2. HTML5 drag&drop: work/idea.md -> home ----
const dnd = await evalJs(`(() => {
  const src = document.querySelector('button.tree-item[title="work/idea.md"]');
  const dst = document.querySelector('li[data-drop-dir="home"]');
  if (!src || !dst) return "elements missing: src=" + !!src + " dst=" + !!dst;
  const dt = new DataTransfer();
  src.dispatchEvent(new DragEvent("dragstart", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("dragover", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: dt }));
  return "dispatched";
})()`);
check("dnd events dispatched", dnd === "dispatched", dnd);
await sleep(600);
const dndArgs = await evalJs(`(() => {
  const rs = window.__invokeArgs.filter(a => a.cmd === "rename_note");
  return rs.length ? rs[rs.length - 1].args : null;
})()`);
check("drop -> rename_note to home/idea.md", dndArgs && dndArgs.newPath === "home/idea.md", JSON.stringify(dndArgs));

// drag a note OUT of its folder to the vault root
const dndRoot = await evalJs(`(() => {
  const src = document.querySelector('button.tree-item[title="work/meeting.md"]');
  const dst = document.querySelector('ul.tree[data-drop-dir=""]');
  if (!src || !dst) return "elements missing: src=" + !!src + " dst=" + !!dst;
  const dt = new DataTransfer();
  src.dispatchEvent(new DragEvent("dragstart", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("dragover", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: dt }));
  return "dispatched";
})()`);
await sleep(600);
const dndRootArgs = await evalJs(`(() => {
  const rs = window.__invokeArgs.filter(a => a.cmd === "rename_note");
  return rs.length ? rs[rs.length - 1].args : null;
})()`);
check("drop on root -> rename_note to meeting.md", dndRootArgs && dndRootArgs.newPath === "meeting.md", JSON.stringify(dndRootArgs));

// ---- 3. right-click context menu on a folder ----
await evalJs(`document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }))`); // close any menu
const ctx = await evalJs(`(() => {
  const s = Array.from(document.querySelectorAll("summary.tree-dir")).find(s => s.querySelector(".dir-name")?.textContent === "home");
  if (!s) return "no folder";
  const r = s.getBoundingClientRect();
  s.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: r.x + 10, clientY: r.y + 5 }));
  return "dispatched";
})()`);
await sleep(200);
const ctxMenu = await evalJs(`(() => {
  const m = document.querySelector(".ctx-menu");
  if (!m) return null;
  return Array.from(m.querySelectorAll(".ctx-item")).map(b => b.textContent.trim());
})()`);
check("folder context menu opens", ctx === "dispatched" && Array.isArray(ctxMenu), JSON.stringify(ctxMenu));
check("folder menu has actions", Array.isArray(ctxMenu) && ctxMenu.includes("New folder inside") && ctxMenu.includes("Rename folder") && ctxMenu.includes("Delete folder"), JSON.stringify(ctxMenu));

// ---- 3b. folder delete opens an IN-APP confirm (not window.confirm) and
// deletes only after confirming ----
await evalJs(`document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }))`);
const fctx = await evalJs(`(() => {
  const s = Array.from(document.querySelectorAll("summary.tree-dir")).find(s => s.querySelector(".dir-name")?.textContent === "empty-folder");
  if (!s) return "no folder";
  const r = s.getBoundingClientRect();
  s.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: r.x + 10, clientY: r.y + 5 }));
  return "dispatched";
})()`);
await sleep(250);
// the menu renders on the next tick: click "Delete folder" in a separate step
const fctxItem = await evalJs(`(() => {
  const m = document.querySelector(".ctx-menu");
  const del = m && Array.from(m.querySelectorAll(".ctx-item")).find(b => b.textContent.trim() === "Delete folder");
  del && del.click();
  return !!del;
})()`);
await sleep(300);
const fdelDlg = await evalJs(`(() => ({
  dlg: !!Array.from(document.querySelectorAll(".dlg-title")).find(t => /delete folder/i.test(t.textContent)),
  deleted: window.__invokeArgs.filter(a => a.cmd === "delete_folder").length,
}))()`);
if (fctx !== "dispatched" || !fctxItem || !fdelDlg.dlg || fdelDlg.deleted > 0) {
  console.log("FAIL: folder delete must open the in-app confirm FIRST (no premature delete)", `ctx=${fctx} item=${fctxItem}`, JSON.stringify(fdelDlg));
  fail++;
}
await evalJs(`(() => {
  const dlg = Array.from(document.querySelectorAll(".dlg-title")).find(t => /delete folder/i.test(t.textContent));
  const card = dlg && dlg.closest(".dlg");
  const del = card && Array.from(card.querySelectorAll(".dlg-actions button")).find(b => /delete/i.test(b.textContent));
  del && del.click();
  return !!del;
})()`);
let fdelArgs = null;
for (let i = 0; i < 20; i++) {
  fdelArgs = await evalJs(`(() => {
    const rs = window.__invokeArgs.filter(a => a.cmd === "delete_folder");
    return rs.length ? rs[rs.length - 1].args : null;
  })()`);
  if (fdelArgs && fdelArgs.path === "empty-folder") break;
  await sleep(100);
}
if (!fdelArgs || fdelArgs.path !== "empty-folder") {
  console.log("FAIL: confirming the folder delete deletes exactly that folder", JSON.stringify(fdelArgs));
  fail++;
}

// ---- 4. right-click on a note: Move to… / Delete ----
await evalJs(`document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }))`);
const nctx = await evalJs(`(() => {
  const b = document.querySelector('button.tree-item[title="root.md"]');
  if (!b) return "no note";
  const r = b.getBoundingClientRect();
  b.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: r.x + 10, clientY: r.y + 5 }));
  return "dispatched";
})()`);
await sleep(200);
const nctxMenu = await evalJs(`Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).map(b => b.textContent.trim())`);
check("note context menu opens", nctx === "dispatched" && Array.isArray(nctxMenu), JSON.stringify(nctxMenu));
check("note menu has Move to… / New folder here / Delete", Array.isArray(nctxMenu) && nctxMenu.includes("Move to…") && nctxMenu.includes("New folder here") && nctxMenu.includes("Delete note"), JSON.stringify(nctxMenu));

// "Move to…" flips into the destination picker
await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).find(x => x.textContent.trim() === "Move to…");
  b && b.click();
  return true;
})()`);
await sleep(200);
const mvMenu = await evalJs(`Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).map(b => b.textContent.trim())`);
check("move-to picker shows root + folders", Array.isArray(mvMenu) && mvMenu.includes("Vault root") && mvMenu.includes("home") && mvMenu.includes("work") && mvMenu.includes("empty-folder"), JSON.stringify(mvMenu));

// pick "home" -> rename_note(root.md -> home/root.md)
await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).find(x => x.textContent.trim() === "home");
  b && b.click();
  return true;
})()`);
await sleep(600);
const mvArgs = await evalJs(`(() => {
  const rs = window.__invokeArgs.filter(a => a.cmd === "rename_note");
  return rs.length ? rs[rs.length - 1].args : null;
})()`);
check("move-to applied (root.md -> home/root.md)", mvArgs && mvArgs.newPath === "home/root.md", JSON.stringify(mvArgs));

// ---- 4b. rename dialog (note context menu): prefilled name,
// Enter/click sends rename_note with the new path AND new title ----
await evalJs(`document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }))`);
const ctxRename = await evalJs(`(() => {
  const b = document.querySelector('button.tree-item[title="root.md"]');
  if (!b) return "no-note";
  const r = b.getBoundingClientRect();
  b.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: r.x + 10, clientY: r.y + 5 }));
  return "ctx";
})()`);
await sleep(200);
const menuHasRename = await evalJs(`Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).map(b => b.textContent.trim())`);
check("note menu has a Rename item", ctxRename === "ctx" && Array.isArray(menuHasRename) && menuHasRename.includes("Rename"), JSON.stringify(menuHasRename));
const renameBtn = await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).find(x => x.textContent.trim() === "Rename");
  b && b.click();
  return !!b;
})()`);
await sleep(200);
const dlgOpen = await evalJs(`(() => {
  const d = document.querySelector(".dlg");
  if (!d) return { open: false };
  const input = d.querySelector("input");
  return { open: true, title: d.querySelector(".dlg-title")?.textContent, value: input ? input.value : null };
})()`);
check("rename dialog opens with the note name prefilled",
  renameBtn === true && dlgOpen.open && dlgOpen.title === "Rename note" && dlgOpen.value === "root",
  `btn=${renameBtn} ${JSON.stringify(dlgOpen)}`);
// type a new name (React controlled input) and confirm with the button
const dlgTyped = await evalJs(`(() => {
  const input = document.querySelector(".dlg input");
  if (!input) return "no-input";
  const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
  set.call(input, "brand-new");
  input.dispatchEvent(new Event("input", { bubbles: true }));
  const btn = Array.from(document.querySelectorAll(".dlg-actions button")).find(x => x.textContent.trim() === "Rename");
  btn && btn.click();
  return btn ? "clicked" : "no-btn";
})()`);
await sleep(500);
const rnArgs = await evalJs(`(() => {
  const rs = window.__invokeArgs.filter(a => a.cmd === "rename_note");
  return rs.length ? rs[rs.length - 1].args : null;
})()`);
const dlgGone = await evalJs(`(() => !document.querySelector(".dlg"))()`);
check("rename dialog sends new path + new title and closes",
  dlgTyped === "clicked" && rnArgs && rnArgs.newPath === "brand-new.md" && rnArgs.newTitle === "brand-new" && dlgGone,
  `typed=${dlgTyped} args=${JSON.stringify(rnArgs)} gone=${dlgGone}`);

// ---- 4c. swipe a row right-to-left: rename/delete actions reveal
// behind it (Apple Notes style); rename opens the dialog, delete
// asks confirm and deletes ----
const swipeRow = (title, id, endDx) => `(() => {
  const b = document.querySelector('button.tree-item[title="${title}"]');
  if (!b) return "no-note";
  const r = b.getBoundingClientRect();
  const x = r.x + r.width - 40, y = r.y + r.height / 2;
  const mk = (cx) => new Touch({ identifier: ${id}, target: b, clientX: cx, clientY: y, pageX: cx, pageY: y });
  b.dispatchEvent(new TouchEvent("touchstart", { bubbles: true, cancelable: true, touches: [mk(x)], targetTouches: [mk(x)], changedTouches: [mk(x)] }));
  b.dispatchEvent(new TouchEvent("touchmove", { bubbles: true, cancelable: true, touches: [mk(x + ${endDx / 2})], targetTouches: [mk(x + ${endDx / 2})], changedTouches: [mk(x + ${endDx / 2})] }));
  b.dispatchEvent(new TouchEvent("touchmove", { bubbles: true, cancelable: true, touches: [mk(x + ${endDx})], targetTouches: [mk(x + ${endDx})], changedTouches: [mk(x + ${endDx})] }));
  b.dispatchEvent(new TouchEvent("touchend", { bubbles: true, cancelable: true, touches: [], targetTouches: [], changedTouches: [mk(x + ${endDx})] }));
  return "swiped";
})()`;
const sw1 = await evalJs(swipeRow("home/recipe.md", 41, -110));
await sleep(250);
const swState = await evalJs(`(() => {
  const ra = document.querySelector(".row-actions");
  if (!ra) return { open: false };
  const row = ra.parentElement.querySelector(".tree-item");
  return {
    open: true,
    acts: Array.from(ra.querySelectorAll(".row-act")).map(b => b.title),
    tx: row ? row.style.transform : null,
  };
})()`);
check("row swipe reveals rename/delete actions",
  sw1 === "swiped" && swState.open && swState.acts && swState.acts[0] === "Rename" && swState.acts[1] === "Delete" && swState.tx === "translateX(-144px)",
  `sw=${sw1} ${JSON.stringify(swState)}`);
// the rename action opens the rename dialog (and retracts the row)
const swRename = await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll(".row-act")).find(x => x.title === "Rename");
  b && b.click();
  return !!b;
})()`);
await sleep(250);
const swDlg = await evalJs(`(() => {
  const d = document.querySelector(".dlg");
  return { open: !!d, value: d ? (d.querySelector("input") ? d.querySelector("input").value : null) : null };
})()`);
check("swipe action: rename opens the rename dialog",
  swRename === true && swDlg.open && swDlg.value === "recipe", JSON.stringify(swDlg));
await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll(".dlg-actions button")).find(x => x.textContent.trim() === "Cancel");
  b && b.click();
  return true;
})()`);
await sleep(200);
// the delete action opens an IN-APP confirm dialog (not window.confirm,
// which is unreliable in the webview); confirming it deletes the note
const sw2 = await evalJs(swipeRow("home/recipe.md", 42, -110));
await sleep(250);
const swDelBtn = await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll(".row-act")).find(x => x.title === "Delete");
  b && b.click();
  return !!b;
})()`);
await sleep(300);
const swDelConfirm = await evalJs(`(() => {
  const dlg = Array.from(document.querySelectorAll(".dlg-title")).find(t => /delete note/i.test(t.textContent));
  const card = dlg && dlg.closest(".dlg");
  const del = card && Array.from(card.querySelectorAll(".dlg-actions button")).find(b => /delete/i.test(b.textContent));
  del && del.click();
  return !!del;
})()`);
// the note being deleted is home/recipe.md; pull its uuid straight from the
// mock list (single source of truth, no hand-typed id to mismatch on)
const recipeUuid = await evalJs(`(() => {
  const n = window.__mockNotesList.find(x => x.path === "home/recipe.md");
  return n ? n.uuid : null;
})()`);
// the confirm's Delete is async: poll for the delete_note invoke (~2s max)
let delArgs = null;
for (let i = 0; i < 20; i++) {
  delArgs = await evalJs(`(() => {
    const rs = window.__invokeArgs.filter(a => a.cmd === "delete_note");
    return rs.length ? rs[rs.length - 1].args : null;
  })()`);
  if (delArgs && delArgs.uuid === recipeUuid) break;
  await sleep(100);
}
check("swipe action: delete opens in-app confirm, then deletes",
  sw2 === "swiped" && swDelBtn === true && swDelConfirm === true && delArgs && delArgs.uuid === recipeUuid,
  `sw2=${sw2} btn=${swDelBtn} confirm=${swDelConfirm} recipe=${recipeUuid} args=${JSON.stringify(delArgs)}`);

// ---- 5. touch long-press on a note lifts it; release without move -> menu ----
await evalJs(`document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }))`);
const lp = await evalJs(`(() => {
  const b = document.querySelector('button.tree-item[title="home/recipe.md"]');
  if (!b) return "no note";
  const r = b.getBoundingClientRect();
  const x = r.x + r.width / 2, y = r.y + r.height / 2;
  const t = new Touch({ identifier: 1, target: b, clientX: x, clientY: y, pageX: x, pageY: y });
  b.dispatchEvent(new TouchEvent("touchstart", { bubbles: true, cancelable: true, touches: [t], targetTouches: [t], changedTouches: [t] }));
  window.__lpPos = { x, y };
  return "started";
})()`);
check("long-press touchstart dispatched", lp === "started", lp);
await sleep(700); // > LONG_PRESS_MS(450)
const lifted = await evalJs(`!!document.querySelector(".drag-ghost")`);
check("note lifted (ghost visible)", lifted);
const lpEnd = await evalJs(`(() => {
  const b = document.querySelector('button.tree-item[title="home/recipe.md"]');
  const { x, y } = window.__lpPos;
  const t = new Touch({ identifier: 1, target: b, clientX: x, clientY: y, pageX: x, pageY: y });
  b.dispatchEvent(new TouchEvent("touchend", { bubbles: true, cancelable: true, touches: [], targetTouches: [], changedTouches: [t] }));
  return true;
})()`);
void lpEnd;
await sleep(300);
const lpMenu = await evalJs(`Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).map(b => b.textContent.trim())`);
check("release without move -> note menu", Array.isArray(lpMenu) && lpMenu.includes("Move to…") && lpMenu.includes("New folder here") && lpMenu.includes("Delete note"), JSON.stringify(lpMenu));

// ---- 5b. note menu "New folder here" -> create_folder in the note's parent dir ----
const nfHere = await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).find(x => x.textContent.trim() === "New folder here");
  if (!b) return "no item";
  window.prompt = () => "nf-test";
  b.click();
  return "clicked";
})()`);
await sleep(400);
const nfArgs = await evalJs(`(() => {
  const rs = window.__invokeArgs.filter(a => a.cmd === "create_folder");
  return rs.length ? rs[rs.length - 1].args : null;
})()`);
check("note menu 'New folder here' -> create_folder home/nf-test", nfHere === "clicked" && nfArgs && nfArgs.path === "home/nf-test", JSON.stringify(nfArgs));

// ---- 5c. right-click anywhere else in the panel (top row) -> root menu;
//      right-click on an input is not intercepted (native copy/paste menu) ----
const padClick = await evalJs(`(() => {
  const pad = document.querySelector(".side-top");
  if (!pad) return "no pad";
  const r = pad.getBoundingClientRect();
  pad.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: r.x + 3, clientY: r.y + 3 }));
  return "dispatched";
})()`);
await sleep(200);
const rootMenu2 = await evalJs(`Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).map(b => b.textContent.trim())`);
check("panel background right-click -> root menu (New folder)", padClick === "dispatched" && Array.isArray(rootMenu2) && rootMenu2.includes("New folder"), JSON.stringify(rootMenu2));

const inputClick = await evalJs(`(() => {
  document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
  const inp = document.querySelector(".sidebar input");
  if (!inp) return "no input";
  const r = inp.getBoundingClientRect();
  const ev = new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: r.x + 5, clientY: r.y + 5 });
  inp.dispatchEvent(ev);
  return ev.defaultPrevented ? "prevented" : "native";
})()`);
await sleep(200);
const menuAfterInput = await evalJs(`!!document.querySelector(".ctx-menu")`);
check("input right-click not intercepted", inputClick === "native" && !menuAfterInput, `${inputClick} menu=${menuAfterInput}`);

// ---- 5d. folder drag&drop: empty-folder -> home; onto itself is a no-op;
//      a note dropped on its own folder goes to the vault root ----
const fdnd = await evalJs(`(() => {
  const src = Array.from(document.querySelectorAll("summary.tree-dir")).find(s => s.querySelector(".dir-name")?.textContent === "empty-folder");
  const dst = document.querySelector('li[data-drop-dir="home"]');
  if (!src || !dst) return "elements missing: src=" + !!src + " dst=" + !!dst;
  const dt = new DataTransfer();
  src.dispatchEvent(new DragEvent("dragstart", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("dragover", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: dt }));
  return "dispatched";
})()`);
await sleep(600);
const fdndArgs = await evalJs(`(() => {
  const rs = window.__invokeArgs.filter(a => a.cmd === "rename_folder");
  return rs.length ? rs[rs.length - 1].args : null;
})()`);
check("folder dnd -> rename_folder empty-folder -> home/empty-folder", fdnd === "dispatched" && fdndArgs && fdndArgs.oldPath === "empty-folder" && fdndArgs.newPath === "home/empty-folder", JSON.stringify(fdndArgs));

const selfBefore = await evalJs(`window.__invokeArgs.filter(a => a.cmd === "rename_folder").length`);
await evalJs(`(() => {
  const src = Array.from(document.querySelectorAll("summary.tree-dir")).find(s => s.querySelector(".dir-name")?.textContent === "home");
  const dst = document.querySelector('li[data-drop-dir="home"]');
  if (!src || !dst) return;
  const dt = new DataTransfer();
  src.dispatchEvent(new DragEvent("dragstart", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("dragover", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: dt }));
})()`);
await sleep(400);
const selfAfter = await evalJs(`window.__invokeArgs.filter(a => a.cmd === "rename_folder").length`);
check("folder dropped on itself -> no rename_folder", selfAfter === selfBefore, `before=${selfBefore} after=${selfAfter}`);

const ownDrop = await evalJs(`(() => {
  const src = document.querySelector('button.tree-item[title="home/recipe.md"]');
  const dst = document.querySelector('li[data-drop-dir="home"]');
  if (!src || !dst) return "elements missing: src=" + !!src + " dst=" + !!dst;
  const dt = new DataTransfer();
  src.dispatchEvent(new DragEvent("dragstart", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("dragover", { bubbles: true, cancelable: true, dataTransfer: dt }));
  dst.dispatchEvent(new DragEvent("drop", { bubbles: true, cancelable: true, dataTransfer: dt }));
  return "dispatched";
})()`);
await sleep(600);
const ownArgs = await evalJs(`(() => {
  const rs = window.__invokeArgs.filter(a => a.cmd === "rename_note");
  return rs.length ? rs[rs.length - 1].args : null;
})()`);
check("note dropped on its own folder -> vault root (recipe.md)", ownDrop === "dispatched" && ownArgs && ownArgs.newPath === "recipe.md", JSON.stringify(ownArgs));

// ---- 6. edge swipes: close (left swipe in sidebar) then open (right swipe from left edge) ----
const closed = await evalJs(`(() => {
  // NOT on a note row: rows have their own left-swipe (rename/delete)
  const target = document.querySelector(".sidebar .side-top") || document.querySelector(".sidebar .tree-dir");
  if (!target) return "no sidebar target";
  const t1 = new Touch({ identifier: 2, target, clientX: 100, clientY: 300, pageX: 100, pageY: 300 });
  target.dispatchEvent(new TouchEvent("touchstart", { bubbles: true, cancelable: true, touches: [t1], targetTouches: [t1], changedTouches: [t1] }));
  const t2 = new Touch({ identifier: 2, target, clientX: 10, clientY: 300, pageX: 10, pageY: 300 });
  target.dispatchEvent(new TouchEvent("touchend", { bubbles: true, cancelable: true, touches: [], targetTouches: [], changedTouches: [t2] }));
  return true;
})()`);
void closed;
await sleep(300);
const sidebarAfterClose = await evalJs(`(() => {
  const s = document.querySelector(".sidebar");
  if (!s) return true; // legacy: unmounted
  const r = s.getBoundingClientRect();
  return r.right <= 1 && getComputedStyle(s).opacity === "0";
})()`);
check("swipe left in sidebar closes it (slides off-screen)", closed === true && sidebarAfterClose, `sidebar=${JSON.stringify(sidebarAfterClose)}`);

const openedSwipe = await evalJs(`(() => {
  const target = document.elementFromPoint(5, 300) || document.body;
  const t1 = new Touch({ identifier: 3, target, clientX: 5, clientY: 300, pageX: 5, pageY: 300 });
  target.dispatchEvent(new TouchEvent("touchstart", { bubbles: true, cancelable: true, touches: [t1], targetTouches: [t1], changedTouches: [t1] }));
  const t2 = new Touch({ identifier: 3, target, clientX: 150, clientY: 300, pageX: 150, pageY: 300 });
  target.dispatchEvent(new TouchEvent("touchend", { bubbles: true, cancelable: true, touches: [], targetTouches: [], changedTouches: [t2] }));
  return true;
})()`);
void openedSwipe;
await sleep(300);
const sidebarAfterOpen = await evalJs(`(() => {
  const s = document.querySelector(".sidebar");
  if (!s) return false;
  const r = s.getBoundingClientRect();
  return r.left === 0 && getComputedStyle(s).opacity === "1";
})()`);
check("swipe right from left edge opens it (slides back in)", openedSwipe === true && sidebarAfterOpen, `sidebar=${JSON.stringify(sidebarAfterOpen)}`);

// ---- 8. collapsed folders survive a restart ----
// The toggle guard used to be inverted (prev.has(path) === isOpen returned
// prev): the DOM folded natively — the collapse LOOKED like it worked — but
// the state and localStorage never followed, so every restart re-opened the
// whole tree. Collapse two folders, reload, assert they stay collapsed, then
// re-open one and assert the persisted set follows.
const persistSetup = await evalJs(`(() => {
  const sum = (name) => Array.from(document.querySelectorAll("summary.tree-dir"))
    .find(s => s.querySelector(".dir-name")?.textContent === name);
  const ef = sum("empty-folder");
  const wk = sum("work");
  if (!ef || !wk) return "no-dirs";
  ef.click(); // native details toggle -> onToggle
  wk.click();
  return {
    efOpen: ef.closest("details").open,
    wkOpen: wk.closest("details").open,
  };
})()`);
await sleep(300);
const persistLs = await evalJs(`JSON.parse(localStorage.getItem("sn.collapsedFolders") || "[]")`);
check(
  "collapsing folders closes them and records them in localStorage",
  typeof persistSetup === "object" &&
    persistSetup.efOpen === false &&
    persistSetup.wkOpen === false &&
    persistLs.includes("empty-folder") &&
    persistLs.includes("work"),
  JSON.stringify({ persistSetup, persistLs }),
);

await send("Page.reload", { ignoreCache: true });
await sleep(2500);
let treeBack = false;
for (let i = 0; i < 16; i++) {
  const st = await evalJs(`document.querySelectorAll("summary.tree-dir").length`);
  if (st >= 3) {
    treeBack = true;
    break;
  }
  await sleep(250);
}
const afterReload = await evalJs(`(() => {
  const sum = (name) => Array.from(document.querySelectorAll("summary.tree-dir"))
    .find(s => s.querySelector(".dir-name")?.textContent === name);
  const ef = sum("empty-folder");
  const wk = sum("work");
  if (!ef || !wk) return { found: false };
  return { found: true, efOpen: ef.closest("details").open, wkOpen: wk.closest("details").open };
})()`);
check("the tree is back after the reload (vault auto-reopens)", treeBack, String(treeBack));
check(
  "collapsed folders stay collapsed after a restart",
  afterReload.found === true && afterReload.efOpen === false && afterReload.wkOpen === false,
  JSON.stringify(afterReload),
);

const reopen = await evalJs(`(() => {
  const wk = Array.from(document.querySelectorAll("summary.tree-dir"))
    .find(s => s.querySelector(".dir-name")?.textContent === "work");
  if (!wk) return "no-dir";
  wk.click();
  return { wkOpen: wk.closest("details").open };
})()`);
await sleep(300);
const reopenLs = await evalJs(`JSON.parse(localStorage.getItem("sn.collapsedFolders") || "[]")`);
check(
  "re-opening a folder removes it from the persisted set",
  typeof reopen === "object" && reopen.wkOpen === true && !reopenLs.includes("work"),
  JSON.stringify({ reopen, reopenLs }),
);

// ---- 9. the rail glyph (0.7.3): the bidirectional arrow "move panel
// there-and-back" — the single chevron read as a bare direction, not a toggle.
const railD = await evalJs(`(() => {
  const p = document.querySelector(".side-rail svg path");
  return p ? p.getAttribute("d") : null;
})()`);
check("the notes-list rail shows the ⇄ (move-horizontal) glyph", !!railD && String(railD).includes("M2 12h20"), String(railD));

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
console.log(fail ? `\n${fail} FAILURES` : "all tree checks pass");
process.exit(fail ? 1 : 0);
