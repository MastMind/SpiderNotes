//! Device trust allowlist: which other SpiderNotes devices may exchange notes
//! with this one. Persisted next to the identity in the config dir.
//!
//! Sync (both directions) is only allowed between mutually trusted devices:
//! the initiator checks the peer's id before connecting, and the responder
//! rejects any `Hello` from an id that is not in the allowlist.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::identity;

const FILE: &str = "trusted.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedDevice {
    pub device_id: String,
    pub name: String,
    pub added_at_ms: u64,
    /// 0.6 (C1): the device's x25519 transport key (hex 32), pinned by the
    /// first session verified with its signed Hello (TOFU). `None` for a
    /// device paired before 0.6 — the first verified session pins it, so
    /// upgrading never forces a re-pair. A pre-0.6 file simply lacks the
    /// field and loads as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x25519_pub: Option<String>,
}

#[derive(Debug, Default)]
struct Inner {
    path: Option<PathBuf>,
    devices: BTreeMap<String, TrustedDevice>,
}

/// A cheaply-clonable, thread-safe allowlist of trusted device ids.
#[derive(Debug, Clone, Default)]
pub struct TrustStore {
    inner: Arc<Mutex<Inner>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl TrustStore {
    /// Load the allowlist from `<config>/spidernotes/trusted.json`, creating
    /// an empty file if absent.
    pub fn load_or_create() -> anyhow::Result<Self> {
        let base = dirs::config_dir().context("no config dir")?;
        Self::load_or_create_in(&base)
    }

    /// Load the allowlist from `<base>/spidernotes/trusted.json`, creating an
    /// empty file if absent. Used on mobile, where the default config dir
    /// (`/.config`) is not writable.
    pub fn load_or_create_in(base: &std::path::Path) -> anyhow::Result<Self> {
        let dir = base.join("spidernotes");
        std::fs::create_dir_all(&dir)?;
        identity::migrate_double_nested(&dir, FILE);
        let path = dir.join(FILE);
        let devices = if path.exists() {
            let raw = std::fs::read_to_string(&path)?;
            let v: Vec<TrustedDevice> =
                serde_json::from_str(&raw).unwrap_or_default();
            v.into_iter()
                .map(|d| (d.device_id.clone(), d))
                .collect()
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                path: Some(path),
                devices,
            })),
        })
    }

    /// An in-memory store that does not persist (used by tests).
    pub fn memory() -> Self {
        Self::default()
    }

    pub fn is_trusted(&self, device_id: &str) -> bool {
        self.inner.lock().unwrap().devices.contains_key(device_id)
    }

    pub fn add(&self, device_id: &str, name: &str) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        // re-approving a device (a rename, a re-pair) must not drop the
        // pinned transport key: only an explicit `remove` clears it
        let pinned = g.devices.get(device_id).and_then(|d| d.x25519_pub.clone());
        g.devices.insert(
            device_id.to_string(),
            TrustedDevice {
                device_id: device_id.to_string(),
                name: name.to_string(),
                added_at_ms: now_ms(),
                x25519_pub: pinned,
            },
        );
        Self::save_locked(&g)
    }

    /// The pinned x25519 transport key (hex) of a trusted device, if any:
    /// `None` while the device was paired before 0.6 and has not yet
    /// completed a signed session (TOFU pins it on the first one).
    pub fn pinned_x25519_pub(&self, device_id: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .devices
            .get(device_id)
            .and_then(|d| d.x25519_pub.clone())
    }

    /// The pinned key as bytes — what the initiator uses for the handshake
    /// instead of the (spoofable) mDNS / relay-roster advertisement. A
    /// corrupted file (bad hex, wrong length) reads as `None`, never panics.
    pub fn pinned_x25519_pub_bytes(&self, device_id: &str) -> Option<[u8; 32]> {
        let bytes = hex::decode(self.pinned_x25519_pub(device_id)?).ok()?;
        bytes.try_into().ok()
    }

    /// TOFU pin (0.6 C1): record the transport key a VERIFIED signed Hello
    /// claimed for a trusted device. `Ok(true)` = freshly pinned;
    /// `Ok(false)` = already pinned to this key; `Err` = the device
    /// presents a DIFFERENT key than the pinned one — an impostor, or an
    /// identity re-generated behind a kept device id: sync is refused
    /// until the user re-pairs (remove + approve).
    pub fn bind_x25519_pub(&self, device_id: &str, key_hex: &str) -> anyhow::Result<bool> {
        if hex::decode(key_hex).map(|b| b.len()) != Ok(32) {
            anyhow::bail!("malformed x25519 key for device {device_id}");
        }
        let mut g = self.inner.lock().unwrap();
        let d = g
            .devices
            .get_mut(device_id)
            .ok_or_else(|| anyhow::anyhow!("device {device_id} is not trusted"))?;
        match &d.x25519_pub {
            Some(p) if p == key_hex => Ok(false),
            Some(p) => anyhow::bail!(
                "trusted device {device_id} presents a different transport key \
                 (pinned {p:.16}…, claimed {key_hex:.16}…) — re-pair it: remove \
                 the device and approve it again"
            ),
            None => {
                d.x25519_pub = Some(key_hex.to_string());
                Self::save_locked(&g)?;
                Ok(true)
            }
        }
    }

    pub fn remove(&self, device_id: &str) -> anyhow::Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.devices.remove(device_id);
        Self::save_locked(&g)
    }

    pub fn list(&self) -> Vec<TrustedDevice> {
        self.inner.lock().unwrap().devices.values().cloned().collect()
    }

    fn save_locked(g: &Inner) -> anyhow::Result<()> {
        let Some(path) = &g.path else {
            return Ok(());
        };
        let v: Vec<TrustedDevice> = g.devices.values().cloned().collect();
        let mut raw = serde_json::to_string_pretty(&v)?;
        raw.push('\n');
        // atomic + durable: a lost/truncated trust list forces re-pairing
        let tmp = crate::fsutil::random_tmp_name(path);
        crate::fsutil::create_synced(&tmp, raw.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path)?;
        crate::fsutil::sync_dir(path.parent());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_remove_list() {
        let t = TrustStore::memory();
        assert!(!t.is_trusted("abc"));
        t.add("abc", "device-a").unwrap();
        assert!(t.is_trusted("abc"));
        assert_eq!(t.list().len(), 1);
        assert_eq!(t.list()[0].name, "device-a");
        t.remove("abc").unwrap();
        assert!(!t.is_trusted("abc"));
        assert!(t.list().is_empty());
    }

    #[test]
    fn migrates_double_nested_layout() {
        let base =
            std::env::temp_dir().join(format!("sn-trust-mig-{}", uuid::Uuid::new_v4()));
        let t = TrustStore::load_or_create_in(&base).unwrap();
        t.add("dev-a", "a").unwrap();
        // Simulate the old double-nested layout
        let dir = base.join("spidernotes");
        let old_dir = dir.join("spidernotes");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::rename(dir.join(FILE), old_dir.join(FILE)).unwrap();
        let t2 = TrustStore::load_or_create_in(&base).unwrap();
        assert!(t2.is_trusted("dev-a"));
        assert!(dir.join(FILE).exists());
        assert!(!old_dir.join(FILE).exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn persists_to_config_dir() {
        // Uses the real config dir; unique id to avoid cross-test interference.
        let id = format!("test-{}", uuid::Uuid::new_v4());
        let t = TrustStore::load_or_create().unwrap();
        t.add(&id, "persist-test").unwrap();
        let t2 = TrustStore::load_or_create().unwrap();
        assert!(t2.is_trusted(&id));
        t2.remove(&id).unwrap();
        let t3 = TrustStore::load_or_create().unwrap();
        assert!(!t3.is_trusted(&id));
    }

    // --- 0.6 (C1): TrustStore v2 — the pinned transport key (TOFU) ---

    #[test]
    fn v1_file_loads_unpinned_and_the_first_verified_session_pins_it() {
        // The pre-0.6 trusted.json: no x25519_pub field at all. It must
        // load (no re-pairing), stay trusted, and be pinning-ready.
        let base =
            std::env::temp_dir().join(format!("sn-trust-v1-{}", uuid::Uuid::new_v4()));
        let dir = base.join("spidernotes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(FILE),
            r#"[{"device_id":"aa","name":"old","added_at_ms":1}]"#,
        )
        .unwrap();

        let t = TrustStore::load_or_create_in(&base).unwrap();
        assert!(t.is_trusted("aa"));
        assert_eq!(t.pinned_x25519_pub("aa"), None, "v1 entries load unpinned");
        assert_eq!(t.pinned_x25519_pub_bytes("aa"), None);

        // TOFU: the first verified signed session pins the key …
        let key = hex::encode([7u8; 32]);
        assert!(t.bind_x25519_pub("aa", &key).unwrap(), "fresh pin");
        assert_eq!(t.pinned_x25519_pub("aa").as_deref(), Some(key.as_str()));
        assert_eq!(t.pinned_x25519_pub_bytes("aa"), Some([7u8; 32]));
        // … the same key again is a no-op …
        assert!(!t.bind_x25519_pub("aa", &key).unwrap(), "same key: no-op");
        // … and a DIFFERENT key for a pinned id is refused (impostor).
        let other = hex::encode([8u8; 32]);
        let err = t.bind_x25519_pub("aa", &other).unwrap_err().to_string();
        assert!(err.contains("different transport key"), "got: {err}");
        // malformed keys never bind
        assert!(t.bind_x25519_pub("aa", "nothex").is_err());
        assert!(t.bind_x25519_pub("aa", &hex::encode([1u8; 31])).is_err());
        // unknown devices are not silently pinned
        assert!(t.bind_x25519_pub("ghost", &key).is_err());

        // the pin survives a reload (it is the durable anchor now)
        let t2 = TrustStore::load_or_create_in(&base).unwrap();
        assert_eq!(t2.pinned_x25519_pub("aa").as_deref(), Some(key.as_str()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn re_adding_a_trusted_device_keeps_its_pin() {
        let t = TrustStore::memory();
        t.add("dev", "n").unwrap();
        let key = hex::encode([3u8; 32]);
        t.bind_x25519_pub("dev", &key).unwrap();
        // a rename / re-approval must not unpin
        t.add("dev", "renamed").unwrap();
        assert_eq!(t.pinned_x25519_pub("dev").as_deref(), Some(key.as_str()));
        assert_eq!(t.list()[0].name, "renamed");
        // only an explicit remove clears it
        t.remove("dev").unwrap();
        assert_eq!(t.pinned_x25519_pub("dev"), None);
    }

    #[test]
    fn corrupted_pin_reads_as_none_not_panic() {
        let base =
            std::env::temp_dir().join(format!("sn-trust-corrupt-{}", uuid::Uuid::new_v4()));
        let dir = base.join("spidernotes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(FILE),
            r#"[{"device_id":"aa","name":"old","added_at_ms":1,"x25519_pub":"zz"}]"#,
        )
        .unwrap();
        let t = TrustStore::load_or_create_in(&base).unwrap();
        assert!(t.is_trusted("aa"));
        assert_eq!(t.pinned_x25519_pub_bytes("aa"), None, "bad hex: None");
        let _ = std::fs::remove_dir_all(&base);
    }
}
