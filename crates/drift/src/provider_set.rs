//! ACP `_cc.leafai/provider/set` extension method.
//!
//! Implements runtime provider switching without restarting the process:
//! the client sends `_cc.leafai/provider/set` with a target session id and a full
//! provider configuration (type, model, credential, optional auth type /
//! base URL / custom headers); the server rebuilds the provider and
//! installs it as that session's own override, so only that session's
//! subsequent `session/prompt` turns use it.
//!
//! `_cc.leafai/provider/set` is exclusively session-scoped -- it carries `sessionId`
//! required, exactly like `session/prompt`/`session/cancel`/
//! `session/set_mode`. This isn't an arbitrary API choice: a raw ACP
//! extension-method dispatch (which is how `_cc.leafai/provider/set` itself is
//! received, since it's drift's own invention, not a spec method) carries
//! no implicit "current session" the server could infer from -- one
//! connection can have several sessions open at once, and the dispatch
//! handler never sees a session context on its own. Every session-targeted
//! ACP call solves this the same way: by naming the session explicitly in
//! the request. A session with no `_cc.leafai/provider/set` override simply keeps
//! generating with the server's startup default provider.
//!
//! drift is a pure agent: it has no notion of gateways, approved hosts, or
//! any specific upstream. `provider_type` only selects the wire protocol
//! (OpenAI / Anthropic / ... chat format); `base_url` is the exact target
//! address, supplied by the caller and used verbatim. When `base_url` is
//! omitted the aisdk built-in default for the provider type is used (types
//! without an aisdk default require an explicit `base_url`). Correctness
//! and trustworthiness of the URL are the caller's responsibility; drift
//! only rejects malformed (non-absolute, non-http(s)) URLs.
//!
//! drift is likewise a dumb pipe for custom headers: whatever the caller
//! puts in `headers` is forwarded verbatim on every request to the base
//! URL.

use std::collections::HashMap;

use agent_client_protocol::{Dispatch, Error as AcpError, UntypedMessage};
use drift_provider::{DriftProvider, DriftProviderConfig};
use serde::Deserialize;
use tracing::{info, warn};

use crate::acp_server::{ServerState, SessionProviderOverride, mask_api_key_suffix};

/// The ACP extension method this module handles.
pub(crate) const PROVIDER_SET_METHOD: &str = "_cc.leafai/provider/set";

/// Extension method listing configured providers (non-secret metadata) and the active default.
pub(crate) const PROVIDER_LIST_METHOD: &str = "_cc.leafai/provider/list";

/// ACP's standard method for changing the model of one session.
pub(crate) const SET_MODEL_METHOD: &str = "session/set_model";

/// Parameters of an ACP `session/set_model` request.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetModelParams {
    pub session_id: String,
    /// The provider's own model name, for example `claude-sonnet-5-5`.
    pub model_id: String,
}

/// Parameters of an ACP `_cc.leafai/provider/set` request.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProviderSetParams {
    /// The session this provider switch applies to. Required, like
    /// `session/prompt`'s own `sessionId` -- see this module's doc for why
    /// a raw extension-method request can't infer "the current session"
    /// any other way.
    pub session_id: String,
    /// Optional named provider from `~/.drift/config.yaml`'s `providers:` map.
    /// When set, the server resolves credentials and base URL from config.yaml
    /// (with `model` as an optional override), so browser clients can switch
    /// configured providers without sending API keys.
    #[serde(default)]
    pub provider_name: Option<String>,
    /// Provider type: anthropic / openai / deepseek / zhipu / openrouter /
    /// agnes (or any drift-native provider type).
    #[serde(default)]
    pub provider_type: String,
    /// Model identifier (e.g. "deepseek-chat").
    #[serde(default)]
    pub model: String,
    /// Full credential, carried verbatim into the provider's auth header.
    #[serde(default)]
    pub api_key: String,
    /// "api-key" (default, `x-api-key`) or "bearer" (`Authorization`). When
    /// omitted for an `anthropic`/`anthropic-compatible` provider_type, an
    /// `api_key` shaped like an Anthropic OAuth access token (`sk-ant-oat...`)
    /// auto-selects "bearer"; anything else keeps the "api-key" default. Set
    /// this explicitly to override that detection in either direction.
    #[serde(default)]
    pub auth_type: Option<String>,
    /// Custom upstream URL. Used verbatim as the request target; must be
    /// an absolute http(s) URL. When omitted, the aisdk built-in default
    /// for the provider type is used (types without a built-in default
    /// require an explicit value).
    #[serde(default)]
    pub base_url: Option<String>,
    /// Optional custom HTTP headers forwarded verbatim on every request to
    /// `base_url`. drift does not interpret them.
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
}

/// Errors produced while applying a `_cc.leafai/provider/set` request.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProviderSetError {
    /// The base URL is malformed (unparseable, or non-HTTP(S) scheme).
    #[error("base_url '{0}' is invalid: must be an absolute http(s) URL")]
    InvalidBaseUrl(String),

    /// A custom header name or value is not a legal HTTP header.
    #[error("headers entry '{name}' is invalid: {reason}")]
    InvalidHeader { name: String, reason: String },

    /// The provider type is not supported by drift.
    #[error("provider type '{0}' is not supported by _cc.leafai/provider/set")]
    UnsupportedProviderType(String),

    /// Named provider does not exist in config.yaml.
    #[error("unknown configured provider '{0}'")]
    UnknownNamedProvider(String),

    /// Resolving a named provider from config.yaml failed.
    #[error("failed to resolve provider config: {0}")]
    ConfigResolution(String),

    /// Building the new provider failed.
    #[error("failed to build provider: {0}")]
    Build(#[from] drift_provider::DriftProviderError),
}

/// Parses and validates the base URL of a `_cc.leafai/provider/set` request.
///
/// drift is a pure passthrough: any absolute http(s) URL is accepted and
/// used verbatim as the request target. Correctness of the URL (which
/// upstream or intermediary it points at) is the caller's responsibility.
/// Only malformed input — unparseable URLs, non-http(s) schemes, or URLs
/// without a host — is rejected. Without a `base_url`, `None` is returned
/// and the provider's aisdk built-in default endpoint applies.
fn validated_base_url(params: &ProviderSetParams) -> Result<Option<String>, ProviderSetError> {
    let Some(url) = &params.base_url else {
        return Ok(None);
    };
    let parsed =
        reqwest::Url::parse(url).map_err(|_| ProviderSetError::InvalidBaseUrl(url.clone()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(ProviderSetError::InvalidBaseUrl(url.clone()));
    }
    Ok(Some(url.clone()))
}

/// Validates caller-provided custom headers: every name must be a legal
/// HTTP header name and every value a legal HTTP header value (in
/// particular, no CR/LF, so a header value cannot smuggle extra headers).
fn validated_headers(
    headers: &HashMap<String, String>,
) -> Result<HashMap<String, String>, ProviderSetError> {
    let mut out = HashMap::with_capacity(headers.len());
    for (name, value) in headers {
        let name = name.trim();
        reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
            ProviderSetError::InvalidHeader { name: name.to_string(), reason: e.to_string() }
        })?;
        reqwest::header::HeaderValue::from_str(value).map_err(|e| {
            ProviderSetError::InvalidHeader { name: name.to_string(), reason: e.to_string() }
        })?;
        out.insert(name.to_string(), value.clone());
    }
    Ok(out)
}

/// Maps a `_cc.leafai/provider/set` provider type to the drift-native provider type
/// used to construct the [`DriftProvider`]. Types without a native drift
/// implementation are built on the OpenAI-compatible wire format.
fn effective_provider_type(provider_type: &str) -> Result<&'static str, ProviderSetError> {
    match provider_type {
        "anthropic" => Ok("anthropic"),
        "openai" => Ok("openai"),
        "deepseek" => Ok("deepseek"),
        "zhipu" | "openrouter" | "agnes" => Ok("openai-compatible"),
        other => Err(ProviderSetError::UnsupportedProviderType(other.to_string())),
    }
}

/// Builds the provider configuration for a `_cc.leafai/provider/set` request:
/// validated base URL, credential, auth type, and the caller's custom
/// headers (validated, then forwarded verbatim on every request).
fn build_provider_config(
    params: &ProviderSetParams,
) -> Result<DriftProviderConfig, ProviderSetError> {
    let provider_type = params.provider_type.to_lowercase();
    let drift_type = effective_provider_type(&provider_type)?;
    let base_url = validated_base_url(params)?;

    let mut config = DriftProviderConfig::new(drift_type, params.model.clone())
        .with_api_key(params.api_key.clone());
    if let Some(url) = base_url {
        config = config.with_base_url(url);
    }
    if let Some(auth_type) = &params.auth_type {
        config = config.with_auth_type(auth_type.clone());
    }
    if let Some(headers) = &params.headers {
        let headers = validated_headers(headers)?;
        if !headers.is_empty() {
            config = config.with_custom_headers(headers);
        }
    }
    Ok(config)
}

/// Applies a `_cc.leafai/provider/set` request: builds the new provider and installs
/// it as `params.session_id`'s own override in `state.provider_overrides`
/// (see [`SessionProviderOverride`] and [`ServerState::provider_overrides`]'s
/// doc), replacing that session's previous override entirely if one
/// existed. Every other session -- including any without an override at
/// all -- is completely unaffected; the server's startup default provider
/// (`state.provider`) is never touched by this function.
///
/// This is the only place `_meta.model`/`_meta.apiKeySuffix` for the
/// target session change after a switch: `/metadata` and
/// `session/load`/`session/resume`'s `_meta` read through
/// [`AcpServer::effective_provider`]'s same override map, not a
/// separately-tracked value, so they can never disagree with which
/// provider `session_id`'s turns actually use.
async fn apply_provider_set(
    state: &ServerState,
    params: &ProviderSetParams,
) -> Result<(String, String), ProviderSetError> {
    let config = if let Some(name) =
        params.provider_name.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        let latest = state.config.latest();
        if !latest.providers.contains_key(name) {
            return Err(ProviderSetError::UnknownNamedProvider(name.to_string()));
        }
        let model_override = (!params.model.trim().is_empty()).then_some(params.model.trim());
        latest
            .build_provider_config_for_named_provider(name, model_override, None, None, &[])
            .map_err(ProviderSetError::ConfigResolution)?
    } else {
        build_provider_config(params)?
    };
    let effective_type = config.provider_type.clone();
    let effective_model = config.model.clone();
    let effective_suffix = mask_api_key_suffix(config.api_key.as_deref());
    // Read off `config` before `DriftProvider::new` consumes it: this
    // switched-to provider may require `reasoning_content` differently
    // than the server's startup default -- see
    // `SessionProviderOverride::requires_reasoning_content`'s doc for the
    // history corruption this prevents. `build_provider_config` never sets
    // `requires_reasoning_content` explicitly (there is no such field on
    // `ProviderSetParams`), so this always resolves via
    // `DriftProviderConfig::default_requires_reasoning_content`'s
    // provider-type-based default -- correct here for the same reason it's
    // correct as the fallback everywhere else.
    let requires_reasoning_content = config.effective_requires_reasoning_content();
    let max_generations_per_turn = config.effective_max_generations_per_turn();
    let override_config = std::sync::Arc::new(config.clone());
    let provider = DriftProvider::new(config)?;
    state.provider_overrides.lock().await.insert(
        params.session_id.clone(),
        SessionProviderOverride {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider)),
            model: effective_model.clone(),
            api_key_suffix: effective_suffix,
            requires_reasoning_content,
            max_generations_per_turn,
            config: override_config,
        },
    );
    info!(
        session_id = %params.session_id,
        provider_type = %effective_type,
        model = %effective_model,
        custom_header_count = params.headers.as_ref().map_or(0, HashMap::len),
        "_cc.leafai/provider/set: session provider switched"
    );
    Ok((effective_type, effective_model))
}

/// Handles one raw JSON-RPC dispatch for the `_cc.leafai/provider/set` extension
/// method. Returns `true` when the dispatch was a `_cc.leafai/provider/set` request
/// (handled, response sent); `false` for anything else (caller falls back
/// to its default behavior). Notifications and responses are never
/// consumed here.
pub(crate) async fn handle_dispatch(state: &ServerState, message: Dispatch) -> bool {
    let Dispatch::Request(request, responder) = message else {
        return false;
    };
    let method = request.method().to_string();
    let result = match method.as_str() {
        PROVIDER_LIST_METHOD => handle_list_providers(state, request).await,
        PROVIDER_SET_METHOD => handle_request(state, request).await,
        SET_MODEL_METHOD => handle_set_model(state, request).await,
        _ => return false,
    };
    if let Err(e) = responder.respond_with_result(result) {
        warn!("{method}: failed to send response: {e}");
    }
    true
}

/// Parses params and applies the switch, producing the JSON-RPC result.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderListParams {
    #[serde(default)]
    session_id: Option<String>,
}

/// Lists configured providers from `config.yaml` (non-secret metadata only)
/// along with the server default and, when `sessionId` is given, that
/// session's currently active provider/model.
pub(crate) async fn handle_list_providers(
    state: &ServerState,
    request: UntypedMessage,
) -> Result<serde_json::Value, AcpError> {
    let params: ProviderListParams = if request.params.is_null() {
        ProviderListParams::default()
    } else {
        serde_json::from_value(request.params)
            .map_err(|e| AcpError::invalid_params().data(e.to_string()))?
    };

    let config = state.config.latest();
    let mut names: Vec<&String> = config.providers.keys().collect();
    names.sort();
    let default_name = config.default_provider.as_deref();
    let providers: Vec<serde_json::Value> = names
        .into_iter()
        .map(|name| {
            let pc = &config.providers[name];
            serde_json::json!({
                "name": name,
                "providerType": pc.effective_type(name),
                "model": config.resolve_model(name, None),
                "isDefault": default_name == Some(name.as_str()),
            })
        })
        .collect();

    let default_model = state.model.read().await.clone();
    let mut active =
        if let Some(sid) = params.session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let overrides = state.provider_overrides.lock().await;
            if let Some(ov) = overrides.get(sid) {
                serde_json::json!({
                    "providerType": ov.config.provider_type,
                    "model": ov.model,
                    "overridden": true,
                })
            } else {
                serde_json::json!({
                    "providerName": default_name,
                    "model": default_model,
                    "overridden": false,
                })
            }
        } else {
            serde_json::json!({
                "providerName": default_name,
                "model": default_model,
                "overridden": false,
            })
        };

    if let Some(sid) = params.session_id.as_deref()
        && let Some(thinking) = crate::acp_server::AcpServer::thinking_option(
            state,
            &drift_core::SessionId(sid.to_string()),
        )
        .await
    {
        active["thinkingLevel"] = thinking;
    }
    Ok(serde_json::json!({
        "providers": providers,
        "defaultProvider": default_name,
        "defaultModel": default_model,
        "active": active,
    }))
}

pub(crate) async fn handle_request(
    state: &ServerState,
    request: UntypedMessage,
) -> Result<serde_json::Value, AcpError> {
    let params: ProviderSetParams = serde_json::from_value(request.params)
        .map_err(|e| AcpError::invalid_params().data(e.to_string()))?;
    let has_named = params.provider_name.as_deref().is_some_and(|s| !s.trim().is_empty());
    if params.session_id.trim().is_empty() {
        return Err(
            AcpError::invalid_params().data("sessionId must be a non-empty string".to_string())
        );
    }
    if !has_named
        && (params.provider_type.trim().is_empty()
            || params.model.trim().is_empty()
            || params.api_key.trim().is_empty())
    {
        return Err(AcpError::invalid_params().data(
            "either providerName or (providerType, model and apiKey) must be non-empty strings"
                .to_string(),
        ));
    }
    let (provider_type, model) = apply_provider_set(state, &params)
        .await
        .map_err(|e| AcpError::invalid_params().data(e.to_string()))?;
    Ok(serde_json::json!({
        "ok": true,
        "sessionId": params.session_id,
        "providerName": params.provider_name,
        "providerType": provider_type,
        "model": model,
    }))
}

/// Handles `session/set_model`: the session keeps its current provider (type, credential,
/// address, headers) and only the model changes.
///
/// The session's own override is the base when it has one, because `_cc.leafai/provider/set` or an earlier
/// `session/set_model` may already have moved it off the startup provider; otherwise the startup
/// configuration is. Nothing is installed unless the new provider builds, so a refused request
/// leaves the session exactly as it was. Every other session is untouched.
pub(crate) async fn handle_set_model(
    state: &ServerState,
    request: UntypedMessage,
) -> Result<serde_json::Value, AcpError> {
    let params: SetModelParams = serde_json::from_value(request.params)
        .map_err(|e| AcpError::invalid_params().data(e.to_string()))?;
    let model = params.model_id.trim();
    if model.is_empty() {
        return Err(AcpError::invalid_params().data("modelId must be a non-empty string"));
    }
    let session = drift_core::SessionId(params.session_id.clone());
    let known = state.session_manager.session_exists(&session).await
        || state.session_manager.restore_session(&session).await.is_some();
    if !known {
        return Err(
            AcpError::invalid_params().data(format!("session not found: {}", params.session_id))
        );
    }

    let base = match state.provider_overrides.lock().await.get(&params.session_id) {
        Some(over) => Some(over.config.clone()),
        None => state.provider_config.clone(),
    }
    .ok_or_else(|| {
        AcpError::invalid_params()
            .data("cannot change the model: this server has no provider configuration to rebuild")
    })?;

    let mut config = (*base).clone();
    config.model = model.to_string();
    // Choosing the model that was the fallback makes it the main one; keeping it as its own
    // fallback would be refused as a request that only repeats itself.
    if config.fallback_model.as_deref().map(str::trim) == Some(model) {
        config.fallback_model = None;
    }
    let requires_reasoning_content = config.effective_requires_reasoning_content();
    let max_generations_per_turn = config.effective_max_generations_per_turn();
    let api_key_suffix = mask_api_key_suffix(config.api_key.as_deref());
    let override_config = std::sync::Arc::new(config.clone());
    let provider = DriftProvider::new(config)
        .map_err(|e| AcpError::invalid_params().data(format!("failed to build provider: {e}")))?;

    state.provider_overrides.lock().await.insert(
        params.session_id.clone(),
        SessionProviderOverride {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider)),
            model: model.to_string(),
            api_key_suffix,
            requires_reasoning_content,
            max_generations_per_turn,
            config: override_config,
        },
    );
    info!(session_id = %params.session_id, model, "session/set_model: session model changed");
    Ok(serde_json::json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(
        base_url: Option<&str>,
        headers: Option<HashMap<String, String>>,
    ) -> ProviderSetParams {
        ProviderSetParams {
            provider_name: None,
            session_id: "s1".to_string(),
            provider_type: "deepseek".to_string(),
            model: "deepseek-chat".to_string(),
            api_key: "sk-test".to_string(),
            auth_type: None,
            base_url: base_url.map(String::from),
            headers,
        }
    }

    #[test]
    fn parses_camel_case_params() {
        let value = serde_json::json!({
            "sessionId": "s1",
            "providerType": "deepseek",
            "model": "deepseek-v4-flash",
            "apiKey": "sk-abc",
            "authType": "bearer",
            "baseUrl": "https://api.deepseek.com",
            "headers": {
                "X-Agent-Id": "lesson-planner",
                "X-Custom": "y",
            },
        });
        let p: ProviderSetParams = serde_json::from_value(value).unwrap();
        assert_eq!(p.session_id, "s1");
        assert_eq!(p.provider_type, "deepseek");
        assert_eq!(p.model, "deepseek-v4-flash");
        assert_eq!(p.api_key, "sk-abc");
        assert_eq!(p.auth_type.as_deref(), Some("bearer"));
        assert_eq!(p.base_url.as_deref(), Some("https://api.deepseek.com"));
        let headers = p.headers.expect("headers must parse");
        assert_eq!(headers.get("X-Agent-Id").map(String::as_str), Some("lesson-planner"));
        assert_eq!(headers.get("X-Custom").map(String::as_str), Some("y"));
    }

    #[test]
    fn optional_fields_default_to_none() {
        let value = serde_json::json!({
            "sessionId": "s1",
            "providerType": "openai",
            "model": "gpt-4o",
            "apiKey": "sk-abc",
        });
        let p: ProviderSetParams = serde_json::from_value(value).unwrap();
        assert!(p.auth_type.is_none());
        assert!(p.base_url.is_none());
        assert!(p.headers.is_none());
    }

    #[test]
    fn any_absolute_http_url_passes() {
        // drift is a pure passthrough: any absolute http(s) URL is accepted
        // verbatim, regardless of provider type — official upstreams,
        // intermediaries, loopback, anything.
        for (ty, url) in [
            ("anthropic", "https://api.anthropic.com/v1"),
            ("openai", "https://api.openai.com/v1"),
            ("deepseek", "https://api.deepseek.com"),
            ("zhipu", "https://open.bigmodel.cn/api/paas/v4"),
            ("openrouter", "https://openrouter.ai/api/v1"),
            ("deepseek", "https://gateway.example.com/llm"),
            ("openai", "https://api.deepseek.com"),
            ("deepseek", "http://127.0.0.1:8787/v1"),
            ("deepseek", "http://localhost:8787/v1"),
            ("deepseek", "http://[::1]:8787/v1"),
        ] {
            let p = ProviderSetParams { provider_type: ty.to_string(), ..params(Some(url), None) };
            assert_eq!(validated_base_url(&p).unwrap().as_deref(), Some(url), "type {ty}");
        }
    }

    #[test]
    fn non_http_scheme_is_rejected() {
        let p = params(Some("file:///etc/passwd"), None);
        assert!(matches!(validated_base_url(&p), Err(ProviderSetError::InvalidBaseUrl(_))));
    }

    #[test]
    fn malformed_url_is_rejected() {
        let p = params(Some("not a url"), None);
        assert!(matches!(validated_base_url(&p), Err(ProviderSetError::InvalidBaseUrl(_))));
    }

    #[test]
    fn missing_base_url_uses_builtin_default() {
        // Without a base_url, drift supplies none and the provider type's
        // aisdk built-in default applies. Types built on the
        // OpenAI-compatible wire format (zhipu/openrouter/agnes) have no
        // built-in default, so they require an explicit base_url at
        // provider-build time.
        for ty in ["deepseek", "anthropic", "openai", "zhipu", "openrouter", "agnes"] {
            let p = ProviderSetParams { provider_type: ty.to_string(), ..params(None, None) };
            assert!(validated_base_url(&p).unwrap().is_none(), "type {ty}");
        }
    }

    #[test]
    fn unknown_provider_type_is_rejected() {
        let p = ProviderSetParams { provider_type: "acme-llm".into(), ..params(None, None) };
        assert!(matches!(
            build_provider_config(&p),
            Err(ProviderSetError::UnsupportedProviderType(_))
        ));
    }

    #[test]
    fn headers_are_forwarded_verbatim() {
        // Whatever the caller supplies lands in custom_headers unchanged,
        // alongside whatever base_url the caller chose.
        let headers = HashMap::from([
            ("X-Agent-Id".to_string(), "lesson-planner".to_string()),
            ("X-Custom".to_string(), "y".to_string()),
        ]);
        let p = params(Some("https://gateway.example.com/llm"), Some(headers.clone()));
        let config = build_provider_config(&p).unwrap();
        assert_eq!(config.custom_headers, headers);
        assert_eq!(config.base_url.as_deref(), Some("https://gateway.example.com/llm"));
    }

    #[test]
    fn no_headers_means_no_custom_headers() {
        let direct = build_provider_config(&params(None, None)).unwrap();
        assert!(direct.custom_headers.is_empty());
        // An explicitly empty map is equivalent to no headers.
        let empty = build_provider_config(&params(None, Some(HashMap::new()))).unwrap();
        assert!(empty.custom_headers.is_empty());
    }

    #[test]
    fn headers_do_not_affect_base_url_validation() {
        // Supplying headers neither restricts nor relaxes base_url
        // handling: any absolute http(s) URL is accepted with headers too.
        let headers = HashMap::from([("X-Agent-Id".to_string(), "lesson-planner".to_string())]);
        let p = params(Some("http://anything.example.com"), Some(headers));
        let config = build_provider_config(&p).unwrap();
        assert_eq!(config.base_url.as_deref(), Some("http://anything.example.com"));
    }

    #[test]
    fn illegal_header_is_rejected() {
        let headers = HashMap::from([("X-Bad".to_string(), "ok\r\nInjected: evil".to_string())]);
        let p = params(None, Some(headers));
        assert!(matches!(build_provider_config(&p), Err(ProviderSetError::InvalidHeader { .. })));
        let headers = HashMap::from([("not a header name".to_string(), "v".to_string())]);
        let p = params(None, Some(headers));
        assert!(matches!(build_provider_config(&p), Err(ProviderSetError::InvalidHeader { .. })));
    }

    #[test]
    fn auth_type_is_propagated() {
        let p = ProviderSetParams { auth_type: Some("bearer".into()), ..params(None, None) };
        let config = build_provider_config(&p).unwrap();
        assert_eq!(config.auth_type.as_deref(), Some("bearer"));
    }

    #[test]
    fn mapped_types_build_openai_compatible_config() {
        // Types without a native drift implementation are built on the
        // OpenAI-compatible wire format; the caller's base_url is passed
        // through verbatim (drift supplies no default of its own).
        let p = ProviderSetParams {
            provider_type: "openrouter".into(),
            ..params(Some("https://openrouter.ai/api/v1"), None)
        };
        let config = build_provider_config(&p).unwrap();
        assert_eq!(config.provider_type, "openai-compatible");
        assert_eq!(config.base_url.as_deref(), Some("https://openrouter.ai/api/v1"));

        // Without a base_url the config carries none; provider construction
        // then fails with drift-provider's existing missing-base_url error.
        let p = ProviderSetParams { provider_type: "openrouter".into(), ..params(None, None) };
        let config = build_provider_config(&p).unwrap();
        assert_eq!(config.provider_type, "openai-compatible");
        assert!(config.base_url.is_none());
        assert!(DriftProvider::new(config).is_err());
    }

    // ----- session/set_model --------------------------------------------------------------

    async fn model_state(model: &str) -> (ServerState, String) {
        let mut state = crate::acp_server::tests_support::state();
        state.provider_config = Some(std::sync::Arc::new(
            DriftProviderConfig::new("deepseek", model)
                .with_api_key("sk-startup-key")
                .with_base_url("https://gateway.example.com/llm")
                .with_reasoning_effort("low")
                .with_max_generations_per_turn(7),
        ));
        let sid = state.session_manager.create_session("t".into()).await.id.0;
        (state, sid)
    }

    fn set_model_request(session: &str, model: &str) -> UntypedMessage {
        UntypedMessage::new(
            SET_MODEL_METHOD,
            serde_json::json!({"sessionId": session, "modelId": model}),
        )
        .expect("request")
    }

    #[tokio::test]
    async fn set_model_answers_instead_of_going_unanswered() {
        let (state, sid) = model_state("claude-sonnet-5").await;
        let result = handle_set_model(&state, set_model_request(&sid, "claude-sonnet-5-5"))
            .await
            .expect("a known session and model is accepted");
        assert_eq!(result, serde_json::json!({}), "ACP's SetSessionModelResponse is empty");
    }

    #[tokio::test]
    async fn set_model_changes_only_the_model_of_this_session() {
        let (state, sid) = model_state("claude-sonnet-5").await;
        let other = state.session_manager.create_session("other".into()).await.id.0;
        handle_set_model(&state, set_model_request(&sid, "claude-sonnet-5-5")).await.unwrap();

        let overrides = state.provider_overrides.lock().await;
        let over = overrides.get(&sid).expect("this session now has its own provider");
        assert_eq!(over.model, "claude-sonnet-5-5");
        assert_eq!(over.config.model, "claude-sonnet-5-5");
        // Everything else is the startup provider's, untouched.
        assert_eq!(over.config.provider_type, "deepseek");
        assert_eq!(over.config.api_key.as_deref(), Some("sk-startup-key"));
        assert_eq!(over.config.base_url.as_deref(), Some("https://gateway.example.com/llm"));
        assert_eq!(over.config.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(over.max_generations_per_turn, Some(7));
        assert!(!overrides.contains_key(&other), "another session is unaffected");
    }

    #[tokio::test]
    async fn set_model_keeps_the_providers_new_settings_and_drops_a_fallback_that_became_the_main()
    {
        let (state, sid) = model_state("m0").await;
        let mut config = (**state.provider_config.as_ref().unwrap()).clone();
        config.fallback_model = Some("backup".into());
        config.extra_body =
            serde_json::json!({"enable_thinking": false}).as_object().cloned().unwrap();
        let mut state = state;
        state.provider_config = Some(std::sync::Arc::new(config));

        handle_set_model(&state, set_model_request(&sid, "m1")).await.unwrap();
        {
            let overrides = state.provider_overrides.lock().await;
            let c = &overrides.get(&sid).unwrap().config;
            assert_eq!(c.fallback_model.as_deref(), Some("backup"), "the fallback stays");
            assert_eq!(c.extra_body.get("enable_thinking"), Some(&serde_json::json!(false)));
        }
        // Choosing the fallback itself as the model: it becomes the main one, with no fallback.
        handle_set_model(&state, set_model_request(&sid, "backup")).await.unwrap();
        let overrides = state.provider_overrides.lock().await;
        let c = &overrides.get(&sid).unwrap().config;
        assert_eq!(c.model, "backup");
        assert!(c.fallback_model.is_none(), "{c:?}");
    }

    #[tokio::test]
    async fn a_second_set_model_builds_on_the_sessions_current_provider() {
        let (state, sid) = model_state("m0").await;
        // The session first switched to a different provider entirely ...
        let switched = ProviderSetParams {
            provider_name: None,
            session_id: sid.clone(),
            provider_type: "openai".into(),
            model: "gpt-x".into(),
            api_key: "sk-switched".into(),
            auth_type: None,
            base_url: Some("https://switched.example.com/v1".into()),
            headers: None,
        };
        apply_provider_set(&state, &switched).await.unwrap();
        // ... so a later model change must keep THAT provider, not fall back to the startup one.
        handle_set_model(&state, set_model_request(&sid, "gpt-y")).await.unwrap();
        let overrides = state.provider_overrides.lock().await;
        let over = &overrides[&sid];
        assert_eq!(over.config.model, "gpt-y");
        assert_eq!(over.config.api_key.as_deref(), Some("sk-switched"));
        assert_eq!(over.config.base_url.as_deref(), Some("https://switched.example.com/v1"));
    }

    #[tokio::test]
    async fn set_model_reports_the_new_model_in_session_metadata() {
        let (state, sid) = model_state("m0").await;
        handle_set_model(&state, set_model_request(&sid, "m1")).await.unwrap();
        let overrides = state.provider_overrides.lock().await;
        assert_eq!(overrides[&sid].model, "m1", "what /metadata and session/load read");
    }

    #[tokio::test]
    async fn set_model_on_an_unknown_session_says_session_not_found() {
        let (state, _) = model_state("m0").await;
        let err = handle_set_model(&state, set_model_request("20200101000000", "m1"))
            .await
            .expect_err("no such session");
        let text = format!("{err:?}").to_lowercase();
        assert!(text.contains("session not found"), "multica matches this wording: {text}");
        assert!(state.provider_overrides.lock().await.is_empty(), "nothing was installed");
    }

    #[tokio::test]
    async fn an_empty_model_is_refused_and_changes_nothing() {
        let (state, sid) = model_state("m0").await;
        for bad in ["", "   "] {
            handle_set_model(&state, set_model_request(&sid, bad)).await.unwrap_err();
        }
        assert!(state.provider_overrides.lock().await.is_empty());
    }

    #[tokio::test]
    async fn set_model_without_a_config_to_rebuild_from_is_an_error_not_silence() {
        let (mut state, sid) = model_state("m0").await;
        state.provider_config = None;
        let err = handle_set_model(&state, set_model_request(&sid, "m1")).await.unwrap_err();
        assert!(format!("{err:?}").contains("cannot"), "{err:?}");
    }

    #[tokio::test]
    async fn a_provider_that_cannot_be_built_leaves_the_session_as_it_was() {
        let (mut state, sid) = model_state("m0").await;
        state.provider_config =
            Some(std::sync::Arc::new(DriftProviderConfig::new("no-such-provider", "m0")));
        handle_set_model(&state, set_model_request(&sid, "m1")).await.unwrap_err();
        assert!(state.provider_overrides.lock().await.is_empty());
    }

    #[test]
    fn set_model_params_use_the_acp_field_names() {
        let p: SetModelParams = serde_json::from_value(
            serde_json::json!({"sessionId": "s", "modelId": "claude-sonnet-5-5"}),
        )
        .unwrap();
        assert_eq!((p.session_id.as_str(), p.model_id.as_str()), ("s", "claude-sonnet-5-5"));
    }

    #[tokio::test]
    async fn provider_list_returns_configured_providers_without_secrets() {
        let mut state = model_state("gpt-4o").await.0;
        let cfg: crate::config::DriftConfig = serde_yaml::from_str(
            "default_provider: openai\nproviders:\n  openai:\n    type: openai\n    model: gpt-4o\n    api_key: secret-key-1\n  deepseek:\n    type: deepseek\n    model: deepseek-chat\n    api_key: secret-key-2\n",
        )
        .unwrap();
        state.config = std::sync::Arc::new(cfg);

        let req =
            agent_client_protocol::UntypedMessage::new(PROVIDER_LIST_METHOD, serde_json::json!({}))
                .unwrap();
        let res = handle_list_providers(&state, req).await.unwrap();
        let json_str = res.to_string();
        assert!(!json_str.contains("secret-key-1"));
        assert!(!json_str.contains("secret-key-2"));
        let list = res["providers"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["name"], "deepseek");
        assert_eq!(list[1]["name"], "openai");
        assert_eq!(list[1]["isDefault"], true);
    }

    #[tokio::test]
    async fn provider_set_accepts_named_provider_from_config() {
        let mut state = model_state("gpt-4o").await.0;
        let cfg: crate::config::DriftConfig = serde_yaml::from_str(
            "default_provider: openai\nproviders:\n  openai:\n    type: openai\n    model: gpt-4o\n    api_key: secret-key-1\n  deepseek:\n    type: deepseek\n    model: deepseek-chat\n    api_key: secret-key-2\n",
        )
        .unwrap();
        state.config = std::sync::Arc::new(cfg);

        let req = agent_client_protocol::UntypedMessage::new(
            PROVIDER_SET_METHOD,
            serde_json::json!({
                "sessionId": "sess-named-1",
                "providerName": "deepseek",
            }),
        )
        .unwrap();
        let res = handle_request(&state, req).await.unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["providerType"], "deepseek");
        assert_eq!(res["model"], "deepseek-chat");
        let ov = state.provider_overrides.lock().await;
        assert_eq!(ov["sess-named-1"].model, "deepseek-chat");
    }
}
