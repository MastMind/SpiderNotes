// Browser-level check for the media "Download…" menu (0.7.0): right-click
// (desktop) or a still long-press (touch) on an image / video / audio / PDF
// widget in the note editor opens a small menu with one item — save a copy
// of the file through the native save dialog (Rust `save_media_as`). A
// cancelled dialog is silent; a failed copy surfaces in the app's error
// strip (the widget layer reports through the window-level "sn-error"
// event). Remote (http/data/blob) references get NO menu — the native
// context menu stays.
//
// The check runs the real bundle (vite build) in headless Chromium with a
// mocked Tauri IPC: save_media_as is recorded per src and answers
// success / cancel (null) / failure (reject) per file name.
//
// Requires: chromium on PATH and a fresh `vite build` (app/dist).
// Run: node app/scripts/check-download-menu.mjs
import { readFileSync } from "node:fs";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { extname } from "node:path";
import path from "node:path";
import { fileURLToPath } from "node:url";

const appDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const DIST = path.join(appDir, "dist");
try {
  readFileSync(path.join(DIST, "index.html"));
} catch {
  console.error("dist/ not found — run `corepack pnpm build` in app/ first");
  process.exit(2);
}

// a note with one of every reference shape the menu must handle
const DOC = [
  "# media",
  "",
  "![pic](pic.png)",
  "",
  "![remote](https://example.com/x.png)",
  "",
  "![](cancel.png)",
  "",
  "![](missing.png)",
  "",
  "![scan](.assets/scan.pdf)",
  "",
  "![vid](clip.mp4)",
  "",
].join("\n");

const hlc = { ms: 1, counter: 0, device: "local" };
const NOTE_UUID = "dl00000-0000-0000-0000-000000000001";
const notesList = [
  {
    uuid: NOTE_UUID,
    path: "media.md",
    hlc,
    hash: "",
    deleted: false,
    title: "media",
    preview: "media",
  },
];

// the mock IPC (same shape as check-pdf-card.mjs). save_media_as records
// every call: pic.png succeeds, cancel.png returns null (the user
// cancelled), missing.png rejects (the core could not resolve it).
const MOCK = `
window.__saves = [];
const hlc = ${JSON.stringify(hlc)};
const notesList = ${JSON.stringify(notesList)};
const DOC = ${JSON.stringify(DOC)};
window.__TAURI_INTERNALS__ = {
  invoke: async (cmd, args) => {
    switch (cmd) {
      case "vault_status": return null;
      case "default_vault_path": return "/mock/vault";
      case "plugin:dialog|open": return "/mock/picked-vault";
      case "open_vault":
        return { path: "/mock/vault", p2p_port: 8788, device_id: "localdev",
                 device_name: "mock", notes: notesList, peers: [],
                 folders: [], media_port: 9 };
      case "list_notes": return notesList;
      case "list_folders": return [];
      case "read_note":
        return { uuid: "${NOTE_UUID}", path: "media.md", content: DOC,
                 hlc, deleted: false };
      case "save_note": return { uuid: "${NOTE_UUID}", path: args.path, hlc, hash: "", deleted: false };
      case "save_media_as": {
        const s = args && args.src;
        window.__saves.push(s);
        if (s === "missing.png") throw new Error("media not found: missing.png");
        return s === "cancel.png" ? null : "/mock/out/" + s;
      }
      case "search_notes": return [];
      case "backlinks": return [];
      case "all_tags": return [];
      case "notes_with_tag": return [];
      case "device_info": return { id: "localdev", name: "mock" };
      case "list_peers": return [];
      case "list_trusted": return [];
      case "p2p_settings": return { autosync_secs: 30, p2p_port: 8788, p2p_port_setting: 8788, p2p_running: true, last_sync: 1700000000 };
      case "server_sync_status": return { enabled: false, connected: false, status: "server sync is off" };
      case "sync_all": return [];
      case "list_conflicts": return [];
      case "asset_report": return { orphans: [], total_bytes: 0 };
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
window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
`;

const MIME = {
  ".html": "text/html",
  ".js": "text/javascript",
  ".css": "text/css",
  ".woff2": "font/woff2",
  ".png": "image/png",
  ".svg": "image/svg+xml",
};
const BINARY = new Set([".woff2", ".png"]);

const server = createServer((req, res) => {
  let p = req.url.split("?")[0];
  if (p === "/") p = "/index.html";
  try {
    if (p === "/__mock.js") {
      res.writeHead(200, { "Content-Type": "text/javascript" });
      res.end(MOCK);
      return;
    }
    const body = readFileSync(
      path.join(DIST, p),
      BINARY.has(extname(p)) ? undefined : "utf8",
    );
    if (p === "/index.html") {
      // external classic script BEFORE the module bundle: the mock is in
      // place before any app code runs
      res.writeHead(200, { "Content-Type": "text/html" });
      res.end(
        body.replace(
          '<script type="module"',
          '<script src="/__mock.js"></script>\n    <script type="module"',
        ),
      );
      return;
    }
    res.writeHead(200, { "Content-Type": MIME[extname(p)] || "application/octet-stream" });
    res.end(body);
  } catch {
    res.writeHead(404);
    res.end("not found");
  }
});
await new Promise((r) => server.listen(8134, r));

spawn("pkill", ["-f", "remote-debugging-port=9234"], { stdio: "ignore" });
await new Promise((r) => setTimeout(r, 800));

const chrome = spawn("chromium", [
  "--headless=new", "--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage",
  "--remote-debugging-port=9234", "--window-size=1280,800", "about:blank",
], { stdio: ["ignore", "pipe", "pipe"] });
chrome.stderr.on("data", () => {});

let targets = null;
for (let i = 0; i < 40; i++) {
  await new Promise((r) => setTimeout(r, 500));
  try {
    targets = await (await fetch("http://127.0.0.1:9234/json")).json();
    if (targets.some((t) => t.type === "page")) break;
  } catch {}
}
if (!targets) {
  console.error("chromium did not start");
  process.exit(2);
}
const page = targets.find((t) => t.type === "page");
const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise((r, j) => { ws.onopen = r; ws.onerror = () => j(new Error("ws error")); });

let idc = 0;
const pending = new Map();
ws.onmessage = (m) => {
  const msg = JSON.parse(m.data);
  if (msg.id && pending.has(msg.id)) {
    pending.get(msg.id)(msg);
    pending.delete(msg.id);
  }
};
const send = (method, params = {}) =>
  new Promise((res) => {
    const id = ++idc;
    pending.set(id, res);
    ws.send(JSON.stringify({ id, method, params }));
  });
const evalJs = (expression) =>
  send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true }).then(
    (m) => m.result?.result?.value,
  );
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

let fail = 0;
const check = (label, cond, extra = "") => {
  console.log(`${cond ? "ok  " : "FAIL"} ${label}${extra ? ` — ${extra}` : ""}`);
  if (!cond) fail++;
};

// helpers run inside the page -------------------------------------------
const menuState = () =>
  evalJs(`(() => {
    const menus = Array.from(document.querySelectorAll(".ctx-menu"));
    return {
      count: menus.length,
      titles: menus.map(m => m.querySelector(".ctx-title")?.textContent ?? null),
      items: menus.map(m => Array.from(m.querySelectorAll(".ctx-item")).map(b => b.textContent.trim())),
      inViewport: menus.every(m => {
        const r = m.getBoundingClientRect();
        return r.left >= 0 && r.top >= 0 && r.right <= window.innerWidth && r.bottom <= window.innerHeight;
      }),
    };
  })()`);

// dispatch a contextmenu on the widget wrap; returns whether the event was
// cancelled (preventDefault — the native menu is replaced by ours)
const ctxMenu = (selector) =>
  evalJs(`(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return "no-el";
    return el.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 120, clientY: 120 }));
  })()`);

const longPress = (selector) =>
  evalJs(`(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return "no-el";
    const t = new Touch({ identifier: 7, target: el, clientX: 140, clientY: 140, pageX: 140, pageY: 140 });
    el.dispatchEvent(new TouchEvent("touchstart", { bubbles: true, cancelable: true, touches: [t], targetTouches: [t], changedTouches: [t] }));
    return "started";
  })()`);

const touchMove = (selector, dx) =>
  evalJs(`(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return "no-el";
    const t = new Touch({ identifier: 7, target: el, clientX: 140 + ${dx}, clientY: 140, pageX: 140 + ${dx}, pageY: 140 });
    el.dispatchEvent(new TouchEvent("touchmove", { bubbles: true, cancelable: true, touches: [t], targetTouches: [t], changedTouches: [t] }));
    return "moved";
  })()`);

const touchEnd = (selector) =>
  evalJs(`(() => {
    const el = document.querySelector(${JSON.stringify(selector)});
    if (!el) return "no-el";
    const t = new Touch({ identifier: 7, target: el, clientX: 140, clientY: 140, pageX: 140, pageY: 140 });
    el.dispatchEvent(new TouchEvent("touchend", { bubbles: true, cancelable: true, touches: [], targetTouches: [], changedTouches: [t] }));
    return "ended";
  })()`);

const clickDownload = () =>
  evalJs(`(() => {
    const b = Array.from(document.querySelectorAll(".ctx-menu .ctx-item")).find(x => x.textContent.trim() === "Download…");
    if (!b) return "no-item";
    b.click();
    return "clicked";
  })()`);

// open the vault and wait for the editor --------------------------------
await send("Runtime.enable");
await send("Page.navigate", { url: "http://127.0.0.1:8134/" });
await sleep(2500);
await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll("button")).find(b => /open.*vault/i.test(b.textContent));
  if (b) b.click();
  return "clicked";
})()`);
let opened = "";
for (let i = 0; i < 16; i++) {
  await sleep(250);
  const st = await evalJs(`(() => {
    if (document.querySelector(".cm-content")) return "editor";
    return document.querySelector('button.tree-item[title="media.md"]') ? "row" : "nothing";
  })()`);
  if (st === "editor") { opened = "editor"; break; }
  if (st === "row") {
    await evalJs(`(() => {
      const n = document.querySelector('button.tree-item[title="media.md"]');
      if (n) n.click();
      return "clicked-row";
    })()`);
    await sleep(1500);
    const has = await evalJs(`!!document.querySelector(".cm-content")`);
    if (has) { opened = "clicked-row"; break; }
  }
}
await sleep(1000);

// 1. every widget is rendered (the check is not vacuous) ------------------
const w = await evalJs(`(() => {
  const q = (s) => document.querySelectorAll(s).length;
  return {
    pic: q('.md-img-wrap[data-raw="pic.png"]'),
    remote: q('.md-img-wrap[data-raw=""]'),
    cancel: q('.md-img-wrap[data-raw="cancel.png"]'),
    missing: q('.md-img-wrap[data-raw="missing.png"]'),
    pdf: q('.md-pdf-wrap[data-raw=".assets/scan.pdf"]'),
    vid: q('.md-media-wrap[data-raw="clip.mp4"]'),
  };
})()`);
check("the note opened (check is not vacuous)", opened === "clicked-row" || opened === "editor", String(opened));
check(
  "all six widgets rendered (local img / remote img / cancel / missing / pdf / video)",
  w.pic === 1 && w.remote === 1 && w.cancel === 1 && w.missing === 1 && w.pdf === 1 && w.vid === 1,
  JSON.stringify(w),
);

// 2. right-click on a local image -> the menu, and the native one is
//    replaced (the contextmenu event is cancelled) ------------------------
const c1 = await ctxMenu('.md-img-wrap[data-raw="pic.png"]');
const m1 = await menuState();
check("right-click opens the media menu (event cancelled)", c1 === false, String(c1));
check(
  "one menu, titled Media, with a single Download… item, inside the viewport",
  m1.count === 1 && m1.titles[0] === "Media" && JSON.stringify(m1.items[0]) === JSON.stringify(["Download…"]) && m1.inViewport === true,
  JSON.stringify(m1),
);

// 3. a second contextmenu within the dedup window does not stack menus
//    (Android raises a synthetic contextmenu after a long-press)
const c2 = await ctxMenu('.md-img-wrap[data-raw="pic.png"]');
const m2 = await menuState();
check("repeat contextmenu within the dedup window keeps one menu", c2 === false && m2.count === 1, JSON.stringify(m2));

// 4. clicking Download… invokes save_media_as with the vault-relative src
//    and closes the menu
const d1 = await clickDownload();
await sleep(400);
const s1 = await evalJs("window.__saves");
const m3 = await menuState();
check("Download… clicked", d1 === "clicked", String(d1));
check("save_media_as invoked with the decoded vault-relative src", JSON.stringify(s1) === JSON.stringify(["pic.png"]), JSON.stringify(s1));
check("the menu closed after the click", m3.count === 0, JSON.stringify(m3));

// 5. a remote (http) reference gets NO menu — the native context menu stays
const c3 = await ctxMenu('.md-img-wrap[data-raw=""]');
const m4 = await menuState();
check("remote src: contextmenu NOT cancelled (native menu stays)", c3 === true, String(c3));
check("remote src: no media menu", m4.count === 0, JSON.stringify(m4));

// 6. long-press (touch) opens the menu too; a cancelled dialog is silent
const lp1 = await longPress('.md-img-wrap[data-raw="cancel.png"]');
await sleep(700); // > MENU_LONG_PRESS_MS(450)
const m5 = await menuState();
check("long-press touchstart opens the menu", lp1 === "started" && m5.count === 1, `${lp1} ${JSON.stringify(m5)}`);
const d2 = await clickDownload();
await sleep(400);
const s2 = await evalJs("window.__saves");
const m6 = await menuState();
const err1 = await evalJs(`document.querySelector(".error")?.textContent ?? null`);
check("long-press -> Download… invoked save_media_as", d2 === "clicked" && Array.isArray(s2) && s2[s2.length - 1] === "cancel.png", JSON.stringify(s2));
check("a cancelled dialog is silent (no error strip, menu closed)", err1 === null && m6.count === 0, `err=${JSON.stringify(err1)} menus=${m6.count}`);

// 7. a moved finger cancels the long-press (scrolling must not open menus)
const lp2 = await longPress('.md-img-wrap[data-raw="pic.png"]');
await touchMove('.md-img-wrap[data-raw="pic.png"]', 40); // > 8px slop
await sleep(700);
const m7 = await menuState();
check("moving the finger past the slop cancels the long-press", lp2 === "started" && m7.count === 0, `${lp2} ${JSON.stringify(m7)}`);

// 8. an early release cancels the long-press
const lp3 = await longPress('.md-img-wrap[data-raw="pic.png"]');
await touchEnd('.md-img-wrap[data-raw="pic.png"]');
await sleep(700);
const m8 = await menuState();
check("releasing before the delay cancels the long-press", lp3 === "started" && m8.count === 0, `${lp3} ${JSON.stringify(m8)}`);

// 9. a pointerdown outside the menu closes it
const c4 = await ctxMenu('.md-img-wrap[data-raw="pic.png"]');
await sleep(100);
await evalJs(`document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }))`);
await sleep(150);
const m9 = await menuState();
check("a tap outside closes the menu", c4 === false && m9.count === 0, `${c4} ${JSON.stringify(m9)}`);

// 10. a failed copy surfaces in the app's error strip (visible, not silent)
const lp4 = await longPress('.md-img-wrap[data-raw="missing.png"]');
await sleep(700);
const m10 = await menuState();
const d3 = await clickDownload();
await sleep(500);
const s3 = await evalJs("window.__saves");
const err2 = await evalJs(`document.querySelector(".error")?.textContent ?? null`);
check("long-press on the missing file opens the menu", lp4 === "started" && m10.count === 1, `${lp4} ${JSON.stringify(m10)}`);
check("save_media_as invoked for the missing file", d3 === "clicked" && Array.isArray(s3) && s3[s3.length - 1] === "missing.png", JSON.stringify(s3));
check(
  "the failure is VISIBLE in the error strip",
  typeof err2 === "string" && err2.includes("download failed"),
  JSON.stringify(err2),
);

ws.close();
chrome.kill();
server.close();
if (fail) {
  console.error(`\n${fail} check(s) FAILED`);
  process.exit(1);
}
console.log("\nall download-menu checks passed");
process.exit(0);