//! Refresh tokens for outbound OAuth peers.
//!
//! This file is the only place a refresh token is written. It is not
//! `agent-peers.yaml`, and nothing here is returned to the model.
//! `Debug` lists peer keys and never token values. See `docs/agent-peers.md`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug)]
pub enum OAuthStoreError {
    Io(std::io::Error),
    Invalid,
}

impl std::fmt::Display for OAuthStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Invalid => write!(f, "agent-oauth.json is invalid"),
        }
    }
}

impl From<std::io::Error> for OAuthStoreError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct OAuthEntry {
    key: String,
    refresh_token: String,
    updated_at: String,
}

#[derive(Default, Serialize, Deserialize)]
struct OAuthFile {
    #[serde(default)]
    entries: Vec<OAuthEntry>,
}

pub struct OAuthStore {
    path: PathBuf,
    file: OAuthFile,
}

impl std::fmt::Debug for OAuthStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys: Vec<&str> = self.file.entries.iter().map(|entry| entry.key.as_str()).collect();
        f.debug_struct("OAuthStore").field("path", &self.path).field("keys", &keys).finish()
    }
}

impl OAuthStore {
    pub fn path_in(drift_dir: &Path) -> PathBuf {
        drift_dir.join("agent-oauth.json")
    }

    pub fn load(path: &Path) -> Result<Self, OAuthStoreError> {
        if !path.exists() {
            return Ok(Self { path: path.to_path_buf(), file: OAuthFile::default() });
        }
        let text = fs::read_to_string(path)?;
        if text.trim().is_empty() {
            return Ok(Self { path: path.to_path_buf(), file: OAuthFile::default() });
        }
        let file: OAuthFile = serde_json::from_str(&text).map_err(|_| OAuthStoreError::Invalid)?;
        Ok(Self { path: path.to_path_buf(), file })
    }

    pub fn refresh_token(&self, key: &str) -> Option<&str> {
        self.file
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.refresh_token.as_str())
    }

    /// Empty tokens are refused and not written.
    pub fn put(&mut self, key: &str, refresh_token: &str) -> Result<(), OAuthStoreError> {
        if key.is_empty() || refresh_token.is_empty() {
            return Err(OAuthStoreError::Invalid);
        }
        let updated_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        if let Some(entry) = self.file.entries.iter_mut().find(|entry| entry.key == key) {
            entry.refresh_token = refresh_token.to_string();
            entry.updated_at = updated_at;
        } else {
            self.file.entries.push(OAuthEntry {
                key: key.to_string(),
                refresh_token: refresh_token.to_string(),
                updated_at,
            });
        }
        Ok(())
    }

    pub fn remove(&mut self, key: &str) -> bool {
        let before = self.file.entries.len();
        self.file.entries.retain(|entry| entry.key != key);
        self.file.entries.len() != before
    }

    pub fn save(&self) -> Result<(), OAuthStoreError> {
        let bytes = serde_json::to_vec_pretty(&self.file).map_err(|_| OAuthStoreError::Invalid)?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        {
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(&bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_token_roundtrips_and_debug_does_not_show_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = OAuthStore::path_in(dir.path());
        let mut store = OAuthStore::load(&path).unwrap();
        store.put("a1", "refresh-secret-value").unwrap();
        store.save().unwrap();
        let loaded = OAuthStore::load(&path).unwrap();
        assert_eq!(loaded.refresh_token("a1"), Some("refresh-secret-value"));
        let rendered = format!("{loaded:?}");
        assert!(rendered.contains("a1"));
        assert!(!rendered.contains("refresh-secret-value"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn put_replaces_and_remove_drops_and_empty_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = OAuthStore::load(&OAuthStore::path_in(dir.path())).unwrap();
        assert!(store.put("a1", "").is_err());
        store.put("a1", "one").unwrap();
        store.put("a1", "two").unwrap();
        assert_eq!(store.refresh_token("a1"), Some("two"));
        assert!(store.remove("a1"));
        assert!(store.refresh_token("a1").is_none());
    }

    #[test]
    fn a_bad_file_does_not_echo_its_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = OAuthStore::path_in(dir.path());
        std::fs::write(&path, "not-json refresh-secret-value").unwrap();
        let rendered = OAuthStore::load(&path).unwrap_err().to_string();
        assert_eq!(rendered, "agent-oauth.json is invalid");
        assert!(!rendered.contains("refresh-secret-value"));
    }
}
