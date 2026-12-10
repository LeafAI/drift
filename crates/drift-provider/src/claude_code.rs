//! Claude Code OAuth protocol profile and header/beta constants.
//!
//! Decouples Claude Code client metadata (version, entrypoint, beta feature
//! flags, billing header format, and Stainless SDK headers) from the HTTP
//! transport and request-building logic in [`super::anthropic_native`].

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::collections::HashMap;

/// Default Claude Code CLI version advertised in `User-Agent` and
/// `x-anthropic-billing-header`. Updated for Opus 5.5 support; can be
/// overridden per provider via `cc_version` in `config.yaml` without
/// recompiling.
pub(crate) const DEFAULT_CC_VERSION: &str = "2.1.337";

/// Default Claude Code entrypoint (`cc_entrypoint` and `User-Agent` suffix).
pub(crate) const DEFAULT_CC_ENTRYPOINT: &str = "cli";

/// System identity required by Claude Code OAuth. Must appear as the first
/// (uncached) system block, verbatim, for the OAuth gate check to pass unless
/// explicitly overridden.
pub(crate) const DEFAULT_CLAUDE_CODE_IDENTITY: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";

/// Default `anthropic-version` header value.
pub(crate) const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Default Stainless SDK metadata headers emitted by Claude Code.
pub(crate) const DEFAULT_STAINLESS_TIMEOUT: &str = "600";
pub(crate) const DEFAULT_STAINLESS_LANG: &str = "js";
pub(crate) const DEFAULT_STAINLESS_PACKAGE_VERSION: &str = "0.94.0";
pub(crate) const DEFAULT_STAINLESS_RUNTIME: &str = "node";
pub(crate) const DEFAULT_STAINLESS_RUNTIME_VERSION: &str = "v26.3.0";

/// Default `Anthropic-Beta` feature flags shared across all Claude Code OAuth
/// models.
pub(crate) const ANTHROPIC_BETA_BASE: &str = "oauth-2025-04-20,interleaved-thinking-2025-05-14,\
    redact-thinking-2026-02-12,thinking-token-count-2026-05-13,\
    context-management-2025-06-27,prompt-caching-scope-2026-01-05,\
    advisor-tool-2026-03-01,cache-diagnosis-2026-04-07";

/// Claude Code feature flags required by Sonnet-5+, Opus (including Opus 5.5),
/// and frontier models.
pub(crate) const ANTHROPIC_BETA_CLAUDE_CODE: &str = "claude-code-20250219,\
    mid-conversation-system-2026-04-07,advanced-tool-use-2025-11-20,\
    effort-2025-11-24,extended-cache-ttl-2025-04-11";

/// Haiku-4-5 specific beta features.
pub(crate) const ANTHROPIC_BETA_HAIKU45: &str = "structured-outputs-2025-12-15";

/// Actionable hint appended to 400/429 responses when OAuth beta headers or
/// client version metadata may be outdated.
pub(crate) const BETA_UPDATE_HINT: &str = "If you are using OAuth (auth_type: bearer), your beta headers or Claude Code version may be outdated. \
     To update without recompiling: set `anthropic_beta` and/or `cc_version` on this \
     provider in ~/.drift/config.yaml (capture the latest values from Claude Code traffic \
     if needed).";

/// Selects the default `Anthropic-Beta` header value based on the model name.
pub(crate) fn anthropic_beta_for_model(model: &str) -> String {
    let model_lower = model.to_lowercase();
    if model_lower.contains("sonnet")
        || model_lower.contains("opus")
        || model_lower.contains("fable")
        || model_lower.contains("mythos")
    {
        format!("{ANTHROPIC_BETA_BASE},{ANTHROPIC_BETA_CLAUDE_CODE}")
    } else if model_lower.contains("haiku") {
        format!("{ANTHROPIC_BETA_BASE},{ANTHROPIC_BETA_HAIKU45}")
    } else {
        ANTHROPIC_BETA_BASE.to_string()
    }
}

/// Maps `std::env::consts::OS` to the Stainless `X-Stainless-Os` header value.
pub(crate) fn stainless_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "MacOS",
        "linux" => "Linux",
        "windows" => "Windows",
        "freebsd" => "FreeBSD",
        "openbsd" => "OpenBSD",
        "android" => "Android",
        "ios" => "iOS",
        _ => "Unknown",
    }
}

/// Maps `std::env::consts::ARCH` to the Stainless `X-Stainless-Arch` header value.
pub(crate) fn stainless_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "x32",
        "arm" => "arm",
        _ => "unknown",
    }
}

/// Decoupled Claude Code client metadata profile used by
/// [`super::anthropic_native::AnthropicNativeClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaudeCodeProfile {
    pub cc_version: String,
    pub cc_entrypoint: String,
    pub user_agent: Option<String>,
    pub system_identity: Option<String>,
    pub anthropic_version: String,
    pub stainless_package_version: String,
    pub stainless_runtime_version: String,
}

impl Default for ClaudeCodeProfile {
    fn default() -> Self {
        Self {
            cc_version: DEFAULT_CC_VERSION.to_string(),
            cc_entrypoint: DEFAULT_CC_ENTRYPOINT.to_string(),
            user_agent: None,
            system_identity: Some(DEFAULT_CLAUDE_CODE_IDENTITY.to_string()),
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_string(),
            stainless_package_version: DEFAULT_STAINLESS_PACKAGE_VERSION.to_string(),
            stainless_runtime_version: DEFAULT_STAINLESS_RUNTIME_VERSION.to_string(),
        }
    }
}

impl ClaudeCodeProfile {
    /// Returns the `User-Agent` header value, deriving `claude-cli/<cc_version> (external, <cc_entrypoint>)`
    /// when `user_agent` is not explicitly overridden.
    pub fn effective_user_agent(&self) -> String {
        self.user_agent.clone().unwrap_or_else(|| {
            format!("claude-cli/{} (external, {})", self.cc_version, self.cc_entrypoint)
        })
    }

    /// Generates a billing header string with a random 32-hex cache-control hash.
    /// Format: `x-anthropic-billing-header: cc_version=<ver>; cc_entrypoint=<entry>; cch=<random 32 hex>`
    pub fn billing_header(&self) -> String {
        let cch = uuid::Uuid::new_v4().to_string().replace('-', "");
        format!(
            "x-anthropic-billing-header: cc_version={}; cc_entrypoint={}; cch={cch}",
            self.cc_version, self.cc_entrypoint
        )
    }

    /// Builds the full HTTP header map for a native Anthropic OAuth request.
    /// Entries in `custom_headers` replace (rather than duplicate) any matching
    /// default header (case-insensitively).
    pub fn build_headers(
        &self,
        api_key: &str,
        anthropic_beta: &str,
        session_id: &str,
        custom_headers: &HashMap<String, String>,
    ) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let insert = |map: &mut HeaderMap, k: &'static str, v: &str| {
            if let (Ok(name), Ok(val)) =
                (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v))
            {
                map.insert(name, val);
            }
        };

        insert(&mut headers, "Authorization", &format!("Bearer {api_key}"));
        insert(&mut headers, "Anthropic-Beta", anthropic_beta);
        insert(&mut headers, "anthropic-version", &self.anthropic_version);
        insert(&mut headers, "X-Client-Request-Id", &uuid::Uuid::new_v4().to_string());
        insert(&mut headers, "X-Claude-Code-Session-Id", session_id);
        insert(&mut headers, "X-Stainless-Timeout", DEFAULT_STAINLESS_TIMEOUT);
        insert(&mut headers, "X-App", &self.cc_entrypoint);
        insert(&mut headers, "User-Agent", &self.effective_user_agent());
        insert(&mut headers, "X-Stainless-Retry-Count", "0");
        insert(&mut headers, "X-Stainless-Runtime-Version", &self.stainless_runtime_version);
        insert(&mut headers, "Content-Type", "application/json");
        insert(&mut headers, "X-Stainless-Os", stainless_os());
        insert(&mut headers, "Anthropic-Dangerous-Direct-Browser-Access", "true");
        insert(&mut headers, "X-Stainless-Arch", stainless_arch());
        insert(&mut headers, "X-Stainless-Lang", DEFAULT_STAINLESS_LANG);
        insert(&mut headers, "X-Stainless-Package-Version", &self.stainless_package_version);
        insert(&mut headers, "Accept", "application/json");
        insert(&mut headers, "X-Stainless-Runtime", DEFAULT_STAINLESS_RUNTIME);

        for (k, v) in custom_headers {
            if let (Ok(name), Ok(val)) =
                (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v))
            {
                headers.insert(name, val);
            }
        }

        headers
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_5_5_gets_full_claude_code_beta_features() {
        let beta = anthropic_beta_for_model("claude-opus-5-5");
        assert!(beta.contains("claude-code-20250219"), "missing claude-code beta: {beta}");
        assert!(beta.contains("effort-2025-11-24"), "missing effort beta: {beta}");
        assert!(
            beta.contains("extended-cache-ttl-2025-04-11"),
            "missing extended-cache-ttl: {beta}"
        );
        assert!(
            beta.contains("mid-conversation-system-2026-04-07"),
            "missing mid-conversation-system: {beta}"
        );
        assert!(beta.contains("advanced-tool-use-2025-11-20"), "missing advanced-tool-use: {beta}");
    }

    #[test]
    fn default_profile_uses_new_cc_version_in_billing_and_user_agent() {
        let profile = ClaudeCodeProfile::default();
        let billing = profile.billing_header();
        assert!(
            billing.starts_with(&format!(
                "x-anthropic-billing-header: cc_version={DEFAULT_CC_VERSION}; cc_entrypoint=cli; cch="
            )),
            "unexpected billing header: {billing}"
        );
        assert_eq!(
            profile.effective_user_agent(),
            format!("claude-cli/{DEFAULT_CC_VERSION} (external, cli)")
        );
    }

    #[test]
    fn custom_cc_version_and_entrypoint_propagate() {
        let profile = ClaudeCodeProfile {
            cc_version: "2.1.400".into(),
            cc_entrypoint: "sdk-cli".into(),
            ..Default::default()
        };
        assert!(profile.billing_header().contains("cc_version=2.1.400; cc_entrypoint=sdk-cli;"));
        assert_eq!(profile.effective_user_agent(), "claude-cli/2.1.400 (external, sdk-cli)");

        let headers = profile.build_headers("tok", "beta", "sess-1", &HashMap::new());
        assert_eq!(headers.get("User-Agent").unwrap(), "claude-cli/2.1.400 (external, sdk-cli)");
        assert_eq!(headers.get("X-App").unwrap(), "sdk-cli");
    }

    #[test]
    fn custom_headers_override_defaults_without_duplication() {
        let profile = ClaudeCodeProfile::default();
        let mut custom = HashMap::new();
        custom.insert("user-agent".to_string(), "custom-ua/1.0".to_string());
        custom.insert("X-Custom".to_string(), "abc".to_string());

        let headers = profile.build_headers("tok", "beta", "sess-1", &custom);
        let ua_values: Vec<_> = headers.get_all("User-Agent").iter().collect();
        assert_eq!(ua_values.len(), 1, "User-Agent must be replaced, not duplicated");
        assert_eq!(ua_values[0], "custom-ua/1.0");
        assert_eq!(headers.get("X-Custom").unwrap(), "abc");
    }

    #[test]
    fn stainless_os_and_arch_are_non_empty() {
        assert!(!stainless_os().is_empty());
        assert!(!stainless_arch().is_empty());
    }
}
