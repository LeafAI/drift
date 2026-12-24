//! Remembered outbound ACP peers.
//!
//! `~/.drift/agent-peers.yaml` holds the target, not any remote ACP session.
//! It does not hold credentials. Unknown fields are rejected so a password,
//! token, cookie, or refresh token cannot be stored here by accident.
//! See `docs/agent-peers.md`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Cap on `description`. It is a label shown back to the model, not a secret field.
pub const MAX_DESCRIPTION_CHARS: usize = 200;

#[derive(Debug)]
pub enum PeerError {
    Io(std::io::Error),
    /// The file could not be parsed, or it contained a field this format does not allow.
    /// The message is fixed so a hand-edited secret is not quoted back to the model.
    Invalid,
    Address(String),
    Description(String),
    Unknown,
}

impl std::fmt::Display for PeerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Invalid => write!(f, "agent-peers.yaml is invalid"),
            Self::Address(msg) | Self::Description(msg) => write!(f, "{msg}"),
            Self::Unknown => write!(f, "no such agent"),
        }
    }
}

impl From<std::io::Error> for PeerError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerAuth {
    Token,
    Password,
    Google,
    Github,
    Gitlab,
}

impl PeerAuth {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "token" => Some(Self::Token),
            "password" => Some(Self::Password),
            "google" => Some(Self::Google),
            "github" => Some(Self::Github),
            "gitlab" => Some(Self::Gitlab),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::Password => "password",
            Self::Google => "google",
            Self::Github => "github",
            Self::Gitlab => "gitlab",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerRecord {
    pub key: String,
    pub description: String,
    pub address: String,
    pub port: u16,
    pub tls: bool,
    pub auth: PeerAuth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(default, rename = "remote_session_id", skip_serializing)]
    _legacy_remote_session_id: Option<String>,
    pub last_used: String,
}

impl PeerRecord {
    /// Fields the model is allowed to see. `remote_session_id` stays in the file.
    pub fn to_tool_json(&self, connected: bool) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "agent_key": self.key,
            "description": self.description,
            "address": self.address,
            "port": self.port,
            "tls": self.tls,
            "auth": self.auth.as_str(),
            "last_used": self.last_used,
            "connected": connected,
        });
        if let Some(proxy) = &self.proxy {
            obj["proxy"] = serde_json::json!(proxy);
        }
        obj
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerFile {
    #[serde(default)]
    peers: Vec<PeerRecord>,
}

/// Arguments for creating or updating a peer. `tls: None` uses the loopback default.
#[derive(Debug, Clone)]
pub struct PeerDraft {
    pub address: String,
    pub port: u16,
    pub tls: Option<bool>,
    pub auth: PeerAuth,
    pub description: Option<String>,
    pub proxy: Option<String>,
}

impl PeerDraft {
    pub fn from_tool_args(value: &serde_json::Value) -> Result<Self, PeerError> {
        let address = value.get("address").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let port = value.get("port").and_then(|v| v.as_u64()).ok_or_else(|| {
            PeerError::Address("port is required and must be an integer from 1 to 65535".into())
        })?;
        if port == 0 || port > u64::from(u16::MAX) {
            return Err(PeerError::Address(
                "port is required and must be an integer from 1 to 65535".into(),
            ));
        }
        let auth = value
            .get("auth")
            .and_then(|v| v.as_str())
            .and_then(PeerAuth::parse)
            .ok_or_else(|| {
                PeerError::Address("auth must be token, password, google, github, or gitlab".into())
            })?;
        let tls = match value.get("tls") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                v.as_bool()
                    .ok_or_else(|| PeerError::Address("tls must be a boolean when set".into()))?,
            ),
        };
        let description = value.get("description").and_then(|v| v.as_str()).map(str::to_string);
        let proxy = match value.get("proxy") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => {
                let s = v
                    .as_str()
                    .ok_or_else(|| PeerError::Address("proxy must be a string when set".into()))?;
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
        };
        Ok(Self { address, port: port as u16, tls, auth, description, proxy })
    }
}

#[derive(Debug)]
pub struct PeerStore {
    path: PathBuf,
    file: PeerFile,
}

impl PeerStore {
    pub fn path_in(drift_dir: &Path) -> PathBuf {
        drift_dir.join("agent-peers.yaml")
    }

    /// Missing file is an empty list. A file that does not match this format is [`PeerError::Invalid`].
    pub fn load(path: &Path) -> Result<Self, PeerError> {
        if !path.exists() {
            return Ok(Self { path: path.to_path_buf(), file: PeerFile::default() });
        }
        let text = fs::read_to_string(path)?;
        if text.trim().is_empty() {
            return Ok(Self { path: path.to_path_buf(), file: PeerFile::default() });
        }
        let file: PeerFile = serde_yaml::from_str(&text).map_err(|_| PeerError::Invalid)?;
        Ok(Self { path: path.to_path_buf(), file })
    }

    pub fn peers(&self) -> &[PeerRecord] {
        &self.file.peers
    }

    pub fn get(&self, key: &str) -> Option<&PeerRecord> {
        self.file.peers.iter().find(|peer| peer.key == key)
    }

    /// Insert, or update the peer with the same address, port, TLS flag, and auth method.
    /// An omitted description or proxy on an existing peer keeps the stored value.
    pub fn upsert(&mut self, draft: PeerDraft) -> Result<&PeerRecord, PeerError> {
        let address = validate_address(&draft.address)?;
        let proxy = match draft.proxy.as_deref() {
            Some(raw) => Some(validate_proxy(raw)?),
            None => None,
        };
        let tls = draft.tls.unwrap_or_else(|| default_tls(&address));
        let now = now_rfc3339();
        if let Some(index) = self.file.peers.iter().position(|peer| {
            peer.address == address
                && peer.port == draft.port
                && peer.tls == tls
                && peer.auth == draft.auth
        }) {
            let peer = &mut self.file.peers[index];
            if let Some(description) = draft.description {
                peer.description = normalize_description(&address, draft.port, Some(&description))?;
            }
            if let Some(proxy) = proxy {
                peer.proxy = Some(proxy);
            }
            peer.last_used = now;
            return Ok(&self.file.peers[index]);
        }
        let description =
            normalize_description(&address, draft.port, draft.description.as_deref())?;
        let key = next_key(&self.file.peers);
        self.file.peers.push(PeerRecord {
            key,
            description,
            address,
            port: draft.port,
            tls,
            auth: draft.auth,
            proxy,
            _legacy_remote_session_id: None,
            last_used: now,
        });
        Ok(self.file.peers.last().expect("just pushed"))
    }

    /// Atomic replace, mode `0600`. Does not create a credential field.
    pub fn save(&self) -> Result<(), PeerError> {
        let bytes = serde_yaml::to_string(&self.file).map_err(|_| PeerError::Invalid)?;
        save_private(&self.path, bytes.as_bytes())
    }
}

pub fn default_tls(address: &str) -> bool {
    let bare = address.trim_start_matches('[').trim_end_matches(']');
    !(bare == "localhost" || bare == "127.0.0.1" || bare == "::1")
}

fn validate_address(raw: &str) -> Result<String, PeerError> {
    let address = raw.trim().to_ascii_lowercase();
    if address.is_empty() || address.len() > 253 {
        return Err(PeerError::Address(
            "address must be a hostname or IP, with no scheme or path".into(),
        ));
    }
    if address.contains(['/', '\\', '@', '?', '#', ' ', '\t']) || address.contains("://") {
        return Err(PeerError::Address(
            "address must be a hostname or IP, with no scheme or path".into(),
        ));
    }
    if let Some(inner) = address.strip_prefix('[') {
        let Some(inner) = inner.strip_suffix(']') else {
            return Err(PeerError::Address("wrap an IPv6 address in brackets".into()));
        };
        if inner.is_empty() || !inner.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
        {
            return Err(PeerError::Address("wrap an IPv6 address in brackets".into()));
        }
        return Ok(address);
    }
    if address.contains(':') {
        return Err(PeerError::Address("wrap an IPv6 address in brackets".into()));
    }
    if !address.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        || address.starts_with(['.', '-'])
        || address.ends_with(['.', '-'])
        || address.contains("..")
    {
        return Err(PeerError::Address(
            "address must be a hostname or IP, with no scheme or path".into(),
        ));
    }
    Ok(address)
}

fn validate_proxy(raw: &str) -> Result<String, PeerError> {
    let invalid = || {
        PeerError::Address(
            "proxy must be an http://host:port URL with no credentials or path".into(),
        )
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err(invalid());
    }
    let uri: tokio_tungstenite::tungstenite::http::Uri = trimmed.parse().map_err(|_| invalid())?;
    if uri.scheme_str() != Some("http") {
        return Err(invalid());
    }
    let Some(authority) = uri.authority() else {
        return Err(invalid());
    };
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return Err(invalid());
    }
    if uri.query().is_some() || !matches!(uri.path(), "" | "/") {
        return Err(invalid());
    }
    let host = authority.host().to_ascii_lowercase();
    match uri.port_u16() {
        Some(port) => Ok(format!("http://{host}:{port}")),
        None => Ok(format!("http://{host}")),
    }
}

fn normalize_description(
    address: &str,
    port: u16,
    description: Option<&str>,
) -> Result<String, PeerError> {
    match description.map(str::trim).filter(|text| !text.is_empty()) {
        None => Ok(format!("{address}:{port}")),
        Some(text) if text.chars().count() > MAX_DESCRIPTION_CHARS => Err(PeerError::Description(
            format!("description must be at most {MAX_DESCRIPTION_CHARS} characters"),
        )),
        Some(text) => Ok(text.to_string()),
    }
}

fn next_key(peers: &[PeerRecord]) -> String {
    let max = peers
        .iter()
        .filter_map(|peer| peer.key.strip_prefix('a').and_then(|n| n.parse::<u64>().ok()))
        .max()
        .unwrap_or(0);
    format!("a{}", max + 1)
}

fn now_rfc3339() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn save_private(path: &Path, bytes: &[u8]) -> Result<(), PeerError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("yaml.tmp");
    {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(address: &str, port: u16, auth: PeerAuth, description: Option<&str>) -> PeerDraft {
        PeerDraft {
            address: address.into(),
            port,
            tls: None,
            auth,
            description: description.map(str::to_string),
            proxy: None,
        }
    }

    #[test]
    fn upsert_reuses_the_key_for_the_same_target_and_keeps_a_second_auth() {
        let dir = tempfile::tempdir().unwrap();
        let path = PeerStore::path_in(dir.path());
        let mut store = PeerStore::load(&path).unwrap();
        let first =
            store.upsert(draft("127.0.0.1", 8701, PeerAuth::Token, Some("planner"))).unwrap();
        assert_eq!(first.key, "a1");
        assert!(!first.tls);
        let again = store
            .upsert(draft("127.0.0.1", 8701, PeerAuth::Token, Some("planner brother")))
            .unwrap();
        assert_eq!(again.key, "a1");
        assert_eq!(again.description, "planner brother");
        let other = store.upsert(draft("127.0.0.1", 8701, PeerAuth::Password, None)).unwrap();
        assert_eq!(other.key, "a2");
        assert_eq!(other.description, "127.0.0.1:8701");
        store.save().unwrap();

        let loaded = PeerStore::load(&path).unwrap();
        assert_eq!(loaded.peers().len(), 2);
        assert!(loaded.get("a1").unwrap()._legacy_remote_session_id.is_none());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("refresh_token"));
        assert!(!text.contains("password:"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn legacy_session_binding_is_discarded_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = PeerStore::load(&PeerStore::path_in(dir.path())).unwrap();
        store.upsert(draft("localhost", 1, PeerAuth::Github, None)).unwrap();
        store.save().unwrap();
        let path = PeerStore::path_in(dir.path());
        let yaml = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{yaml}  remote_session_id: ses_secret_looking\n")).unwrap();
        let store = PeerStore::load(&path).unwrap();
        store.save().unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("remote_session_id"));
        let json = store.get("a1").unwrap().to_tool_json(false);
        assert_eq!(json["connected"], false);
        assert!(json.get("remote_session_id").is_none());
        let rendered = json.to_string();
        assert!(!rendered.contains("ses_secret_looking"));
    }

    #[test]
    fn a_credential_field_makes_the_file_invalid_without_quoting_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = PeerStore::path_in(dir.path());
        let yaml = [
            "peers:",
            "  - key: a1",
            "    description: x",
            "    address: 127.0.0.1",
            "    port: 1",
            "    tls: false",
            "    auth: token",
            "    last_used: t",
            "    password: hunter2",
            "",
        ]
        .join("\n");
        std::fs::write(&path, yaml).unwrap();
        let error = PeerStore::load(&path).unwrap_err();
        let rendered = error.to_string();
        assert_eq!(rendered, "agent-peers.yaml is invalid");
        assert!(!rendered.contains("hunter2"));
    }

    #[test]
    fn rejects_a_url_and_a_long_description_and_defaults_tls_off_loopback_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = PeerStore::load(&PeerStore::path_in(dir.path())).unwrap();
        let url = store.upsert(draft("ws://127.0.0.1/acp", 80, PeerAuth::Token, None));
        assert!(url.is_err());
        let long = "d".repeat(MAX_DESCRIPTION_CHARS + 1);
        let big = store.upsert(draft("10.0.0.8", 443, PeerAuth::Token, Some(&long)));
        assert!(big.is_err());
        let public = store.upsert(draft("10.0.0.8", 443, PeerAuth::Token, None)).unwrap();
        assert!(public.tls);
        let v6 = store.upsert(draft("[::1]", 8701, PeerAuth::Google, None)).unwrap();
        assert!(!v6.tls);
        assert_eq!(v6.address, "[::1]");
    }

    #[test]
    fn omitted_description_on_update_keeps_the_stored_label() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = PeerStore::load(&PeerStore::path_in(dir.path())).unwrap();
        store.upsert(draft("127.0.0.1", 9, PeerAuth::Token, Some("keep me"))).unwrap();
        let updated = store.upsert(draft("127.0.0.1", 9, PeerAuth::Token, None)).unwrap();
        assert_eq!(updated.description, "keep me");
    }

    #[test]
    fn proxy_is_saved_preserved_on_omit_and_rejects_credentials_or_non_http() {
        let dir = tempfile::tempdir().unwrap();
        let path = PeerStore::path_in(dir.path());
        let mut store = PeerStore::load(&path).unwrap();
        let mut d = draft("remote.test", 443, PeerAuth::Token, None);
        d.proxy = Some("http://127.0.0.1:1080".into());
        let saved = store.upsert(d).unwrap();
        assert_eq!(saved.proxy.as_deref(), Some("http://127.0.0.1:1080"));
        assert_eq!(saved.to_tool_json(false)["proxy"], "http://127.0.0.1:1080");
        store.save().unwrap();

        let mut loaded = PeerStore::load(&path).unwrap();
        assert_eq!(loaded.get("a1").unwrap().proxy.as_deref(), Some("http://127.0.0.1:1080"));
        let updated = loaded.upsert(draft("remote.test", 443, PeerAuth::Token, None)).unwrap();
        assert_eq!(updated.proxy.as_deref(), Some("http://127.0.0.1:1080"));

        for bad in [
            "http://user:pass@127.0.0.1:1080",
            "socks5://127.0.0.1:1080",
            "https://127.0.0.1:1080",
            "http://127.0.0.1:1080/path",
            "http://127.0.0.1:1080?x=1",
        ] {
            let mut d = draft("other.test", 443, PeerAuth::Token, None);
            d.proxy = Some(bad.into());
            let err = loaded.upsert(d).unwrap_err().to_string();
            assert!(!err.contains("pass"), "error leaked credentials: {err}");
        }
    }
}
