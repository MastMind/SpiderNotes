// Browser-level check for two phone-layout bugs (reported after 0.7.0):
//
// 1. A pdf reference with a long file name stretches the note: the card's
//    intrinsic (max-content) width feeds the CodeMirror line, the .cm-content
//    flex item and the editor column, so the WHOLE note text ends up wider
//    than the screen and a horizontal scroll appears. The widget must never
//    inflate the page: the card is capped at the editor width and the name
//    is ellipsized.
//
// 2. The settings panel's close button (the overlay X, 44px tall since the
//    0.7.0 touch-target pass) overlaps the "Rename device" pencil button in
//    the "My device" row — the panel content has to start below the X.
//
// The check runs the real bundle (vite build) in headless Chromium:
//   phase 1  phone viewport (390x844, Android UA -> the pdf CARD path):
//            no horizontal scroll on the page or in the editor scroller,
//            every .cm-line inside the scroller width, the card capped,
//            the name visibly ellipsized; a full layout dump rides along
//            with the failures so the offending element is identifiable.
//   phase 2  same phone session: swipe the notes list open, open the
//            settings panel (gear), assert the close X and the rename
//            pencil do not intersect and the X is inside the panel.
//   phase 3  desktop viewport (1280x800, desktop UA -> the <embed> path):
//            the same no-overflow sanity.
//
// Requires: chromium on PATH and a fresh `vite build` (app/dist).
// Run: node app/scripts/check-phone-layout.mjs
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

// a name long enough that its max-content width (~700px) dwarfs the phone
// viewport (390px) — the exact shape that used to stretch the note
const LONG =
  "an-unreasonably-long-pdf-file-name-without-a-single-space-anywhere-at-all.pdf";
const DOC = [
  "# layout",
  "",
  "Ordinary note text that must wrap inside the viewport and never stretch past the screen edge, even with a wide pdf widget on the page.",
  "",
  `![d](${LONG})`,
  "",
  "Text after the widget still wraps normally at the viewport width.",
  "",
].join("\n");

const hlc = { ms: 1, counter: 0, device: "local" };
const NOTE_UUID = "lay00000-0000-0000-0000-000000000001";
const notesList = [
  {
    uuid: NOTE_UUID,
    path: "layout.md",
    hlc,
    hash: "",
    deleted: false,
    title: "layout",
    preview: "layout",
  },
];

const MOCK = `
window.__errs = [];
window.addEventListener("error", (e) => window.__errs.push(String(e.message) + " @@ " + String((e.error && e.error.stack) || "").split("\\n").slice(0, 4).join(" | ")));
window.addEventListener("unhandledrejection", (e) => window.__errs.push("rej: " + String(e.reason)));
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
                 device_name: "Mock phone", notes: notesList, peers: [],
                 folders: [], media_port: 9 };
      case "list_notes": return notesList;
      case "list_folders": return [];
      case "read_note":
        return { uuid: "${NOTE_UUID}", path: "layout.md", content: DOC,
                 hlc, deleted: false };
      case "save_note": return { uuid: "${NOTE_UUID}", path: args.path, hlc, hash: "", deleted: false };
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
      case "get_sync_log": return [];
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
await new Promise((r) => server.listen(8135, r));

spawn("pkill", ["-f", "remote-debugging-port=9235"], { stdio: "ignore" });
await new Promise((r) => setTimeout(r, 800));

const chrome = spawn("chromium", [
  "--headless=new", "--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage",
  "--remote-debugging-port=9235", "--window-size=1280,800", "about:blank",
], { stdio: ["ignore", "pipe", "pipe"] });
chrome.stderr.on("data", () => {});

let targets = null;
for (let i = 0; i < 40; i++) {
  await new Promise((r) => setTimeout(r, 500));
  try {
    targets = await (await fetch("http://127.0.0.1:9235/json")).json();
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

const ANDROID_UA =
  "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.6478.122 Mobile Safari/537.36";
const DESKTOP_UA =
  "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.6478.122 Safari/537.36";

// the full layout chain of the editor — dumped with the failures so the
// offending element is identifiable without re-running
const DUMP = `(() => {
  const r = (sel) => {
    const e = document.querySelector(sel);
    if (!e) return null;
    const b = e.getBoundingClientRect();
    return { w: Math.round(b.width), sw: e.scrollWidth, cw: e.clientWidth };
  };
  const sc = document.querySelector(".cm-scroller");
  return {
    innerWidth: window.innerWidth,
    docScrollW: document.documentElement.scrollWidth,
    editor: r(".editor"),
    cmEditor: r(".cm-editor"),
    scroller: sc ? { cw: sc.clientWidth, sw: sc.scrollWidth } : null,
    content: r(".cm-content"),
    lineWs: Array.from(document.querySelectorAll(".cm-line")).map((l) => Math.round(l.getBoundingClientRect().width)),
    pdfWrap: r(".md-pdf-wrap"),
    pdfCard: r(".md-pdf-card"),
    pdfName: r(".md-pdf-name"),
  };
})()`;

// open the notes list on a phone: a right swipe anywhere (the App listens
// on window touchstart/touchend)
const swipeOpen = () =>
  evalJs(`(() => {
    const mk = (x) => new Touch({ identifier: 5, target: document.body, clientX: x, clientY: 400, pageX: x, pageY: 400 });
    document.body.dispatchEvent(new TouchEvent("touchstart", { bubbles: true, cancelable: true, touches: [mk(80)], targetTouches: [mk(80)], changedTouches: [mk(80)] }));
    document.body.dispatchEvent(new TouchEvent("touchend", { bubbles: true, cancelable: true, touches: [], targetTouches: [], changedTouches: [mk(300)] }));
    return "swiped";
  })()`);

const openVault = () =>
  evalJs(`(() => {
    const b = Array.from(document.querySelectorAll("button")).find(b => /open.*vault/i.test(b.textContent));
    if (b) b.click();
    return "clicked";
  })()`);

await send("Runtime.enable");

// ---- phase 1: phone viewport, Android UA (the pdf CARD path) ----
await send("Emulation.setUserAgentOverride", { userAgent: ANDROID_UA });
await send("Emulation.setDeviceMetricsOverride", {
  width: 390, height: 844, deviceScaleFactor: 1, mobile: true,
});
await send("Page.navigate", { url: "http://127.0.0.1:8135/" });
await sleep(2500);
await openVault();
await sleep(800);
await swipeOpen();
await sleep(600);
let rowClicked = "no-row";
for (let i = 0; i < 8; i++) {
  const st = await evalJs(`(() => {
    const n = document.querySelector('button.tree-item[title="layout.md"]');
    if (n) { n.click(); return "clicked"; }
    return document.querySelector(".cm-content") ? "editor" : "nothing";
  })()`);
  if (st === "clicked") { rowClicked = "clicked"; break; }
  if (st === "editor") { rowClicked = "editor"; break; }
  await sleep(300);
}
await sleep(1200);

const d1 = await evalJs(DUMP);
console.log("phase 1 dump:", JSON.stringify(d1));
check("phase 1: the note opened (check is not vacuous)", rowClicked !== "no-row", String(rowClicked));
check(
  "phase 1: no horizontal scroll on the page",
  d1.docScrollW <= d1.innerWidth + 1,
  `docScrollW=${d1.docScrollW} innerWidth=${d1.innerWidth}`,
);
check(
  "phase 1: no horizontal scroll inside the editor",
  d1.scroller && d1.scroller.sw <= d1.scroller.cw + 1,
  JSON.stringify(d1.scroller),
);
check(
  "phase 1: .cm-content fits the scroller",
  d1.content && d1.scroller && d1.content.w <= d1.scroller.cw + 1,
  `content=${JSON.stringify(d1.content)} scroller=${JSON.stringify(d1.scroller)}`,
);
check(
  "phase 1: every note line fits the scroller (the text is not stretched past the screen)",
  d1.lineWs.length > 0 && d1.lineWs.every((w) => w <= (d1.scroller?.cw ?? 0) + 1),
  JSON.stringify(d1.lineWs),
);
check(
  "phase 1: the pdf card fits the scroller",
  d1.pdfCard && d1.scroller && d1.pdfCard.w <= d1.scroller.cw + 1,
  `card=${JSON.stringify(d1.pdfCard)} scroller=${JSON.stringify(d1.scroller)}`,
);
check(
  "phase 1: the long name is ellipsized inside the card (not widening it)",
  d1.pdfName && d1.pdfName.sw > d1.pdfName.cw,
  JSON.stringify(d1.pdfName),
);

// ---- phase 2: the settings panel — the close X vs the rename pencil ----
await swipeOpen();
await sleep(600);
const sidebarOpen = await evalJs(`!!document.querySelector(".sidebar.open")`);
const gear = await evalJs(`(() => {
  const b = document.querySelector('button[title="Network & log"]');
  if (!b) return "no-gear";
  b.click();
  return "clicked";
})()`);
await sleep(700);
const p2 = await evalJs(`(() => {
  const panel = document.querySelector(".panel");
  const x = document.querySelector(".close-panel");
  const pencil = document.querySelector('button[title="Rename device"]');
  const diag = {
    gears: document.querySelectorAll('button[title="Network & log"]').length,
    sidebar: !!document.querySelector(".sidebar"),
    cmContent: !!document.querySelector(".cm-content"),
    welcome: !!Array.from(document.querySelectorAll("button")).find(b => /open.*vault/i.test(b.textContent)),
    errs: window.__errs,
    ls: { vault: localStorage.getItem("sn.vaultPath"), last: localStorage.getItem("sn.lastNote"), sb: localStorage.getItem("sn.showSidebar") },
  };
  if (!panel || !x || !pencil) return { found: false, diag, panel: !!panel, x: !!x, pencil: !!pencil };
  const pr = panel.getBoundingClientRect();
  const xr = x.getBoundingClientRect();
  const kr = pencil.getBoundingClientRect();
  const inter = !(xr.right <= kr.left || kr.right <= xr.left || xr.bottom <= kr.top || kr.bottom <= xr.top);
  return {
    found: true,
    diag,
    xDisplay: getComputedStyle(x).display,
    intersects: inter,
    x: { l: Math.round(xr.left), t: Math.round(xr.top), r: Math.round(xr.right), b: Math.round(xr.bottom) },
    pencil: { l: Math.round(kr.left), t: Math.round(kr.top), r: Math.round(kr.right), b: Math.round(kr.bottom) },
    xInsidePanel: xr.left >= pr.left - 1 && xr.right <= pr.right + 1 && xr.top >= pr.top - 1 && xr.bottom <= pr.bottom + 1,
    docScrollW: document.documentElement.scrollWidth,
    innerWidth: window.innerWidth,
  };
})()`);
console.log("phase 2 dump:", JSON.stringify(p2));
check("phase 2: the notes list opened (swipe)", sidebarOpen === true, String(sidebarOpen));
check("phase 2: the gear opened the settings panel", gear === "clicked" && p2.found && p2.xDisplay !== "none", `gear=${gear} ${JSON.stringify(p2.found ? p2 : p2.diag)}`);
check(
  "phase 2: the close X does NOT overlap the rename pencil",
  p2.found && p2.intersects === false,
  `x=${JSON.stringify(p2.x)} pencil=${JSON.stringify(p2.pencil)}`,
);
check("phase 2: the close X is inside the panel", p2.found && p2.xInsidePanel === true, JSON.stringify(p2.x));
check(
  "phase 2: no horizontal scroll with the panel open",
  p2.found && p2.docScrollW <= p2.innerWidth + 1,
  `docScrollW=${p2.docScrollW}`,
);

// ---- phase 3: desktop viewport (the <embed> path) — no-overflow sanity ----
await send("Emulation.setUserAgentOverride", { userAgent: DESKTOP_UA });
await send("Emulation.setDeviceMetricsOverride", {
  width: 1280, height: 800, deviceScaleFactor: 1, mobile: false,
});
await send("Page.reload", { ignoreCache: true });
await sleep(3000);
// the note restores itself (sn.lastNote); if the vault or the note did not
// come back on their own, drive the welcome screen / the row
for (let i = 0; i < 10; i++) {
  const st = await evalJs(`(() => {
    if (document.querySelector(".cm-content")) return "editor";
    const w = Array.from(document.querySelectorAll("button")).find(b => /open.*vault/i.test(b.textContent));
    if (w) { w.click(); return "welcome-clicked"; }
    const n = document.querySelector('button.tree-item[title="layout.md"]');
    if (n) { n.click(); return "row-clicked"; }
    return "nothing";
  })()`);
  if (st === "editor") break;
  await sleep(500);
}
await sleep(1000);
const d3 = await evalJs(DUMP);
const d3diag = await evalJs(`({ errs: window.__errs, ls: { vault: localStorage.getItem("sn.vaultPath"), last: localStorage.getItem("sn.lastNote") } })`);
console.log("phase 3 dump:", JSON.stringify(d3), JSON.stringify(d3diag));
check(
  "phase 3 (desktop): no horizontal scroll on the page",
  d3.docScrollW <= d3.innerWidth + 1,
  `docScrollW=${d3.docScrollW} innerWidth=${d3.innerWidth}`,
);
check(
  "phase 3 (desktop): no horizontal scroll inside the editor",
  d3.scroller && d3.scroller.sw <= d3.scroller.cw + 1,
  JSON.stringify(d3.scroller),
);
check(
  "phase 3 (desktop): every note line fits the scroller",
  d3.lineWs.length > 0 && d3.lineWs.every((w) => w <= (d3.scroller?.cw ?? 0) + 1),
  JSON.stringify(d3.lineWs),
);

ws.close();
chrome.kill();
server.close();
if (fail) {
  console.error(`\n${fail} check(s) FAILED`);
  process.exit(1);
}
console.log("\nall phone-layout checks passed");
process.exit(0);