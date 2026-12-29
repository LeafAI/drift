//! Authorization-code OAuth (PKCE S256) for Google, GitHub, and GitLab.
//!
//! The provider access token is not a drift session. A successful callback
//! creates a `drift_session` for the local user bound to the provider subject.
//! Refresh tokens are returned to the caller that presented one; they are not
//! written here.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cookie::session_cookie;
use crate::state::AuthState;
use drift_core::web_gate::{GateRequest, GateResponse, RouteKind};

const STATE_COOKIE: &str = "drift_oauth_state";
const ATTEMPT_TTL: Duration = Duration::from_secs(600);

/// A client secret. `Debug` never prints the value.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientSecret(String);

impl std::fmt::Debug for ClientSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClientSecret(redacted)")
    }
}

impl ClientSecret {
    fn expose(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub client_id: String,
    pub client_secret: ClientSecret,
    #[serde(default)]
    pub users: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitlabConfig {
    pub client_id: String,
    pub client_secret: ClientSecret,
    #[serde(default)]
    pub users: HashMap<String, String>,
    /// Defaults to `https://gitlab.com`.
    #[serde(default)]
    pub base_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthSettings {
    /// Origin used to build the redirect URI. No path, query, or userinfo.
    pub public_url: String,
    #[serde(default)]
    pub google: Option<ProviderConfig>,
    #[serde(default)]
    pub github: Option<ProviderConfig>,
    #[serde(default)]
    pub gitlab: Option<GitlabConfig>,
}

#[derive(Clone)]
struct Provider {
    name: &'static str,
    client_id: String,
    client_secret: ClientSecret,
    authorize_url: String,
    token_url: String,
    userinfo_url: String,
    scope: &'static str,
    /// Extra authorize query pairs, such as Google's offline consent.
    extra: &'static [(&'static str, &'static str)],
    users: HashMap<String, String>,
    subject: Subject,
}

#[derive(Clone, Copy)]
enum Subject {
    Sub,
    Id,
}

struct Attempt {
    provider: &'static str,
    verifier: String,
    next: Option<String>,
    expires: Instant,
}

#[derive(Default)]
pub struct OAuthBroker {
    public_url: String,
    providers: Vec<Provider>,
    pending: std::sync::Mutex<HashMap<String, Attempt>>,
}

impl std::fmt::Debug for OAuthBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.providers.iter().map(|p| p.name).collect();
        f.debug_struct("OAuthBroker").field("providers", &names).finish_non_exhaustive()
    }
}

impl OAuthSettings {
    pub fn into_broker(self) -> Result<OAuthBroker, String> {
        validate_public_url(&self.public_url)?;
        let mut providers = Vec::new();
        if let Some(cfg) = self.google {
            providers.push(provider_from(
                "google",
                cfg,
                "https://accounts.google.com/o/oauth2/v2/auth",
                "https://oauth2.googleapis.com/token",
                "https://openidconnect.googleapis.com/v1/userinfo",
                "openid email",
                &[("access_type", "offline"), ("prompt", "consent")],
                Subject::Sub,
            )?);
        }
        if let Some(cfg) = self.github {
            providers.push(provider_from(
                "github",
                cfg,
                "https://github.com/login/oauth/authorize",
                "https://github.com/login/oauth/access_token",
                "https://api.github.com/user",
                "read:user",
                &[],
                Subject::Id,
            )?);
        }
        if let Some(cfg) = self.gitlab {
            let base = cfg.base_url.unwrap_or_else(|| "https://gitlab.com".to_string());
            validate_public_url(&base)?;
            let base = base.trim_end_matches('/');
            providers.push(provider_from(
                "gitlab",
                ProviderConfig {
                    client_id: cfg.client_id,
                    client_secret: cfg.client_secret,
                    users: cfg.users,
                },
                &format!("{base}/oauth/authorize"),
                &format!("{base}/oauth/token"),
                &format!("{base}/api/v4/user"),
                "read_user",
                &[],
                Subject::Id,
            )?);
        }
        if providers.is_empty() {
            return Err("web.auth.oauth needs google, github, or gitlab".into());
        }
        Ok(OAuthBroker {
            public_url: self.public_url.trim_end_matches('/').to_string(),
            providers,
            pending: std::sync::Mutex::new(HashMap::new()),
        })
    }
}

#[allow(clippy::too_many_arguments)] // Explicit provider endpoint and scope configuration.
fn provider_from(
    name: &'static str,
    cfg: ProviderConfig,
    authorize: &str,
    token: &str,
    userinfo: &str,
    scope: &'static str,
    extra: &'static [(&'static str, &'static str)],
    subject: Subject,
) -> Result<Provider, String> {
    if cfg.client_id.is_empty() || cfg.client_secret.expose().is_empty() {
        return Err(format!("web.auth.oauth.{name}: client_id and client_secret are required"));
    }
    if cfg.users.is_empty() {
        return Err(format!("web.auth.oauth.{name}.users must bind at least one subject"));
    }
    for (subject_id, user) in &cfg.users {
        if subject_id.is_empty() || user.is_empty() {
            return Err(format!("web.auth.oauth.{name}.users has an empty subject or username"));
        }
    }
    Ok(Provider {
        name,
        client_id: cfg.client_id,
        client_secret: cfg.client_secret,
        authorize_url: authorize.to_string(),
        token_url: token.to_string(),
        userinfo_url: userinfo.to_string(),
        scope,
        extra,
        users: cfg.users,
        subject,
    })
}

fn validate_public_url(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| format!("web.auth.oauth public URL {url:?} must be http or https"))?;
    if rest.is_empty() || rest.ends_with('/') || rest.contains(['/', '?', '#', '@', ' ']) {
        return Err(format!(
            "web.auth.oauth public URL {url:?} must be an origin with no path, query, or userinfo"
        ));
    }
    Ok(())
}

/// `http://127.0.0.1:port/path` or `http://[::1]:port/path` only.
pub fn loopback_next(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("http://") else {
        return false;
    };
    if rest.contains(['@', '?', '#', ' ']) {
        return false;
    }
    let (host, after_host) = if let Some(rest) = rest.strip_prefix("[::1]") {
        ("[::1]", rest)
    } else if let Some(rest) = rest.strip_prefix("127.0.0.1") {
        ("127.0.0.1", rest)
    } else {
        return false;
    };
    let _ = host;
    let Some(after_colon) = after_host.strip_prefix(':') else {
        return false;
    };
    let Some((port, path)) = after_colon.split_once('/') else {
        return false;
    };
    let Ok(port) = port.parse::<u16>() else {
        return false;
    };
    port != 0 && path.starts_with(|c: char| c != '/') && !path.contains("//")
}

impl OAuthBroker {
    /// Public provider names only: no client IDs, secrets or allowlist entries.
    pub fn provider_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.providers.iter().map(|p| p.name)
    }

    pub fn enabled(&self) -> bool {
        !self.providers.is_empty()
    }

    pub fn route(&self, path: &str) -> Option<RouteKind> {
        let (name, action) = oauth_path(path)?;
        if self.providers.iter().all(|p| p.name != name) {
            return None;
        }
        match action {
            "start" | "callback" => Some(RouteKind::Navigation),
            "refresh" => Some(RouteKind::WithBody),
            _ => None,
        }
    }

    pub async fn handle(&self, state: &AuthState, request: GateRequest<'_>) -> GateResponse {
        let Some((name, action)) = oauth_path(request.path) else {
            return json_error(404, "not found");
        };
        let Some(provider) = self.providers.iter().find(|p| p.name == name) else {
            return json_error(404, "not found");
        };
        match action {
            "start" => self.start(provider, &request).await,
            "callback" => self.callback(state, provider, &request).await,
            "refresh" => self.refresh(state, provider, &request).await,
            _ => json_error(404, "not found"),
        }
    }

    async fn start(&self, provider: &Provider, request: &GateRequest<'_>) -> GateResponse {
        let next = query_param(request.query, "next");
        if let Some(next) = &next
            && !loopback_next(next)
        {
            return json_error(400, "next must be a loopback URL");
        }
        let verifier = random_token();
        let challenge = pkce_challenge(&verifier);
        let oauth_state = random_token();
        let redirect_uri = format!("{}/auth/oauth/{}/callback", self.public_url, provider.name);
        {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            pending.retain(|_, attempt| attempt.expires > now);
            pending.insert(
                oauth_state.clone(),
                Attempt { provider: provider.name, verifier, next, expires: now + ATTEMPT_TTL },
            );
        }
        let mut pairs = vec![
            ("response_type", "code".to_string()),
            ("client_id", provider.client_id.clone()),
            ("redirect_uri", redirect_uri),
            ("scope", provider.scope.to_string()),
            ("state", oauth_state.clone()),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256".to_string()),
        ];
        for (key, value) in provider.extra {
            pairs.push((key, (*value).to_string()));
        }
        let location = format!(
            "{}?{}",
            provider.authorize_url,
            pairs
                .iter()
                .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
                .collect::<Vec<_>>()
                .join("&")
        );
        redirect(location, vec![state_cookie(&oauth_state, request.client.secure)])
    }

    async fn callback(
        &self,
        auth: &AuthState,
        provider: &Provider,
        request: &GateRequest<'_>,
    ) -> GateResponse {
        let Some(oauth_state) = query_param(request.query, "state") else {
            return json_error(400, "sign-in failed");
        };
        let Some(cookie_state) = cookie_value(request.cookie.unwrap_or(""), STATE_COOKIE) else {
            return json_error(400, "sign-in failed");
        };
        if !ct_eq(&oauth_state, cookie_state) {
            return json_error(400, "sign-in failed");
        }
        let Some(code) = query_param(request.query, "code") else {
            return json_error(400, "sign-in failed");
        };
        let attempt = {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            pending.remove(&oauth_state)
        };
        let Some(attempt) = attempt else {
            return json_error(400, "sign-in failed");
        };
        if attempt.expires <= Instant::now() || attempt.provider != provider.name {
            return json_error(400, "sign-in failed");
        }
        let redirect_uri = format!("{}/auth/oauth/{}/callback", self.public_url, provider.name);
        let token = match exchange_code(provider, &code, &redirect_uri, &attempt.verifier).await {
            Ok(token) => token,
            Err(()) => return finish(400, "sign-in failed", request.client.secure),
        };
        let subject = match fetch_subject(provider, &token.access_token).await {
            Ok(subject) => subject,
            Err(()) => return finish(400, "sign-in failed", request.client.secure),
        };
        let Some(username) = provider.users.get(&subject) else {
            return finish(403, "unknown account", request.client.secure);
        };
        let session = auth.establish(
            username,
            Instant::now(),
            &format!("oauth:{}", provider.name),
            request.client.ip,
        );
        let cookie = session_cookie(&session, auth.sessions.policy().ttl, request.client.secure);
        if let Some(next) = attempt.next {
            let mut location = format!("{next}?drift_session={}", encode(session.as_str()));
            if let Some(refresh) = &token.refresh_token {
                location.push_str("&refresh_token=");
                location.push_str(&encode(refresh));
            }
            return redirect(location, vec![cookie, clear_state_cookie(request.client.secure)]);
        }
        redirect("/app".to_string(), vec![cookie, clear_state_cookie(request.client.secure)])
    }

    async fn refresh(
        &self,
        auth: &AuthState,
        provider: &Provider,
        request: &GateRequest<'_>,
    ) -> GateResponse {
        #[derive(Deserialize)]
        struct Body {
            refresh_token: String,
        }
        let Ok(body) = serde_json::from_slice::<Body>(request.body) else {
            return json_error(400, "authentication expired");
        };
        if body.refresh_token.is_empty() {
            return json_error(400, "authentication expired");
        }
        let renewed = match exchange_refresh(provider, &body.refresh_token).await {
            Ok(token) => token,
            Err(()) => return json_error(401, "authentication expired"),
        };
        let subject = match fetch_subject(provider, &renewed.access_token).await {
            Ok(subject) => subject,
            Err(()) => return json_error(401, "authentication expired"),
        };
        let Some(username) = provider.users.get(&subject) else {
            return json_error(403, "unknown account");
        };
        let session = auth.establish(
            username,
            Instant::now(),
            &format!("oauth-refresh:{}", provider.name),
            request.client.ip,
        );
        let cookie = session_cookie(&session, auth.sessions.policy().ttl, request.client.secure);
        let mut payload = serde_json::json!({"ok": true});
        if let Some(refresh) = renewed.refresh_token {
            payload["refresh_token"] = serde_json::Value::String(refresh);
        }
        GateResponse { status: 200, body: payload, headers: vec![("Set-Cookie".into(), cookie)] }
    }
}

struct TokenSet {
    access_token: String,
    refresh_token: Option<String>,
}

async fn exchange_code(
    provider: &Provider,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<TokenSet, ()> {
    post_token(
        provider,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
            ("client_id", provider.client_id.as_str()),
            ("client_secret", provider.client_secret.expose()),
        ],
    )
    .await
}

async fn exchange_refresh(provider: &Provider, refresh_token: &str) -> Result<TokenSet, ()> {
    post_token(
        provider,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", provider.client_id.as_str()),
            ("client_secret", provider.client_secret.expose()),
        ],
    )
    .await
}

/// A connection that cannot be made is given up soon, so that there is time to try again.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const CONNECT_ATTEMPTS: u32 = 3;

fn client() -> Result<reqwest::Client, ()> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| ())
}

/// Sends a request, again if there was no connection: nothing was sent then, so a code that can be
/// used once is still good. Says in the log why it failed, never what was sent.
async fn send(
    provider: &Provider,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, ()> {
    let mut attempt = 1;
    loop {
        match request.try_clone().ok_or(())?.send().await {
            Ok(response) if response.status().is_success() => return Ok(response),
            Ok(response) => {
                let (name, status) = (provider.name, response.status());
                tracing::warn!("sign-in: {name} answered {status}");
                return Err(());
            }
            Err(e) => {
                let again = e.is_connect() && attempt < CONNECT_ATTEMPTS;
                let why = if e.is_connect() {
                    "no connection"
                } else if e.is_timeout() {
                    "no answer in time"
                } else {
                    "the request failed"
                };
                tracing::warn!("sign-in: {}: {why} (attempt {attempt})", provider.name);
                if !again {
                    return Err(());
                }
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
    }
}

async fn post_token(provider: &Provider, fields: &[(&str, &str)]) -> Result<TokenSet, ()> {
    let client = client()?;
    let body = fields
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let request = client
        .post(&provider.token_url)
        .header("accept", "application/json")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body);
    let response = send(provider, request).await?;
    let value: serde_json::Value = response.json().await.map_err(|_| ())?;
    let Some(access_token) = value.get("access_token").and_then(|v| v.as_str()) else {
        tracing::warn!("sign-in: {} gave no access token", provider.name);
        return Err(());
    };
    let access_token = access_token.to_string();
    if access_token.is_empty() {
        return Err(());
    }
    let refresh_token = value
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(TokenSet { access_token, refresh_token })
}

async fn fetch_subject(provider: &Provider, access_token: &str) -> Result<String, ()> {
    let client = client()?;
    let request = client
        .get(&provider.userinfo_url)
        .header("authorization", format!("Bearer {access_token}"))
        .header("accept", "application/json")
        .header("user-agent", "drift");
    let response = send(provider, request).await?;
    let value: serde_json::Value = response.json().await.map_err(|_| ())?;
    let subject = match provider.subject {
        Subject::Sub => value.get("sub").and_then(|v| v.as_str()).map(str::to_string),
        Subject::Id => value.get("id").and_then(|v| {
            v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_string))
        }),
    };
    subject.filter(|s| !s.is_empty()).ok_or(())
}

fn oauth_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/auth/oauth/")?;
    let (name, action) = rest.split_once('/')?;
    if name.is_empty() || action.is_empty() || action.contains('/') {
        return None;
    }
    Some((name, action))
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=')?;
        if name == key {
            return Some(percent_decode(value));
        }
    }
    None
}

fn cookie_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        (key == name && !value.is_empty()).then_some(value)
    })
}

fn state_cookie(state: &str, secure: bool) -> String {
    let mut c =
        format!("{STATE_COOKIE}={state}; Path=/auth/oauth; Max-Age=600; HttpOnly; SameSite=Lax");
    if secure {
        c.push_str("; Secure");
    }
    c
}

fn clear_state_cookie(secure: bool) -> String {
    let mut c = format!("{STATE_COOKIE}=; Path=/auth/oauth; Max-Age=0; HttpOnly; SameSite=Lax");
    if secure {
        c.push_str("; Secure");
    }
    c
}

fn redirect(location: String, cookies: Vec<String>) -> GateResponse {
    if location.contains(['\r', '\n']) {
        return json_error(400, "sign-in failed");
    }
    let mut headers = vec![("Location".into(), location)];
    for cookie in cookies {
        if !cookie.contains(['\r', '\n']) {
            headers.push(("Set-Cookie".into(), cookie));
        }
    }
    GateResponse { status: 302, body: serde_json::json!({"ok": true}), headers }
}

fn finish(status: u16, error: &'static str, secure: bool) -> GateResponse {
    let mut response = json_error(status, error);
    response.headers.push(("Set-Cookie".into(), clear_state_cookie(secure)));
    response
}

fn json_error(status: u16, error: &'static str) -> GateResponse {
    GateResponse { status, body: serde_json::json!({"error": error}), headers: vec![] }
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
    b64url(&bytes)
}

fn pkce_challenge(verifier: &str) -> String {
    b64url(&Sha256::digest(verifier.as_bytes()))
}

fn b64url(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | bytes[i + 2] as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(T[((n >> 6) & 63) as usize] as char);
        out.push(T[(n & 63) as usize] as char);
        i += 3;
    }
    if i < bytes.len() {
        let b0 = bytes[i] as u32;
        let b1 = bytes.get(i + 1).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8);
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(T[((n >> 6) & 63) as usize] as char);
        }
    }
    out
}

fn encode(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::AuditLog;
    use crate::password::UserTable;
    use crate::session::SessionPolicy;
    use crate::state::AuthState;
    use crate::throttle::ThrottlePolicy;
    use drift_core::web_gate::ClientInfo;
    use std::net::IpAddr;
    use std::sync::Arc;

    fn settings() -> OAuthSettings {
        serde_json::from_str(
            r#"{
                "public_url": "http://127.0.0.1:9",
                "google": {
                    "client_id": "cid",
                    "client_secret": "super-secret",
                    "users": {"sub-1": "alice"}
                }
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn percent_decoder_accepts_unicode_without_panicking() {
        assert_eq!(percent_decode("%世"), "%世");
        assert_eq!(percent_decode("%E4%B8%96"), "世");
    }

    #[test]
    fn debug_hides_the_client_secret_and_loopback_next_is_strict() {
        let rendered = format!("{:?}", settings());
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(rendered.contains("redacted"));
        assert!(loopback_next("http://127.0.0.1:43123/cb/abc"));
        assert!(loopback_next("http://[::1]:43123/cb/abc"));
        assert!(!loopback_next("https://127.0.0.1:1/cb"));
        assert!(!loopback_next("http://127.0.0.1:1/cb?x=1"));
        assert!(!loopback_next("http://evil.com:1/cb"));
        assert!(!loopback_next("http://user@127.0.0.1:1/cb"));
    }

    #[test]
    fn pkce_challenge_is_s256_without_padding() {
        let challenge = pkce_challenge("verifier-value");
        assert!(!challenge.contains(['+', '/', '=']));
        assert_eq!(challenge.len(), 43);
    }

    #[tokio::test]
    async fn start_redirects_to_google_with_pkce_and_offline_access() {
        let broker = settings().into_broker().unwrap();
        let response = broker
            .start(
                &broker.providers[0],
                &GateRequest {
                    path: "/auth/oauth/google/start",
                    client: client(),
                    cookie: None,
                    query: "",
                    body: b"",
                },
            )
            .await;
        assert_eq!(response.status, 302);
        let location = header(&response, "Location");
        assert!(location.contains("code_challenge_method=S256"), "{location}");
        assert!(location.contains("access_type=offline"), "{location}");
        assert!(location.contains("prompt=consent"), "{location}");
        assert!(!location.contains("super-secret"), "{location}");
        let cookie = header(&response, "Set-Cookie");
        assert!(cookie.contains("SameSite=Lax") && cookie.contains("HttpOnly"));
    }

    #[tokio::test]
    async fn callback_binds_the_subject_and_does_not_return_the_provider_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_provider(listener));
        let mut broker = settings().into_broker().unwrap();
        let base = format!("http://127.0.0.1:{port}");
        broker.providers[0].token_url = format!("{base}/token");
        broker.providers[0].userinfo_url = format!("{base}/userinfo");
        let start = broker
            .start(
                &broker.providers[0],
                &GateRequest {
                    path: "/auth/oauth/google/start",
                    client: client(),
                    cookie: None,
                    query: "next=http://127.0.0.1:43111/cb/one",
                    body: b"",
                },
            )
            .await;
        let location = header(&start, "Location");
        let oauth_state = location.split("state=").nth(1).unwrap().split('&').next().unwrap();
        let cookie = header(&start, "Set-Cookie");
        let auth = auth_state();
        let response = broker
            .callback(
                &auth,
                &broker.providers[0],
                &GateRequest {
                    path: "/auth/oauth/google/callback",
                    client: client(),
                    cookie: Some(&cookie),
                    query: &format!("code=the-code&state={oauth_state}"),
                    body: b"",
                },
            )
            .await;
        assert_eq!(response.status, 302, "{:?}", response.body);
        let next = header(&response, "Location");
        assert!(next.starts_with("http://127.0.0.1:43111/cb/one?"), "{next}");
        assert!(next.contains("drift_session="));
        assert!(next.contains("refresh_token=refresh-1"));
        assert!(!next.contains("access-1"));
        assert!(!format!("{:?}", response.body).contains("access-1"));
        let session = header(&response, "Set-Cookie");
        assert!(session.contains("drift_session="));
        assert!(auth.user_for_cookie(Some(&session), Instant::now()).as_deref() == Some("alice"));
    }

    #[tokio::test]
    async fn a_sign_in_survives_a_connection_that_cannot_be_made_at_first() {
        let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        let mut broker = settings().into_broker().unwrap();
        broker.providers[0].token_url = format!("http://{addr}/token");
        let provider = &broker.providers[0];
        assert!(exchange_code(provider, "c", "r", "v").await.is_err(), "nobody listens");

        // Takes the first connections only when the client has given up on one.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        let late = async {
            tokio::task::yield_now().await;
            socket.set_reuseaddr(true).unwrap();
            socket.bind(addr).unwrap();
            let listener = socket.listen(8).unwrap();
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let body = r#"{"access_token":"a"}"#;
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, answer.as_bytes()).await;
        };
        let (token, ()) = tokio::join!(exchange_code(provider, "c", "r", "v"), late);
        assert_eq!(token.map(|t| t.access_token), Ok("a".to_string()));
    }

    #[tokio::test]
    async fn refresh_failure_does_not_echo_the_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let body =
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, body.as_bytes()).await;
        });
        let mut broker = settings().into_broker().unwrap();
        broker.providers[0].token_url = format!("http://127.0.0.1:{port}/token");
        let secret = "refresh-should-not-leak";
        let owned = serde_json::json!({"refresh_token": secret}).to_string();
        let response = broker
            .refresh(
                &auth_state(),
                &broker.providers[0],
                &GateRequest {
                    path: "/auth/oauth/google/refresh",
                    client: client(),
                    cookie: None,
                    query: "",
                    body: owned.as_bytes(),
                },
            )
            .await;
        let rendered = response.body.to_string();
        assert_eq!(response.status, 401);
        assert!(rendered.contains("authentication expired"));
        assert!(!rendered.contains(secret), "{rendered}");
    }

    // Exercise each provider's subject format and the shared token exchange
    // against HTTP mocks. Endpoint substitution is private to this test;
    // Google/GitHub production URLs remain fixed.
    #[tokio::test]
    async fn all_providers_complete_browser_login_and_enforce_subject_allowlist() {
        use wiremock::matchers::{header as match_header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let cfg: OAuthSettings = serde_json::from_value(serde_json::json!({
            "public_url": "https://drift.example",
            "google": {"client_id":"google-client", "client_secret":"test-secret", "users":{"sub-1":"alice"}},
            "github": {"client_id":"github-client", "client_secret":"test-secret", "users":{"42":"bob"}},
            "gitlab": {"client_id":"gitlab-client", "client_secret":"test-secret", "users":{"42":"carol"}}
        })).unwrap();
        let mut broker = cfg.into_broker().unwrap();
        for (name, username, profile, unknown) in [
            (
                "google",
                "alice",
                serde_json::json!({"sub":"sub-1","email":"untrusted@example.test"}),
                serde_json::json!({"sub":"other"}),
            ),
            (
                "github",
                "bob",
                serde_json::json!({"id":42,"login":"untrusted"}),
                serde_json::json!({"id":43}),
            ),
            (
                "gitlab",
                "carol",
                serde_json::json!({"id":42,"username":"untrusted"}),
                serde_json::json!({"id":43}),
            ),
        ] {
            let mock = MockServer::start().await;
            let provider = broker.providers.iter_mut().find(|p| p.name == name).unwrap();
            provider.token_url = format!("{}/token", mock.uri());
            provider.userinfo_url = format!("{}/userinfo", mock.uri());
            for (code, access, data) in
                [("allow", "access-allow", profile), ("deny", "access-deny", unknown)]
            {
                Mock::given(method("POST"))
                    .and(path("/token"))
                    .and(move |r: &wiremock::Request| {
                        let mut u = reqwest::Url::parse("http://localhost").unwrap();
                        u.set_query(Some(std::str::from_utf8(&r.body).unwrap()));
                        let q: HashMap<_, _> = u.query_pairs().into_owned().collect();
                        q.get("code").is_some_and(|v| v == code)
                            && q.get("grant_type").is_some_and(|v| v == "authorization_code")
                            && q.get("client_id").is_some_and(|v| v == &format!("{name}-client"))
                            && q.get("client_secret").is_some_and(|v| v == "test-secret")
                            && q.get("redirect_uri").is_some_and(|v| {
                                v == &format!("https://drift.example/auth/oauth/{name}/callback")
                            })
                            && q.get("code_verifier").is_some_and(|v| v.len() == 43)
                    })
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "access_token":access, "refresh_token":"refresh-private"
                    })))
                    .expect(1)
                    .mount(&mock)
                    .await;
                Mock::given(method("GET"))
                    .and(path("/userinfo"))
                    .and(match_header("authorization", format!("Bearer {access}").as_str()))
                    .respond_with(ResponseTemplate::new(200).set_body_json(data))
                    .expect(1)
                    .mount(&mock)
                    .await;
            }
            let auth = auth_state();
            for (code, status) in [("allow", 302), ("deny", 403)] {
                let start = broker
                    .handle(
                        &auth,
                        GateRequest {
                            path: &format!("/auth/oauth/{name}/start"),
                            client: ClientInfo { secure: true, ..client() },
                            cookie: None,
                            query: "",
                            body: b"",
                        },
                    )
                    .await;
                assert_eq!(start.status, 302);
                let cookie = header(&start, "Set-Cookie");
                assert!(cookie.contains("; Secure"));
                let url = reqwest::Url::parse(&header(&start, "Location")).unwrap();
                let q: HashMap<_, _> = url.query_pairs().collect();
                let result = broker
                    .handle(
                        &auth,
                        GateRequest {
                            path: &format!("/auth/oauth/{name}/callback"),
                            client: ClientInfo { secure: true, ..client() },
                            cookie: Some(&cookie),
                            query: &format!("code={code}&state={}", q["state"]),
                            body: b"",
                        },
                    )
                    .await;
                assert_eq!(result.status, status, "{name}: {:?}", result.body);
                assert!(
                    !format!("{:?} {:?}", result.body, result.headers).contains("refresh-private")
                );
                assert!(
                    !format!("{:?} {:?}", result.body, result.headers).contains("access-allow")
                );
                if code == "allow" {
                    assert_eq!(header(&result, "Location"), "/app");
                    let session = header(&result, "Set-Cookie");
                    assert!(session.contains("HttpOnly") && session.contains("; Secure"));
                    assert_eq!(
                        auth.user_for_cookie(Some(&session), Instant::now()).as_deref(),
                        Some(username)
                    );
                } else {
                    assert!(
                        !result
                            .headers
                            .iter()
                            .any(|(_, value)| value.starts_with("drift_session="))
                    );
                    assert_eq!(result.body["error"], "unknown account");
                }
            }
            mock.verify().await;
        }
    }

    #[tokio::test]
    async fn expired_oauth_attempt_cannot_be_exchanged() {
        let broker = settings().into_broker().unwrap();
        let auth = auth_state();
        let start = broker
            .handle(
                &auth,
                GateRequest {
                    path: "/auth/oauth/google/start",
                    client: client(),
                    cookie: None,
                    query: "",
                    body: b"",
                },
            )
            .await;
        let cookie = header(&start, "Set-Cookie");
        let state = cookie_value(&cookie, STATE_COOKIE).unwrap();
        broker.pending.lock().unwrap().get_mut(state).unwrap().expires =
            Instant::now() - Duration::from_secs(1);
        let response = broker
            .handle(
                &auth,
                GateRequest {
                    path: "/auth/oauth/google/callback",
                    client: client(),
                    cookie: Some(&cookie),
                    query: &format!("state={state}&code=fake"),
                    body: b"",
                },
            )
            .await;
        assert_eq!(response.status, 400);
        assert!(broker.pending.lock().unwrap().is_empty());
    }

    fn client() -> ClientInfo {
        ClientInfo { ip: IpAddr::from([127, 0, 0, 1]), secure: false }
    }

    fn header(response: &GateResponse, name: &str) -> String {
        response
            .headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    }

    fn auth_state() -> Arc<AuthState> {
        AuthState::with_limits(
            UserTable::new(Vec::<(String, String)>::new()).unwrap(),
            SessionPolicy { ttl: Duration::from_secs(3600), idle: Duration::from_secs(600) },
            ThrottlePolicy {
                max_failures: 5,
                window: Duration::from_secs(60),
                base_lockout: Duration::from_secs(30),
                max_lockout: Duration::from_secs(60),
            },
            AuditLog::to_file(
                std::env::temp_dir().join(format!("oauth-audit-{}.log", std::process::id())),
            ),
            Default::default(),
        )
    }

    async fn fake_provider(listener: tokio::net::TcpListener) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = if req.contains("POST /token") {
                r#"{"access_token":"access-1","refresh_token":"refresh-1"}"#
            } else if req.contains("GET /userinfo") {
                assert!(req.contains("Bearer access-1"), "{req}");
                r#"{"sub":"sub-1"}"#
            } else {
                "{}"
            };
            let raw = format!(
                "HTTP/1.1 200 OK
Content-Type: application/json
Content-Length: {}
Connection: close

{body}",
                body.len()
            );
            let _ = sock.write_all(raw.as_bytes()).await;
        }
    }
}
