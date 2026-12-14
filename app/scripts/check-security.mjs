// H10 gate (0.6.0): the webview must run under a strict Content-Security-
// Policy, and the dead markdown dependencies (marked/dompurify — declared
// but never imported; the live preview is a hand-rolled CodeMirror renderer
// using createElement/textContent) must stay out of the frontend.
//
// Run: node app/scripts/check-security.mjs
import { readFileSync, readdirSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const appDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

let fail = 0;
const check = (label, cond, extra = "") => {
  console.log(`${cond ? "ok  " : "FAIL"} ${label}${extra ? ` — ${extra}` : ""}`);
  if (!cond) fail++;
};

// ---- 1. the CSP is set and strict -------------------------------------
const conf = JSON.parse(
  readFileSync(path.join(appDir, "src-tauri", "tauri.conf.json"), "utf8"),
);
const csp = conf?.app?.security?.csp;
check("app.security.csp is configured", csp != null, "csp is null — the webview runs policy-free");

if (csp != null) {
  // normalize: string policy or directive map -> Map<directive, sources[]>
  const directives = new Map();
  if (typeof csp === "string") {
    for (const part of csp.split(";")) {
      const [name, ...rest] = part.trim().split(/\s+/);
      if (name) directives.set(name, rest);
    }
  } else {
    for (const [k, v] of Object.entries(csp)) {
      directives.set(k, Array.isArray(v) ? v : String(v).split(/\s+/));
    }
  }
  const get = (d) => directives.get(d) || [];
  const has = (d, src) => get(d).includes(src);

  check(
    "default-src pins 'self' (no wildcard)",
    has("default-src", "'self'") && !get("default-src").includes("*"),
    get("default-src").join(" "),
  );
  const scripts = get("script-src");
  check(
    "script-src is 'self'-only (Tauri adds nonces/hashes at compile time)",
    scripts.includes("'self'") && scripts.length === 1,
    scripts.join(" "),
  );
  check(
    "script-src carries no unsafe-*/wildcard/remote source",
    !scripts.some((s) => /unsafe|^\*$|^https?:/.test(s)),
  );
  check("style-src allows 'self'", has("style-src", "'self'"), get("style-src").join(" "));
  check(
    "no bare '*' source in any directive",
    ![...directives.values()].some((srcs) => srcs.includes("*")),
  );
  check(
    "connect-src covers Tauri IPC (ipc: / http://ipc.localhost)",
    has("connect-src", "ipc:") || has("connect-src", "http://ipc.localhost"),
    get("connect-src").join(" "),
  );
}

// ---- 2. the dead markdown deps stay out of the manifest ----------------
const pkg = JSON.parse(readFileSync(path.join(appDir, "package.json"), "utf8"));
const deps = { ...pkg.dependencies, ...pkg.devDependencies };
for (const dead of ["marked", "dompurify"]) {
  check(
    `dependency "${dead}" is removed`,
    !(dead in deps),
    dead in deps ? `still declared: ${deps[dead]}` : "",
  );
}

// ---- 3. no source file imports them (prevents silent re-introduction) --
const walk = (dir) =>
  readdirSync(dir).flatMap((e) => {
    const p = path.join(dir, e);
    return statSync(p).isDirectory() ? walk(p) : [p];
  });
const importRe = /(?:from\s+|require\()\s*['"](marked|dompurify)(?:\/[^'"]*)?['"]/;
const offenders = walk(path.join(appDir, "src")).filter(
  (f) => /\.(m?js|cjs|m?ts|tsx|html)$/.test(f) && importRe.test(readFileSync(f, "utf8")),
);
check("no source imports marked/dompurify", offenders.length === 0, offenders.join(", "));

if (fail) {
  console.error(`\n${fail} check(s) FAILED`);
  process.exit(1);
}
console.log("\nall security checks passed");