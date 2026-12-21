//! Persistent remote-control consent, remembered per application.
//!
//! xdg-desktop-portal's permission store cannot help here: RemoteDesktop restore tokens
//! are not sent by every client (RustDesk does not), so the backend is the only place that
//! can keep the answer to "Allow remote control?" across connections. Only a shared
//! monitor with the exact same device grant is remembered; a private screen or a wider
//! device request always gets a fresh confirmation.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// One explicit Allow the user asked us to remember.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedApp {
    pub app_id: String,
    pub devices: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ConsentFile {
    #[serde(default)]
    remembered: Vec<RememberedApp>,
}

/// JSON-backed consent list at `$XDG_CONFIG_HOME/riri-portal/remote-consent.json`.
#[derive(Debug, Clone, Default)]
pub struct ConsentStore {
    path: Option<PathBuf>,
}

impl ConsentStore {
    pub fn new() -> Self {
        Self {
            path: consent_path(),
        }
    }

    #[cfg(test)]
    pub fn with_path(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn load(&self) -> ConsentFile {
        let Some(path) = &self.path else {
            return ConsentFile::default();
        };
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return ConsentFile::default()
            }
            Err(err) => {
                tracing::warn!("cannot read consent file {}: {err}", path.display());
                return ConsentFile::default();
            }
        };
        serde_json::from_str(&raw).unwrap_or_else(|err| {
            tracing::warn!("ignoring unreadable consent file {}: {err}", path.display());
            ConsentFile::default()
        })
    }

    fn write(&self, file: &ConsentFile) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(file)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        std::fs::write(&tmp, data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, path)
    }

    /// Whether this exact application and device grant was remembered.
    pub fn is_remembered(&self, app_id: &str, devices: u32) -> bool {
        if app_id.trim().is_empty() || devices == 0 {
            return false;
        }
        self.load()
            .remembered
            .iter()
            .any(|entry| entry.app_id == app_id && entry.devices == devices)
    }

    /// Records an explicit approval. Repeated calls are idempotent.
    pub fn remember(&self, app_id: &str, devices: u32) -> std::io::Result<()> {
        if app_id.trim().is_empty() || devices == 0 {
            return Ok(());
        }
        let mut file = self.load();
        if !file
            .remembered
            .iter()
            .any(|entry| entry.app_id == app_id && entry.devices == devices)
        {
            file.remembered.push(RememberedApp {
                app_id: app_id.to_owned(),
                devices,
            });
            self.write(&file)?;
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<RememberedApp> {
        self.load().remembered
    }

    /// Removes one application's remembered consent, or all of it when `app_id` is `None`.
    pub fn forget(&self, app_id: Option<&str>) -> std::io::Result<usize> {
        let mut file = self.load();
        let before = file.remembered.len();
        match app_id {
            Some(app) => file.remembered.retain(|entry| entry.app_id != app),
            None => file.remembered.clear(),
        }
        let removed = before - file.remembered.len();
        if removed > 0 {
            self.write(&file)?;
        }
        Ok(removed)
    }
}

fn consent_path() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("riri-portal").join("remote-consent.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "riri-consent-{}-{}-{}.json",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn remembered_consent_requires_exact_app_and_device_grant() {
        let path = temp_path("exact");
        let store = ConsentStore::with_path(path.clone());
        assert!(!store.is_remembered("rustdesk", 3));
        store.remember("rustdesk", 3).unwrap();
        assert!(store.is_remembered("rustdesk", 3));
        assert!(!store.is_remembered("rustdesk", 1));
        assert!(!store.is_remembered("other", 3));
        assert!(!store.is_remembered("", 3));
        assert!(!store.is_remembered("rustdesk", 0));
        // A second approval is a no-op, and forgetting removes the entry.
        store.remember("rustdesk", 3).unwrap();
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.forget(Some("rustdesk")).unwrap(), 1);
        assert!(!store.is_remembered("rustdesk", 3));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn corrupt_consent_file_falls_back_to_no_remembered_apps() {
        let path = temp_path("corrupt");
        std::fs::write(&path, b"not json").unwrap();
        let store = ConsentStore::with_path(path.clone());
        assert!(!store.is_remembered("rustdesk", 3));
        let _ = std::fs::remove_file(path);
    }
}
