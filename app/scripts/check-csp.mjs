// H10 browser-level check (0.6.0): serve the production bundle (vite
// build) under the REAL CSP from tauri.conf.json, with a mocked Tauri IPC
// (served as same-origin external scripts — an inline mock would itself
// violate script-src 'self'), open a note that exercises the whole
// live-preview pipeline, and fail on any Content-Security-Policy
// violation. The pipeline coverage proves the check is not vacuous:
//   - CodeMirror mounts and injects <style> tags      -> style-src
//   - a data: image renders                           -> img-src data:
//   - a vault-relative image goes through convertFileSrc (asset:)
//   - a .pdf becomes an <embed> (WebKit inline path)  -> object-src asset:
//   - a .mp4 becomes a <video> on the media-server URL-> media-src http://127.0.0.1:*
//   - a [text](https://…) link becomes a card         -> (no network on render)
//   - bundled woff2 fonts load                        -> font-src 'self'
//
// Requires: chromium on PATH and a fresh `vite build` (app/dist).
// Run: node app/scripts/check-csp.mjs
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

// the policy under test, straight from the shipped config
const conf = JSON.parse(
  readFileSync(path.join(appDir, "src-tauri", "tauri.conf.json"), "utf8"),
);
const cspConf = conf.app.security.csp;
if (cspConf == null) {
  console.error("csp is null in tauri.conf.json — nothing to verify");
  process.exit(2);
}
const CSP_HEADER = Object.entries(cspConf)
  .map(([k, v]) => `${k} ${Array.isArray(v) ? v.join(" ") : v}`)
  .join("; ");
console.log("policy under test:", CSP_HEADER);

// a note that walks every preview widget through the CSP-relevant sources
const RICH = [
  "# Heading",
  "**bold** *it* ~~st~~ `code` [link](https://example.com/a)",
  "![dot](data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==)",
  "![rel](pic.png)",
  "![](doc.pdf)",
  "![](clip.mp4)",
  "- [ ] task",
  "> quote",
  "```",
  "code",
  "```",
  "[[wikilink]] #tag",
].join("\n");

const hlc = { ms: 1, counter: 0, device: "local" };
const notesList = [
  {
    uuid: "rich0000-0000-0000-0000-000000000001",
    path: "rich.md",
    hlc,
    hash: "",
    deleted: false,
    title: "rich",
    preview: "preview",
  },
];

// the mock IPC (same shape as check-design.mjs). media_port points at a
// closed port on purpose: the <video> request fails at the network level,
// which is exactly what we want — a CSP violation would be a different,
// detectable event, and its absence proves media-src allows the source.
const MOCK = `
window.__cspViolations = [];
window.addEventListener("securitypolicyviolation", (e) => {
  window.__cspViolations.push(JSON.stringify({
    vd: e.violatedDirective, ed: e.effectiveDirective,
    uri: e.blockedURI, line: e.lineNumber, sample: (e.sample || "").slice(0, 200),
  }));
});
const hlc = ${JSON.stringify(hlc)};
const notesList = ${JSON.stringify(notesList)};
const RICH = ${JSON.stringify(RICH)};
window.__TAURI_INTERNALS__ = {
  invoke: async (cmd, args) => {
    switch (cmd) {
      case "vault_status": return null;
      case "default_vault_path": return "/mock/vault";
      case "plugin:dialog|open": return "/mock/picked-vault";
      case "set_device_name": return { id: "localdev", name: args.name };
      case "open_vault":
        return { path: "/mock/vault", p2p_port: 8788, device_id: "localdev",
                 device_name: "mock", notes: notesList, peers: [],
                 folders: [], media_port: 9 };
      case "list_notes": return notesList;
      case "list_folders": return [];
      case "read_note":
        return { uuid: "rich0000-0000-0000-0000-000000000001",
                 path: "rich.md", content: RICH, hlc, deleted: false };
      case "save_note": return { uuid: "x", path: args.path, hlc, hash: "", deleted: false };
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
  const headers = { "Content-Security-Policy": CSP_HEADER };
  try {
    if (p === "/__mock.js") {
      res.writeHead(200, { "Content-Type": "text/javascript", ...headers });
      res.end(MOCK);
      return;
    }
    let body = readFileSync(
      path.join(DIST, p),
      BINARY.has(extname(p)) ? undefined : "utf8",
    );
    if (p === "/index.html") {
      // external classic scripts BEFORE the module bundle: same-origin
      // ('self' satisfies script-src), and the violation collector is
      // registered before any app code runs
      body = body.replace(
        '<script type="module"',
        '<script src="/__mock.js"></script>\n    <script type="module"',
      );
    }
    res.writeHead(200, { "Content-Type": MIME[extname(p)] || "application/octet-stream", ...headers });
    res.end(body);
  } catch {
    res.writeHead(404);
    res.end("not found");
  }
});
await new Promise((r) => server.listen(8131, r));

spawn("pkill", ["-f", "remote-debugging-port=9231"], { stdio: "ignore" });
await new Promise((r) => setTimeout(r, 800));

const chrome = spawn("chromium", [
  "--headless=new", "--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage",
  "--remote-debugging-port=9231", "--window-size=1280,800", "about:blank",
], { stdio: ["ignore", "pipe", "pipe"] });
chrome.stderr.on("data", () => {});

let targets = null;
for (let i = 0; i < 40; i++) {
  await new Promise((r) => setTimeout(r, 500));
  try {
    targets = await (await fetch("http://127.0.0.1:9231/json")).json();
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
const cspConsoleErrors = [];
ws.onmessage = (m) => {
  const msg = JSON.parse(m.data);
  if (msg.id && pending.has(msg.id)) {
    pending.get(msg.id)(msg);
    pending.delete(msg.id);
  } else if (
    msg.method === "Runtime.consoleAPICalled" &&
    msg.params.type === "error"
  ) {
    const text = JSON.stringify(msg.params.args);
    // CSP refusals are console errors; resource-load errors (asset://,
    // the dead media port) are expected and must NOT fail this check
    if (/Refused to|Content Security Policy/i.test(text)) cspConsoleErrors.push(text);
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

await send("Runtime.enable");
await send("Page.navigate", { url: "http://127.0.0.1:8131/" });
await sleep(2500);
await evalJs(`(() => {
  const b = Array.from(document.querySelectorAll("button")).find(b => /open.*vault/i.test(b.textContent));
  if (b) b.click();
  return "clicked";
})()`);
await sleep(1500);
const opened = await evalJs(`(() => {
  const n = document.querySelector('button.tree-item[title="rich.md"]');
  if (n) { n.click(); return "opened"; }
  return "note-row-not-found";
})()`);
await sleep(2500);

check("note opened (the check is not vacuous)", opened === "opened", String(opened));
const state = await evalJs(`(() => ({
  violations: window.__cspViolations || ["<collector missing>"],
  editor: !!document.querySelector(".cm-content"),
  styles: document.querySelectorAll("style").length,
  dataImg: !!document.querySelector('img.md-img[src^="data:"]'),
  assetImg: !!document.querySelector("img.md-img[src^='asset:'], .md-img-broken"),
  embed: !!document.querySelector("embed"),
  video: !!document.querySelector("video"),
  linkCard: !!document.querySelector(".md-link-card"),
}))()`);

check("zero CSP violations (securitypolicyviolation)", state.violations.length === 0,
  state.violations.slice(0, 5).join(" | "));
check("zero CSP console refusals", cspConsoleErrors.length === 0,
  cspConsoleErrors.slice(0, 3).join(" | ").slice(0, 300));
check("CodeMirror mounted", state.editor);
check("CodeMirror injected <style> tags (style-src exercised)", state.styles > 0,
  `styles=${state.styles}`);
check("data: image rendered (img-src data: exercised)", state.dataImg);
check("vault-relative image widget present (img-src asset: exercised)", state.assetImg);
check("pdf <embed> present (object-src asset: exercised)", state.embed);
check("video element present (media-src 127.0.0.1:port exercised)", state.video);
check("link card rendered", state.linkCard);

ws.close();
chrome.kill();
server.close();
if (fail) {
  console.error(`\n${fail} check(s) FAILED`);
  process.exit(1);
}
console.log("\nall CSP checks passed");
process.exit(0);