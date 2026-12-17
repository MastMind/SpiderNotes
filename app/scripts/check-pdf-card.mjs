// Browser-level check for the PDF card path (0.7.0): on non-WebKit webviews
// (Windows WebView2, Android) a `![](*.pdf)` reference renders a clickable
// card instead of an <embed>; clicking it opens the file's loopback media
// URL in the system browser, whose PDF viewer renders the document and
// offers save/share. This is the fix for "the card did nothing on click":
// the old flow invoked opener open_path, which the desktop capability does
// not allow (opener:default has no allow-open-path) and the Android bridge
// does not speak (URLs only) — and an empty catch hid both failures.
//
// The check runs the real bundle (vite build) in headless Chromium with a
// mocked Tauri IPC, in BOTH UA regimes:
//   1. desktop UA -> WebKit inline path: an <embed> per pdf reference, no cards
//   2. Android UA -> card path: cards (icon + file name), no <embed>;
//      clicking a .assets/ pdf invokes opener open_url with the loopback
//      media URL; a pdf OUTSIDE .assets shows a VISIBLE error in the card
//      and opens nothing (the media server only serves .assets — a URL
//      pointing elsewhere would 404 in the browser).
//
// Requires: chromium on PATH and a fresh `vite build` (app/dist).
// Run: node app/scripts/check-pdf-card.mjs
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

// a note with one servable pdf (under .assets) and one outside it
const DOC = [
  "# pdf",
  "",
  "![](doc.pdf)",
  "",
  "![](.assets/scan.pdf)",
  "",
].join("\n");

const hlc = { ms: 1, counter: 0, device: "local" };
const NOTE_UUID = "pdf00000-0000-0000-0000-000000000001";
const notesList = [
  {
    uuid: NOTE_UUID,
    path: "pdf.md",
    hlc,
    hash: "",
    deleted: false,
    title: "pdf",
    preview: "pdf",
  },
];

// the mock IPC (same shape as check-csp.mjs); media_port 9 is a closed port —
// the URL is only inspected, never fetched. open_url calls are recorded.
const MOCK = `
window.__opens = [];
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
        return { uuid: "${NOTE_UUID}", path: "pdf.md", content: DOC,
                 hlc, deleted: false };
      case "save_note": return { uuid: "${NOTE_UUID}", path: args.path, hlc, hash: "", deleted: false };
      case "plugin:opener|open_url": window.__opens.push(args && args.url); return null;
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
await new Promise((r) => server.listen(8133, r));

spawn("pkill", ["-f", "remote-debugging-port=9233"], { stdio: "ignore" });
await new Promise((r) => setTimeout(r, 800));

const chrome = spawn("chromium", [
  "--headless=new", "--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage",
  "--remote-debugging-port=9233", "--window-size=1280,800", "about:blank",
], { stdio: ["ignore", "pipe", "pipe"] });
chrome.stderr.on("data", () => {});

let targets = null;
for (let i = 0; i < 40; i++) {
  await new Promise((r) => setTimeout(r, 500));
  try {
    targets = await (await fetch("http://127.0.0.1:9233/json")).json();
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

// Open the vault (welcome-screen button; the mock returns the vault for any
// path) and wait for the editor. `clickRow` is the phase-1 fallback: a fresh
// profile has no sn.lastNote, so the note must be clicked open. Phase 2 must
// come up BY ITSELF (the sn.lastNote restore) — clicking there would mask a
// broken restore, so no row click is allowed.
const openVaultWait = async (clickRow) => {
  await evalJs(`(() => {
    const b = Array.from(document.querySelectorAll("button")).find(b => /open.*vault/i.test(b.textContent));
    if (b) b.click();
    return "clicked";
  })()`);
  for (let i = 0; i < 16; i++) {
    await sleep(250);
    const st = await evalJs(`(() => {
      if (document.querySelector(".cm-content")) return "editor";
      return document.querySelector('button.tree-item[title="pdf.md"]') ? "row" : "nothing";
    })()`);
    if (st === "editor") return "editor";
    if (st === "row" && clickRow) {
      await evalJs(`(() => {
        const n = document.querySelector('button.tree-item[title="pdf.md"]');
        if (n) n.click();
        return "clicked-row";
      })()`);
      await sleep(1500);
      const has = await evalJs(`!!document.querySelector(".cm-content")`);
      return has ? "clicked-row" : "row-click-failed";
    }
  }
  return clickRow ? "timeout" : "no-restore";
};

await send("Runtime.enable");
await send("Page.navigate", { url: "http://127.0.0.1:8133/" });
await sleep(2500);

// ---- phase 1: desktop UA -> WebKit inline path (embeds, no cards) ----
const p1 = await openVaultWait(true);
await sleep(1000);
const s1 = await evalJs(`(() => ({
  embeds: document.querySelectorAll("embed.md-pdf").length,
  cards: document.querySelectorAll(".md-pdf-card").length,
}))()`);
check("phase 1: the note opened (check is not vacuous)", p1 === "clicked-row" || p1 === "editor", String(p1));
check("phase 1 (desktop UA): both pdfs render as <embed>", s1.embeds === 2, JSON.stringify(s1));
check("phase 1 (desktop UA): no cards", s1.cards === 0, JSON.stringify(s1));

// ---- phase 2: Android UA -> card path ----
const ANDROID_UA =
  "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.6478.122 Mobile Safari/537.36";
await send("Emulation.setUserAgentOverride", { userAgent: ANDROID_UA });
await send("Page.reload", { ignoreCache: true });
await sleep(2500);
const p2 = await openVaultWait(false);
await sleep(1000);
const s2 = await evalJs(`(() => {
  const cards = Array.from(document.querySelectorAll(".md-pdf-card"));
  return {
    embeds: document.querySelectorAll("embed.md-pdf").length,
    cards: cards.length,
    names: cards.map(c => c.querySelector(".md-pdf-name")?.textContent ?? null),
    icons: cards.filter(c => c.querySelector(".md-pdf-ico svg")).length,
    ua: navigator.userAgent.slice(0, 40),
  };
})()`);
check("phase 2: the note reopened on its own (sn.lastNote restore)", p2 === "editor", String(p2));
check("phase 2 (Android UA): both pdfs render as cards", s2.cards === 2, JSON.stringify(s2));
check("phase 2 (Android UA): no <embed> (the card path is really active)", s2.embeds === 0);
check("phase 2: each card shows an icon", s2.icons === 2, String(s2.icons));
check(
  "phase 2: cards show the file names",
  JSON.stringify(s2.names) === JSON.stringify(["doc.pdf", "scan.pdf"]),
  JSON.stringify(s2.names),
);

// click the .assets card -> opener open_url with the loopback media URL
await evalJs(`(() => {
  const cards = Array.from(document.querySelectorAll(".md-pdf-card"));
  const c = cards.find(c => c.querySelector(".md-pdf-name")?.textContent === "scan.pdf");
  if (c) c.click();
  return c ? "clicked" : "not-found";
})()`);
await sleep(600);
const o1 = await evalJs("window.__opens");
check(
  "phase 2: clicking the .assets pdf invokes open_url with the loopback URL",
  JSON.stringify(o1) === JSON.stringify(["http://127.0.0.1:9/scan.pdf"]),
  JSON.stringify(o1),
);

// click the outside-.assets card -> VISIBLE error, nothing opened
const e1 = await evalJs(`(() => {
  const cards = Array.from(document.querySelectorAll(".md-pdf-card"));
  const c = cards.find(c => c.querySelector(".md-pdf-name")?.textContent === "doc.pdf");
  if (!c) return { found: false };
  c.click();
  return {
    found: true,
    err: c.classList.contains("md-pdf-card-err"),
    text: c.querySelector(".md-pdf-name")?.textContent ?? null,
  };
})()`);
await sleep(300);
const o2 = await evalJs("window.__opens");
check("phase 2: the outside-.assets card shows a visible error", e1.found && e1.err, JSON.stringify(e1));
check(
  "phase 2: the error names the reason",
  e1.text === "outside .assets — no direct link",
  String(e1.text),
);
check("phase 2: the outside-.assets card opens nothing", o2.length === 1, JSON.stringify(o2));

// the error state reverts to the file name after a moment
await sleep(2600);
const e2 = await evalJs(`(() => {
  const c = Array.from(document.querySelectorAll(".md-pdf-card"))
    .find(c => c.title.endsWith("doc.pdf"));
  return {
    err: c ? c.classList.contains("md-pdf-card-err") : null,
    text: c?.querySelector(".md-pdf-name")?.textContent ?? null,
  };
})()`);
check(
  "phase 2: the error state reverts to the file name",
  e2.err === false && e2.text === "doc.pdf",
  JSON.stringify(e2),
);

ws.close();
chrome.kill();
server.close();
if (fail) {
  console.error(`\n${fail} check(s) FAILED`);
  process.exit(1);
}
console.log("\nall PDF-card checks passed");
process.exit(0);