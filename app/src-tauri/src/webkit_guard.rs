//! Linux/WebKitGTK: auto-restart of a crashed renderer process.
//!
//! WebKitGTK renders the page in a separate WebKitWebProcess. When that
//! process dies (a system-library bug, an OOM kill, ...) the window is left
//! blank and frozen: the backend keeps running, only the renderer is gone,
//! and nothing in the app notices. This guard watches the renderer and
//! restarts it:
//!
//! - `web-process-terminated` signal (Crashed / ExceededMemoryLimit) →
//!   immediate `reload()` — WebKitGTK spawns a fresh web process;
//! - watchdog: a `is_web_process_responsive()` ping every `WATCHDOG_SECS` —
//!   catches a missed signal and a process that hangs instead of dying;
//! - anti-loop: at most `MAX_RELOADS` restarts inside `RELOAD_WINDOW` — a
//!   deterministic crash (a library bug triggered by a specific note) would
//!   otherwise reload-crash forever; at the limit the guard gives up and a
//!   NATIVE dialog asks the user to restart the app (the webview is dead, so
//!   a frontend toast cannot be shown).
//!
//! The freshly reloaded frontend queries `commands::webview_status` to tell
//! the user the display came back after a crash.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
use webkit2gtk::glib::ControlFlow;
use webkit2gtk::WebViewExt;

use crate::commands::WebviewStatus;

/// At most this many renderer restarts inside `RELOAD_WINDOW` — beyond that
/// the crash is deterministic and reloading only spins.
const MAX_RELOADS: usize = 3;
const RELOAD_WINDOW: Duration = Duration::from_secs(60);
/// How often the watchdog pings the renderer.
const WATCHDOG_SECS: u32 = 10;

struct Guard {
    /// Restart timestamps still inside the current `RELOAD_WINDOW`.
    reloads: Vec<Instant>,
    /// The guard gave up (crash loop): no more restarts until the app is
    /// restarted.
    gave_up: bool,
    /// When the renderer was last restarted (the "recovered" toast input).
    last_reloaded: Option<Instant>,
}

static GUARD: OnceLock<Arc<Mutex<Guard>>> = OnceLock::new();

/// Install the guard on the "main" web view. Must run on the main (GTK)
/// thread — Tauri's `setup` is.
pub fn install(app: AppHandle) {
    let guard = Arc::new(Mutex::new(Guard {
        reloads: Vec::new(),
        gave_up: false,
        last_reloaded: None,
    }));
    GUARD.set(guard.clone()).ok();
    // `Manager::get_webview` is behind tauri's "unstable" feature; the
    // stable handle is the webview window (AsRef<Webview> below).
    let Some(webview_window) = app.get_webview_window("main") else {
        tracing::warn!("webkit guard: no webview 'main' — the crash guard is not installed");
        return;
    };
    // The closure runs on the main thread (the GTK main loop thread) — from
    // there both the signal connect and the (local) watchdog timer are legal.
    let installed = webview_window.as_ref().with_webview(move |pw| {
        let wv = pw.inner();
        // Each `move` closure below takes its Arc/AppHandle by ownership —
        // the signal gets clones, the watchdog the captures themselves.
        let guard_signal = guard.clone();
        let app_signal = app.clone();
        // (1) the termination signal — the immediate path. A termination
        // requested through the API is an intentional teardown (the web
        // context shuts down): never reload for it, and for any reason this
        // build does not know the watchdog is the arbiter.
        wv.connect_web_process_terminated(move |wv, reason| {
            match reason {
                webkit2gtk::WebProcessTerminationReason::Crashed
                | webkit2gtk::WebProcessTerminationReason::ExceededMemoryLimit => {
                    restart(wv, &guard_signal, &app_signal);
                }
                _ => {}
            }
        });
        // (2) the watchdog — a missed signal, or a process that hangs
        // instead of dying, is caught here.
        webkit2gtk::glib::timeout_add_seconds_local(WATCHDOG_SECS, {
            let wv = wv.clone();
            move || {
                // Nothing loaded yet (a slow cold start): no process to be
                // unresponsive — do not "recover" a view that is still
                // loading.
                if wv.uri().is_none() {
                    return ControlFlow::Continue;
                }
                if wv.is_web_process_responsive() {
                    // healthy: a fresh window for the next crash
                    guard
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .reloads
                        .clear();
                } else {
                    restart(&wv, &guard, &app);
                }
                ControlFlow::Continue
            }
        });
    });
    if let Err(e) = installed {
        tracing::warn!("webkit guard: cannot reach the platform webview: {e}");
    }
}

/// One renderer restart attempt — shared by the signal and the watchdog.
fn restart(wv: &webkit2gtk::WebView, guard: &Arc<Mutex<Guard>>, app: &AppHandle) {
    let mut g = guard.lock().unwrap_or_else(|e| e.into_inner());
    if g.gave_up {
        return;
    }
    let now = Instant::now();
    g.reloads.retain(|t| now.duration_since(*t) < RELOAD_WINDOW);
    if g.reloads.len() >= MAX_RELOADS {
        g.gave_up = true;
        drop(g);
        tracing::error!(
            "webkit guard: the renderer crashed {} times within {:?} — giving up \
             on auto-restart; the user must restart the app",
            MAX_RELOADS,
            RELOAD_WINDOW
        );
        // The webview is dead — a frontend toast cannot be shown. A native
        // dialog (the plugin asks the OS, not the page) tells the user.
        app.dialog()
            .message(
                "The SpiderNotes display process keeps crashing and could not be \
                 restarted automatically. Your notes are safe — please restart \
                 the app.",
            )
            .show(|_| {});
        return;
    }
    g.reloads.push(now);
    g.last_reloaded = Some(now);
    let n = g.reloads.len();
    drop(g);
    tracing::warn!(
        "webkit guard: the renderer process died — restarting it (attempt {n}/{MAX_RELOADS})"
    );
    wv.reload();
    let _ = app.emit("webview-reloaded", ());
}

/// Backing of `commands::webview_status`: how long ago the renderer was last
/// restarted (ms; 0 = it never crashed in this app run) and whether the
/// guard gave up.
pub fn status() -> WebviewStatus {
    let Some(g) = GUARD.get() else {
        return WebviewStatus::default();
    };
    let g = g.lock().unwrap_or_else(|e| e.into_inner());
    WebviewStatus {
        last_reloaded_ms: g
            .last_reloaded
            .map(|t| t.elapsed().as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or(0),
        gave_up: g.gave_up,
    }
}
