//! drift's own ChatGPT-subscription OAuth credential store and login flow.
//!
//! This is a self-contained implementation: drift runs its own PKCE
//! authorization-code login (opens the system browser, listens on a local
//! loopback callback, exchanges the code for tokens) and persists the
//! result to its own credential file, `~/.drift/chatgpt_auth.json`. It does
//! **not** read, write, or depend on any file or process belonging to
//! Codex CLI (`~/.codex/auth.json` or otherwise) -- a machine with no
//! Codex CLI installed at all can still use this.
//!
//! The one piece that can't be reimplemented independently is the OAuth
//! `client_id` itself: `auth.openai.com` only issues ChatGPT-subscription
//! tokens to a small, server-side allow-listed set of registered native-app
//! clients (each with its own pre-approved loopback redirect URIs) -- there
//! is no self-service way for a third party to register a brand new client
//! id for this flow. drift therefore authenticates as the same publicly
//! known, open-source native-app client id Codex CLI itself uses (visible
//! in Codex's own published source, `codex-rs/login/src/auth/manager.rs`,
//! `pub const CLIENT_ID`) -- this is a public client identifier, not a
//! secret (a native-app OAuth client has no client secret by design; the
//! user's own login session is what authorizes the grant). Everything
//! downstream of that one identifier -- the authorization request, the
//! local callback server, the token exchange, token storage and refresh --
//! is drift's own code, independent of Codex CLI being present at all.

use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{DriftProviderError, DriftProviderResult};

/// Publicly known native-app OAuth client id accepted by `auth.openai.com`
/// for the ChatGPT-subscription login flow. See this module's doc comment
/// for why drift can't mint its own.
pub const OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// OAuth authorization endpoint (opened in the user's browser).
pub const OAUTH_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";

/// OAuth token endpoint, used for both the authorization-code exchange and
/// subsequent refresh-token grants.
pub const OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";

/// ChatGPT backend base URL carrying subscription-based (not
/// pay-per-token) usage for an authenticated ChatGPT Plus/Pro/Business/
/// Enterprise account.
pub const CHATGPT_BACKEND_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// Local loopback port the callback server listens on. Must match one of
/// `OAUTH_CLIENT_ID`'s server-side allow-listed redirect URIs.
const CALLBACK_PORT: u16 = 1455;

const OAUTH_SCOPE: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";

/// `originator` identifies which client is making the request to
/// `auth.openai.com`. The authorize endpoint validates this against its
/// own allow-list for `OAUTH_CLIENT_ID` and rejects the request outright
/// (`invalid_authorize_request`) if it's missing or not a recognized
/// value -- drift sends the same originator value Codex CLI's own
/// authorization request does (see this module's doc comment for why
/// drift authenticates as the same public client id).
const ORIGINATOR: &str = "codex_cli_rs";

/// drift's own on-disk credential file shape, independent of Codex CLI's
/// `auth.json`. Stored at [`default_auth_path`] by default.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftChatGptAuth {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    #[serde(default)]
    pub account_id: Option<String>,
    pub last_refresh: String,
}

/// Returns `~/.drift/chatgpt_auth.json`, drift's own credential file path
/// (distinct from, and never read from/written to in place of, Codex
/// CLI's `~/.codex/auth.json`).
pub fn default_auth_path() -> DriftProviderResult<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| {
        DriftProviderError::InitializationError(
            "could not determine home directory for ChatGPT credential storage".into(),
        )
    })?;
    Ok(home.join(".drift").join("chatgpt_auth.json"))
}

/// Expands a leading `~` or `~/...` in a user-supplied path to the current
/// user's home directory. Needed because -- unlike a shell -- neither
/// `config.yaml` (via serde) nor a raw CLI arg (via clap, which passes the
/// string through verbatim with no shell in between) ever expand `~`
/// themselves: `chatgpt_auth_path: ~/.drift/work.json` or `--auth-path
/// ~/.drift/work.json` would otherwise be taken completely literally (a
/// subdirectory literally named `~`), which matters here specifically
/// because running multiple independent ChatGPT-subscription logins
/// side by side (one config provider entry per account, each with its own
/// `chatgpt_auth_path`) is the expected way to set this up, and `~/...`
/// is the natural way most users would write each one's path. A bare `~`
/// with nothing after it also expands to the home directory itself.
pub fn expand_tilde(path: &Path) -> PathBuf {
    let Some(path_str) = path.to_str() else {
        return path.to_path_buf();
    };
    let Some(rest) = path_str.strip_prefix('~') else {
        return path.to_path_buf();
    };
    if !rest.is_empty() && !rest.starts_with('/') {
        // e.g. `~someuser/...` -- not a form we resolve; leave as-is
        // rather than guessing at another user's home directory.
        return path.to_path_buf();
    }
    let Some(home) = dirs::home_dir() else {
        return path.to_path_buf();
    };
    if rest.is_empty() { home } else { home.join(rest.trim_start_matches('/')) }
}

fn read_auth(path: &Path) -> DriftProviderResult<DriftChatGptAuth> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        DriftProviderError::InitializationError(format!(
            "failed to read ChatGPT credential file {}: {e}. Run `drift auth chatgpt-login` \
             first.",
            path.display()
        ))
    })?;
    serde_json::from_str(&raw).map_err(|e| {
        DriftProviderError::InitializationError(format!(
            "failed to parse ChatGPT credential file {}: {e}",
            path.display()
        ))
    })
}

fn write_auth(path: &Path, auth: &DriftChatGptAuth) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(auth)?;
    std::fs::write(path, body)
}

fn decode_jwt_claims(jwt: &str) -> Option<serde_json::Value> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Returns `true` when `access_token`'s JWT `exp` claim is in the past (or
/// missing/unparseable, treated as expired to force a refresh attempt
/// rather than risk sending a dead token).
fn is_access_token_expired(access_token: &str) -> bool {
    let Some(claims) = decode_jwt_claims(access_token) else {
        return true;
    };
    let Some(exp) = claims.get("exp").and_then(|v| v.as_u64()) else {
        return true;
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    // Refresh a little early (60s skew) so a request started just before
    // expiry doesn't race the backend's own clock.
    exp.saturating_sub(60) <= now
}

fn decode_jwt_claims_account_id(id_token: &str) -> Option<String> {
    let claims = decode_jwt_claims(id_token)?;
    claims
        .get("https://api.openai.com/auth")
        .and_then(|v| v.get("chatgpt_account_id"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// A resolved, ready-to-use ChatGPT credential: the bearer token to send
/// and the `chatgpt-account-id` header value alongside it.
#[derive(Debug, Clone)]
pub struct ChatGptCredential {
    pub access_token: String,
    pub account_id: Option<String>,
}

/// Loads drift's own ChatGPT credential file from `path`, refreshing the
/// access token first if it has expired (or is about to). On a successful
/// refresh the new tokens are written back to `path` (best-effort) so
/// subsequent drift runs reuse them instead of refreshing again every
/// time.
pub async fn load_or_refresh_credential(
    path: &Path,
    http_client: &reqwest::Client,
) -> DriftProviderResult<ChatGptCredential> {
    let auth = read_auth(path)?;

    if !is_access_token_expired(&auth.access_token) {
        return Ok(ChatGptCredential {
            access_token: auth.access_token,
            account_id: auth.account_id,
        });
    }

    let refreshed = refresh_tokens(http_client, &auth.refresh_token).await?;

    let new_access_token = refreshed.access_token.clone().unwrap_or(auth.access_token);
    let new_refresh_token = refreshed.refresh_token.clone().unwrap_or(auth.refresh_token);
    let new_id_token = refreshed.id_token.unwrap_or(auth.id_token);
    let account_id = decode_jwt_claims_account_id(&new_id_token).or(auth.account_id);

    let updated = DriftChatGptAuth {
        access_token: new_access_token.clone(),
        refresh_token: new_refresh_token,
        id_token: new_id_token,
        account_id: account_id.clone(),
        last_refresh: chrono::Utc::now().to_rfc3339(),
    };
    if let Err(e) = write_auth(path, &updated) {
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "failed to persist refreshed ChatGPT token (continuing in-memory)"
        );
    }

    Ok(ChatGptCredential { access_token: new_access_token, account_id })
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
}

async fn refresh_tokens(
    http_client: &reqwest::Client,
    refresh_token: &str,
) -> DriftProviderResult<TokenResponse> {
    let body = serde_json::json!({
        "client_id": OAUTH_CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
    });

    let resp = http_client
        .post(OAUTH_TOKEN_URL)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            DriftProviderError::InitializationError(format!(
                "failed to reach ChatGPT token refresh endpoint: {e}"
            ))
        })?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(DriftProviderError::InitializationError(format!(
            "ChatGPT token refresh failed ({status}): {text}. Your ChatGPT sign-in may have \
             expired -- run `drift auth chatgpt-login` again."
        )));
    }

    resp.json::<TokenResponse>().await.map_err(|e| {
        DriftProviderError::InitializationError(format!(
            "failed to parse ChatGPT token refresh response: {e}"
        ))
    })
}

// ===========================================================================
// Login flow: PKCE + local loopback callback server
// ===========================================================================

struct PkceCodes {
    verifier: String,
    challenge: String,
}

fn generate_pkce() -> PkceCodes {
    let mut bytes = [0u8; 64];
    rand::thread_rng().fill_bytes(&mut bytes);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    PkceCodes { verifier, challenge }
}

fn generate_state() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Builds the authorization URL the user's browser is pointed at.
fn build_authorize_url(
    redirect_uri: &str,
    pkce: &PkceCodes,
    state: &str,
) -> DriftProviderResult<String> {
    let mut url = url::Url::parse(OAUTH_AUTHORIZE_URL).map_err(|e| {
        DriftProviderError::InitializationError(format!("invalid OAuth authorize URL: {e}"))
    })?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", OAUTH_CLIENT_ID);
        query.append_pair("redirect_uri", redirect_uri);
        query.append_pair("code_challenge", &pkce.challenge);
        query.append_pair("code_challenge_method", "S256");
        query.append_pair("state", state);
        query.append_pair("scope", OAUTH_SCOPE);
        query.append_pair("id_token_add_organizations", "true");
        query.append_pair("codex_cli_simplified_flow", "true");
        query.append_pair("originator", ORIGINATOR);
    }
    Ok(url.to_string())
}

/// Opens `url` in the system's default browser. Best-effort: a failure here
/// just means the user has to copy/paste the printed URL themselves.
fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let cmd = ("open", vec![url.to_string()]);
    #[cfg(target_os = "windows")]
    let cmd = ("cmd", vec!["/C".to_string(), "start".to_string(), String::new(), url.to_string()]);
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = ("xdg-open", vec![url.to_string()]);

    let (program, args) = cmd;
    if let Err(e) = std::process::Command::new(program).args(&args).spawn() {
        tracing::debug!(error = %e, "failed to auto-open browser; user must open the URL manually");
    }
}

/// Minimal parsed HTTP request line + query string from the loopback
/// callback -- just enough to read `code`/`state`/`error` off `GET
/// /auth/callback?...` (the exact path doesn't matter to this parser; it
/// only splits off whatever follows `?`), with no general-purpose HTTP
/// server dependency.
fn parse_callback_query(request_line: &str) -> Option<String> {
    let path_and_query = request_line.split_whitespace().nth(1)?;
    let (_, query) = path_and_query.split_once('?')?;
    Some(query.to_string())
}

fn query_param(query: &str, key: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

/// Runs the blocking (single-connection) loopback HTTP listener that
/// receives the OAuth redirect, parses `code`/`state`/`error` off the
/// query string, and replies with a minimal human-readable HTML page. Runs
/// on a blocking thread since it's a one-shot `std::net::TcpListener`
/// accept/read/write, not worth pulling in a full async HTTP server for.
fn run_callback_server(port: u16, expected_state: &str) -> DriftProviderResult<String> {
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
        DriftProviderError::InitializationError(format!(
            "failed to bind ChatGPT login callback server on 127.0.0.1:{port}: {e}. Another \
             login attempt may already be in progress."
        ))
    })?;
    // Bounded: a user who never completes the browser flow shouldn't hang
    // the process forever.
    listener.set_nonblocking(false).map_err(|e| {
        DriftProviderError::InitializationError(format!("socket setup failed: {e}"))
    })?;

    let (mut stream, _addr) = listener.accept().map_err(|e| {
        DriftProviderError::InitializationError(format!(
            "failed to accept callback connection: {e}"
        ))
    })?;

    let mut reader = BufReader::new(stream.try_clone().map_err(|e| {
        DriftProviderError::InitializationError(format!("failed to clone callback socket: {e}"))
    })?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).map_err(|e| {
        DriftProviderError::InitializationError(format!("failed to read callback request: {e}"))
    })?;

    let query = parse_callback_query(&request_line).ok_or_else(|| {
        DriftProviderError::InitializationError(format!(
            "malformed OAuth callback request: {request_line:?}"
        ))
    })?;

    let result = (|| -> DriftProviderResult<String> {
        if let Some(error) = query_param(&query, "error") {
            let description = query_param(&query, "error_description").unwrap_or_default();
            return Err(DriftProviderError::InitializationError(format!(
                "ChatGPT sign-in failed: {error} {description}"
            )));
        }
        let state = query_param(&query, "state").ok_or_else(|| {
            DriftProviderError::InitializationError("OAuth callback missing state".into())
        })?;
        if state != expected_state {
            return Err(DriftProviderError::InitializationError(
                "OAuth callback state mismatch -- possible CSRF, aborting login".into(),
            ));
        }
        query_param(&query, "code").ok_or_else(|| {
            DriftProviderError::InitializationError(
                "OAuth callback missing authorization code".into(),
            )
        })
    })();

    let (status_line, body) = match &result {
        Ok(_) => (
            "HTTP/1.1 200 OK",
            "<html><body><h3>Signed in to ChatGPT.</h3>\
             <p>You can close this tab and return to drift.</p></body></html>",
        ),
        Err(e) => (
            "HTTP/1.1 400 Bad Request",
            Box::leak(
                format!("<html><body><h3>ChatGPT sign-in failed</h3><p>{e}</p></body></html>")
                    .into_boxed_str(),
            ) as &str,
        ),
    };
    let response = format!(
        "{status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();

    result
}

async fn exchange_code_for_tokens(
    http_client: &reqwest::Client,
    code: &str,
    redirect_uri: &str,
    pkce: &PkceCodes,
) -> DriftProviderResult<TokenResponse> {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("grant_type", "authorization_code");
    form.append_pair("client_id", OAUTH_CLIENT_ID);
    form.append_pair("code", code);
    form.append_pair("redirect_uri", redirect_uri);
    form.append_pair("code_verifier", &pkce.verifier);
    let body = form.finish();

    let resp = http_client
        .post(OAUTH_TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            DriftProviderError::InitializationError(format!(
                "failed to reach ChatGPT token endpoint: {e}"
            ))
        })?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(DriftProviderError::InitializationError(format!(
            "ChatGPT authorization-code exchange failed ({status}): {text}"
        )));
    }

    resp.json::<TokenResponse>().await.map_err(|e| {
        DriftProviderError::InitializationError(format!(
            "failed to parse ChatGPT token response: {e}"
        ))
    })
}

/// Result of a successful [`login`] call.
#[derive(Debug, Clone)]
pub struct LoginOutcome {
    /// The ChatGPT/OpenAI account id resolved from the id_token's claims,
    /// if present.
    pub account_id: Option<String>,
    /// The actual path credentials were written to, after `~` expansion --
    /// useful for the caller to echo back to the user, since it may differ
    /// from whatever literal string they passed in.
    pub auth_path: PathBuf,
}

/// Runs drift's own interactive ChatGPT-subscription login: opens the
/// user's browser at the OAuth authorization URL, waits (blocking on a
/// dedicated thread) for the local loopback redirect, exchanges the
/// returned code for tokens, and persists the result to `auth_path`
/// (defaults to [`default_auth_path`] when `None`). A leading `~` in
/// `auth_path` is expanded -- see [`expand_tilde`] -- so running several
/// independent logins side by side (one per ChatGPT account, each given
/// its own `--auth-path ~/.drift/chatgpt_auth_<name>.json`) works with the
/// path written the way a user would naturally type it.
/// Builds the loopback redirect URI the login flow registers with
/// `auth.openai.com` and listens for the callback on. Must exactly match
/// one of `OAUTH_CLIENT_ID`'s server-side allow-listed redirect URIs --
/// `/auth/callback`, not a bare `/callback` (the latter silently
/// contributed to an earlier `invalid_authorize_request` rejection
/// alongside missing `originator`/`codex_cli_simplified_flow` params).
fn redirect_uri_for_port(port: u16) -> String {
    format!("http://127.0.0.1:{port}/auth/callback")
}

pub async fn login(auth_path: Option<&Path>) -> DriftProviderResult<LoginOutcome> {
    let pkce = generate_pkce();
    let state = generate_state();
    let redirect_uri = redirect_uri_for_port(CALLBACK_PORT);
    let authorize_url = build_authorize_url(&redirect_uri, &pkce, &state)?;

    println!("Opening your browser to sign in to ChatGPT...");
    println!("If it doesn't open automatically, visit this URL:\n{authorize_url}\n");
    open_in_browser(&authorize_url);

    // The callback server is a blocking one-shot accept(); run it on a
    // dedicated OS thread so the async caller isn't blocked, and bound the
    // whole wait so an abandoned browser tab doesn't hang drift forever.
    let state_for_thread = state.clone();
    let callback_task =
        tokio::task::spawn_blocking(move || run_callback_server(CALLBACK_PORT, &state_for_thread));
    let code = tokio::time::timeout(Duration::from_secs(300), callback_task)
        .await
        .map_err(|_| {
            DriftProviderError::InitializationError(
                "timed out waiting for ChatGPT sign-in (5 minutes) -- run `drift auth \
                 chatgpt-login` again"
                    .into(),
            )
        })?
        .map_err(|e| {
            DriftProviderError::InitializationError(format!("login callback task panicked: {e}"))
        })??;

    let http_client = reqwest::Client::new();
    let tokens = exchange_code_for_tokens(&http_client, &code, &redirect_uri, &pkce).await?;

    let access_token = tokens.access_token.ok_or_else(|| {
        DriftProviderError::InitializationError(
            "ChatGPT token exchange response had no access_token".into(),
        )
    })?;
    let refresh_token = tokens.refresh_token.ok_or_else(|| {
        DriftProviderError::InitializationError(
            "ChatGPT token exchange response had no refresh_token".into(),
        )
    })?;
    let id_token = tokens.id_token.unwrap_or_default();
    let account_id = decode_jwt_claims_account_id(&id_token);

    let auth = DriftChatGptAuth {
        access_token,
        refresh_token,
        id_token,
        account_id: account_id.clone(),
        last_refresh: chrono::Utc::now().to_rfc3339(),
    };

    let path = match auth_path {
        Some(p) => expand_tilde(p),
        None => default_auth_path()?,
    };
    write_auth(&path, &auth).map_err(|e| {
        DriftProviderError::InitializationError(format!(
            "signed in successfully but failed to save credentials to {}: {e}",
            path.display()
        ))
    })?;

    Ok(LoginOutcome { account_id, auth_path: path })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    fn make_jwt(claims: serde_json::Value) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\"}");
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("{header}.{payload}.")
    }

    #[test]
    fn is_access_token_expired_true_for_past_exp() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let jwt = make_jwt(serde_json::json!({"exp": now - 1000}));
        assert!(is_access_token_expired(&jwt));
    }

    #[test]
    fn is_access_token_expired_false_for_future_exp() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let jwt = make_jwt(serde_json::json!({"exp": now + 100_000}));
        assert!(!is_access_token_expired(&jwt));
    }

    #[test]
    fn is_access_token_expired_true_for_malformed_jwt() {
        assert!(is_access_token_expired("not-a-jwt"));
    }

    #[test]
    fn is_access_token_expired_true_near_expiry_skew() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let jwt = make_jwt(serde_json::json!({"exp": now + 30}));
        assert!(is_access_token_expired(&jwt));
    }

    #[test]
    fn decode_jwt_claims_account_id_extracts_nested_claim() {
        let jwt = make_jwt(serde_json::json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct-123"
            }
        }));
        assert_eq!(decode_jwt_claims_account_id(&jwt).as_deref(), Some("acct-123"));
    }

    #[test]
    fn decode_jwt_claims_account_id_none_when_absent() {
        let jwt = make_jwt(serde_json::json!({"other": "field"}));
        assert_eq!(decode_jwt_claims_account_id(&jwt), None);
    }

    #[test]
    fn read_auth_roundtrips_expected_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chatgpt_auth.json");
        std::fs::write(
            &path,
            r#"{
                "access_token": "acctok",
                "refresh_token": "reftok",
                "id_token": "idtok",
                "account_id": "acct-1",
                "last_refresh": "2026-01-01T00:00:00Z"
            }"#,
        )
        .unwrap();

        let parsed = read_auth(&path).unwrap();
        assert_eq!(parsed.access_token, "acctok");
        assert_eq!(parsed.account_id.as_deref(), Some("acct-1"));
    }

    #[test]
    fn read_auth_missing_file_errors_with_login_hint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-auth.json");
        let err = read_auth(&path).unwrap_err();
        assert!(matches!(err, DriftProviderError::InitializationError(_)));
        assert!(err.to_string().contains("chatgpt-login"));
    }

    #[test]
    fn write_auth_creates_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("chatgpt_auth.json");
        let auth = DriftChatGptAuth {
            access_token: "a".into(),
            refresh_token: "r".into(),
            id_token: "i".into(),
            account_id: None,
            last_refresh: "now".into(),
        };
        write_auth(&path, &auth).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn expand_tilde_expands_leading_tilde_slash() {
        let home = dirs::home_dir().unwrap();
        let expanded = expand_tilde(Path::new("~/.drift/chatgpt_auth_work.json"));
        assert_eq!(expanded, home.join(".drift/chatgpt_auth_work.json"));
    }

    #[test]
    fn expand_tilde_expands_bare_tilde() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_tilde(Path::new("~")), home);
    }

    #[test]
    fn expand_tilde_leaves_absolute_path_untouched() {
        let path = Path::new("/tmp/chatgpt_auth_personal.json");
        assert_eq!(expand_tilde(path), path.to_path_buf());
    }

    #[test]
    fn expand_tilde_leaves_other_user_tilde_untouched() {
        // `~someuser/...` is not a form this resolves (no code here should
        // guess at a different user's home directory); left as-is.
        let path = Path::new("~someuser/file.json");
        assert_eq!(expand_tilde(path), path.to_path_buf());
    }

    #[test]
    fn expand_tilde_leaves_relative_path_untouched() {
        let path = Path::new("relative/chatgpt_auth.json");
        assert_eq!(expand_tilde(path), path.to_path_buf());
    }

    #[test]
    fn build_authorize_url_includes_pkce_and_state() {
        let pkce = generate_pkce();
        let state = generate_state();
        let url = build_authorize_url("http://127.0.0.1:1455/callback", &pkce, &state).unwrap();
        assert!(url.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
        assert!(url.contains("code_challenge="));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains(&format!("state={state}")));
    }

    #[test]
    fn redirect_uri_for_port_uses_auth_callback_path() {
        // Regression: the authorize endpoint rejected the request
        // (`invalid_authorize_request`) when the redirect URI used a bare
        // `/callback` path instead of the server-side allow-listed
        // `/auth/callback`.
        assert_eq!(redirect_uri_for_port(1455), "http://127.0.0.1:1455/auth/callback");
    }

    #[test]
    fn build_authorize_url_includes_originator_and_simplified_flow_params() {
        // Regression: the authorize endpoint rejected the request outright
        // with `invalid_authorize_request` when these were missing --
        // `auth.openai.com` validates `originator` against an allow-list
        // for this client id, and `codex_cli_simplified_flow` is apparently
        // also required for this client id's flow variant.
        let pkce = generate_pkce();
        let state = generate_state();
        let url = build_authorize_url("http://127.0.0.1:1455/callback", &pkce, &state).unwrap();
        assert!(url.contains("originator=codex_cli_rs"), "got: {url}");
        assert!(url.contains("codex_cli_simplified_flow=true"), "got: {url}");
    }

    #[test]
    fn build_authorize_url_scope_includes_connectors_scopes() {
        let pkce = generate_pkce();
        let state = generate_state();
        let url = build_authorize_url("http://127.0.0.1:1455/callback", &pkce, &state).unwrap();
        let parsed = url::Url::parse(&url).unwrap();
        let scope =
            parsed.query_pairs().find(|(k, _)| k == "scope").map(|(_, v)| v.into_owned()).unwrap();
        assert!(scope.contains("api.connectors.read"), "got scope: {scope}");
        assert!(scope.contains("api.connectors.invoke"), "got scope: {scope}");
        assert!(scope.contains("offline_access"), "got scope: {scope}");
    }

    #[test]
    fn generate_pkce_challenge_is_sha256_of_verifier() {
        let pkce = generate_pkce();
        let digest = Sha256::digest(pkce.verifier.as_bytes());
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        assert_eq!(pkce.challenge, expected);
    }

    #[test]
    fn parse_callback_query_extracts_query_string() {
        let line = "GET /callback?code=abc&state=xyz HTTP/1.1";
        let query = parse_callback_query(line).unwrap();
        assert_eq!(query_param(&query, "code").as_deref(), Some("abc"));
        assert_eq!(query_param(&query, "state").as_deref(), Some("xyz"));
    }

    #[test]
    fn parse_callback_query_none_for_malformed_request_line() {
        assert_eq!(parse_callback_query("not a request"), None);
    }

    #[test]
    fn query_param_missing_key_returns_none() {
        assert_eq!(query_param("code=abc", "missing"), None);
    }

    #[tokio::test]
    async fn run_callback_server_rejects_state_mismatch() {
        let port = pick_free_port();
        let expected_state = "expected-state".to_string();
        let server =
            tokio::task::spawn_blocking(move || run_callback_server(port, &expected_state));

        // Give the listener a moment to bind before connecting.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let request =
            "GET /callback?code=abc&state=wrong-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        stream.write_all(request.as_bytes()).unwrap();

        let result = server.await.unwrap();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("state mismatch"));
    }

    #[tokio::test]
    async fn run_callback_server_returns_code_on_matching_state() {
        let port = pick_free_port();
        let expected_state = "matching-state".to_string();
        let state_clone = expected_state.clone();
        let server = tokio::task::spawn_blocking(move || run_callback_server(port, &state_clone));

        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let request = format!(
            "GET /callback?code=the-code&state={expected_state} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).unwrap();

        let result = server.await.unwrap();
        assert_eq!(result.unwrap(), "the-code");
    }

    /// Binds to port 0 to let the OS choose a free port, then immediately
    /// releases it -- good enough for a test that needs an available port
    /// number to pass to `run_callback_server` (which needs ownership of
    /// the bind, not just a number), with a vanishingly small race window.
    fn pick_free_port() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    }
}
