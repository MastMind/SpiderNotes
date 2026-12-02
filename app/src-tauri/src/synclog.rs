//! Sync diagnostics: an in-memory ring of recent sync events, mirrored to a
//! JSON-lines file in the open vault (`.spidernotes/sync.log`). The ring
//! feeds the UI panel; the file is the artifact a user can attach to a bug
//! report (the app's tracing goes nowhere user-visible, so sync failures
//! were otherwise impossible to see). Recording is best-effort: it must
//! never fail a sync.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};

/// Ring capacity (the UI shows at most this many events).
pub const MAX_EVENTS: usize = 200;
/// File cap; when exceeded, only the newest lines are kept.
const MAX_FILE_BYTES: u64 = 512 * 1024;
const KEEP_LINES: usize = 400;

/// One sync event. `kind` is a fixed set of tokens the UI styles by:
/// "started" | "ok" | "failed" | "busy" | "conflict".
#[derive(Debug, Clone, Serialize)]
pub struct SyncEvent {
    /// Unix milliseconds.
    pub ts: u64,
    pub kind: &'static str,
    /// Peer name ("incoming" for a responder session before the name is
    /// known, "this device" for local events).
    pub peer: String,
    pub detail: String,
}

#[derive(Clone)]
pub struct SyncLog {
    events: Arc<Mutex<Vec<SyncEvent>>>,
    file: Arc<Mutex<Option<PathBuf>>>,
    app: Arc<Mutex<Option<AppHandle>>>,
}

impl Default for SyncLog {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncLog {
    pub fn new() -> Self {
        Self {
            events: Arc::new(Mutex::new(Vec::new())),
            file: Arc::new(Mutex::new(None)),
            app: Arc::new(Mutex::new(None)),
        }
    }

    /// Called once from the Tauri setup so events can be pushed to the
    /// webview (the "sync-log-updated" event).
    pub fn set_app(&self, app: AppHandle) {
        *self.app.lock().unwrap_or_else(|e| e.into_inner()) = Some(app);
    }

    /// Where the JSON-lines file lives (the open vault's .spidernotes dir).
    /// `None` until a vault is opened; events still land in the ring.
    pub fn set_file(&self, path: Option<PathBuf>) {
        *self.file.lock().unwrap_or_else(|e| e.into_inner()) = path;
    }

    /// Record an event: ring + file + webview push. Never fails.
    pub fn record(&self, kind: &'static str, peer: &str, detail: impl Into<String>) {
        let ev = SyncEvent {
            ts: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            kind,
            peer: peer.to_string(),
            detail: detail.into(),
        };
        {
            let mut g = self.events.lock().unwrap_or_else(|e| e.into_inner());
            g.push(ev.clone());
            while g.len() > MAX_EVENTS {
                g.remove(0);
            }
        }
        if let Some(path) = self.file.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let _ = Self::append_file(&path, &ev);
        }
        if let Some(app) = self.app.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let _ = app.emit("sync-log-updated", ());
        }
    }

    /// The ring, oldest first.
    pub fn events(&self) -> Vec<SyncEvent> {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn append_file(path: &Path, ev: &SyncEvent) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // keep the file bounded: over the cap, keep only the newest lines
        if std::fs::metadata(path)
            .map(|m| m.len() > MAX_FILE_BYTES)
            .unwrap_or(false)
        {
            if let Ok(raw) = std::fs::read_to_string(path) {
                let keep: Vec<&str> = raw.lines().rev().take(KEEP_LINES).collect();
                let mut out = keep.into_iter().rev().collect::<Vec<_>>().join("\n");
                out.push('\n');
                std::fs::write(path, out)?;
            }
        }
        let line = serde_json::to_string(ev).unwrap_or_default();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        use std::io::Write;
        f.write_all(line.as_bytes())?;
        f.write_all(b"\n")?;
        Ok(())
    }
}
