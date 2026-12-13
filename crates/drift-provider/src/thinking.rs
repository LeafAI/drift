//! Translate a session-level reasoning selection into provider-native wire options.
//! Model names alone cannot describe arbitrary gateways. Administrators may override
//! auto-detection, and unsupported models must not advertise a nonfunctional control.

use crate::DriftProviderConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingControl {
    Disabled,
    ReasoningEffort,
    Deepseek,
    QwenBudget,
    QwenEffort,
    AnthropicEffort,
    ThinkingToggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wire {
    Responses,
    ChatEffort,
    Deepseek,
    AnthropicDeepseek,
    AnthropicBudget,
    AnthropicEffortToggle,
    QwenBudget,
    QwenEffort,
    ClaudeEffort,
    Toggle,
}

const STANDARD: &[&str] = &["default", "low", "medium", "high"];
const CLAUDE_MAX: &[&str] = &["default", "low", "medium", "high", "max"];
const CLAUDE_ALL: &[&str] = &["default", "low", "medium", "high", "xhigh", "max"];
const LOW_HIGH: &[&str] = &["default", "low", "high"];
const OPENAI: &[&str] = &["default", "minimal", "low", "medium", "high"];
const OPENAI_NEW: &[&str] = &["default", "none", "low", "medium", "high", "xhigh"];
const CHATGPT: &[&str] = &["default", "none", "minimal", "low", "medium", "high", "xhigh"];
const DEEPSEEK: &[&str] = &["default", "none", "low", "high", "max"];
const QWEN_BUDGET: &[&str] = &["default", "none", "low", "medium", "high"];
const QWEN_EFFORT: &[&str] = &["default", "none", "low", "high", "xhigh"];
const QWEN_38: &[&str] = &["default", "none", "low", "medium", "xhigh"];
const TOGGLE: &[&str] = &["default", "none", "on"];
const KIMI: &[&str] = &["default", "low", "high", "max"];
const GLM_52: &[&str] = &["default", "none", "high", "max"];
const GLM_NEW: &[&str] = &["default", "low", "high", "max"];

#[derive(Debug, Clone, Copy)]
pub(crate) struct ThinkingProfile {
    wire: Wire,
    pub(crate) levels: &'static [&'static str],
}

impl ThinkingProfile {
    fn new(wire: Wire, levels: &'static [&'static str]) -> Self {
        Self { wire, levels }
    }

    pub(crate) fn selected(self, configured: Option<&str>) -> Option<String> {
        // A level retained from a different model must not produce an invalid
        // request after a provider switch or fallback. The UI reports default.
        crate::session_reasoning_effort()
            .filter(|v| v != "default" && self.levels.contains(&v.as_str()))
            .or_else(|| {
                configured.filter(|v| *v != "default" && self.levels.contains(v)).map(str::to_owned)
            })
    }

    pub(crate) fn body(self, level: &str, max_tokens: Option<u32>) -> Value {
        match self.wire {
            Wire::Responses => json!({"reasoning":{"effort":level}}),
            Wire::ChatEffort => json!({"reasoning_effort":level}),
            Wire::Deepseek if level == "none" => {
                json!({"thinking":{"type":"disabled"}})
            }
            Wire::Deepseek => json!({"thinking":{"type":"enabled"},"reasoning_effort":level}),
            Wire::AnthropicDeepseek if level == "none" => json!({"thinking":{"type":"disabled"}}),
            Wire::AnthropicDeepseek => {
                json!({"thinking":{"type":"enabled"},"output_config":{"effort":level}})
            }
            Wire::AnthropicBudget | Wire::AnthropicEffortToggle if level == "none" => {
                json!({"thinking":{"type":"disabled"}})
            }
            Wire::AnthropicBudget => {
                let budget = match level {
                    "low" => 1024,
                    "medium" => 4096,
                    _ => 8192,
                };
                let budget =
                    max_tokens.map_or(budget, |cap| budget.min(cap.saturating_sub(256).max(1)));
                json!({"thinking":{"type":"enabled","budget_tokens":budget}})
            }
            Wire::AnthropicEffortToggle => {
                json!({"thinking":{"type":"enabled"},"output_config":{"effort":level}})
            }
            Wire::QwenBudget if level == "none" => json!({"enable_thinking":false}),
            Wire::QwenBudget => {
                let budget = match level {
                    "low" => 1024,
                    "medium" => 4096,
                    _ => 8192,
                };
                // Reserve room for visible output when a caller configures a cap.
                let budget =
                    max_tokens.map_or(budget, |cap| budget.min(cap.saturating_sub(256).max(1)));
                json!({"enable_thinking":true,"thinking_budget":budget})
            }
            Wire::QwenEffort => json!({"reasoning_effort":level}),
            // Do not force legacy extended thinking: signed Anthropic thinking
            // blocks need lossless tool-turn replay, which is a separate feature.
            // Native effort steers supported models with or without thinking.
            Wire::ClaudeEffort => json!({"output_config":{"effort":level}}),
            Wire::Toggle => {
                json!({"thinking":{"type":if level=="none" {"disabled"} else {"enabled"}}})
            }
        }
    }

    pub(crate) fn omit_temperature(self, level: &str) -> bool {
        self.wire == Wire::Responses && level != "none"
    }

    pub(crate) fn request_fields(
        self,
        configured: Option<&str>,
        max_tokens: Option<u32>,
    ) -> serde_json::Map<String, Value> {
        self.selected(configured)
            .and_then(|level| self.body(&level, max_tokens).as_object().cloned())
            .unwrap_or_default()
    }
}

fn model_name(model: &str) -> String {
    // Gateways often prefix an upstream model with an organization name.
    model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase()
}

fn openai_levels(model: &str) -> Option<&'static [&'static str]> {
    if model.contains("chat-latest") || model.contains("-chat") {
        return None;
    }
    if model.starts_with("gpt-5.1")
        || model.starts_with("gpt-5.2")
        || model.starts_with("gpt-5.3")
        || model.starts_with("gpt-5.4")
        || model.starts_with("gpt-5.5")
        || model.starts_with("gpt-6")
    {
        Some(OPENAI_NEW)
    } else if model.starts_with("gpt-5") {
        Some(OPENAI)
    } else if ["o1", "o3", "o4"]
        .iter()
        .any(|prefix| model == *prefix || model.starts_with(&format!("{prefix}-")))
    {
        Some(STANDARD)
    } else {
        None
    }
}

/// Model-specific effort support, per the Claude Platform effort reference.
/// https://platform.claude.com/docs/en/build-with-claude/effort
/// Do not offer xhigh on Sonnet 4.6 or Opus 4.6, nor max on Opus 4.5.
fn claude_effort_levels(model: &str) -> Option<&'static [&'static str]> {
    let model = model.replace('.', "-");
    let matches_model = |name: &str| {
        model == name || model.strip_prefix(name).is_some_and(|suffix| suffix.starts_with('-'))
    };
    if [
        "claude-sonnet-5",
        "claude-opus-5",
        "claude-haiku-5-5",
        "claude-fable-5",
        "claude-mythos-5",
        "claude-opus-4-7",
        "claude-opus-4-8",
    ]
    .iter()
    .any(|name| matches_model(name))
    {
        Some(CLAUDE_ALL)
    } else if ["claude-sonnet-4-6", "claude-opus-4-6", "claude-mythos-preview"]
        .iter()
        .any(|name| matches_model(name))
    {
        Some(CLAUDE_MAX)
    } else if matches_model("claude-opus-4-5") {
        Some(STANDARD)
    } else {
        None
    }
}

pub(crate) fn profile(config: &DriftProviderConfig) -> Option<ThinkingProfile> {
    let provider = config.provider_type.to_ascii_lowercase();
    let model = model_name(&config.model);
    let anthropic =
        matches!(provider.as_str(), "anthropic" | "anthropic-native" | "anthropic-compatible");
    let responses = matches!(provider.as_str(), "openai" | "openai-chatgpt");
    let compatible =
        matches!(provider.as_str(), "openai-compatible" | "deepseek" | "llama" | "ollama")
            || crate::aliyun::is_aliyun_type(&provider);
    let make = ThinkingProfile::new;
    if let Some(control) = config.thinking_control {
        return match control {
            ThinkingControl::Disabled => None,
            ThinkingControl::ReasoningEffort if responses => {
                Some(make(Wire::Responses, openai_levels(&model).unwrap_or(CHATGPT)))
            }
            ThinkingControl::ReasoningEffort if compatible || anthropic => {
                Some(make(Wire::ChatEffort, STANDARD))
            }
            ThinkingControl::AnthropicEffort if anthropic => {
                Some(make(Wire::ClaudeEffort, claude_effort_levels(&model).unwrap_or(STANDARD)))
            }
            ThinkingControl::Deepseek if compatible => Some(make(Wire::Deepseek, DEEPSEEK)),
            ThinkingControl::Deepseek if anthropic => Some(make(Wire::AnthropicDeepseek, DEEPSEEK)),
            ThinkingControl::QwenBudget if compatible => Some(make(Wire::QwenBudget, QWEN_BUDGET)),
            ThinkingControl::QwenBudget if anthropic => {
                Some(make(Wire::AnthropicBudget, QWEN_BUDGET))
            }
            ThinkingControl::QwenEffort if compatible => Some(make(Wire::QwenEffort, QWEN_EFFORT)),
            ThinkingControl::QwenEffort if anthropic => {
                Some(make(Wire::AnthropicEffortToggle, QWEN_EFFORT))
            }
            ThinkingControl::ThinkingToggle if compatible || anthropic => {
                Some(make(Wire::Toggle, TOGGLE))
            }
            _ => None,
        };
    }
    if provider == "openai-chatgpt" {
        return Some(make(Wire::Responses, openai_levels(&model).unwrap_or(CHATGPT)));
    }
    if (anthropic || compatible)
        && (model.starts_with("kimi-k3")
            || (anthropic && (model == "k3" || model.starts_with("k3."))))
    {
        return Some(make(Wire::ChatEffort, KIMI));
    }
    if (anthropic || compatible) && model.starts_with("mimo-v2") {
        return Some(make(Wire::Toggle, TOGGLE));
    }
    if compatible && model.starts_with("kimi-k2.") && !model.contains("thinking") {
        return Some(make(Wire::Toggle, TOGGLE));
    }
    if anthropic
        && (model.starts_with("deepseek-v4")
            || matches!(
                model.as_str(),
                "deepseek-chat" | "deepseek-reasoner" | "deepseek-pro" | "deepseek-flash"
            ))
    {
        return Some(make(Wire::AnthropicDeepseek, DEEPSEEK));
    }
    if anthropic {
        if model.starts_with("qwen3.8") {
            return Some(make(Wire::AnthropicEffortToggle, QWEN_38));
        }
        if model.starts_with("qwen4") {
            return Some(make(Wire::AnthropicEffortToggle, QWEN_EFFORT));
        }
        if ["qwen3.5", "qwen3.6", "qwen3.7"].iter().any(|prefix| model.starts_with(prefix)) {
            return Some(make(Wire::AnthropicBudget, QWEN_BUDGET));
        }
        if model.starts_with("minimax-m3.1-flash") || model.starts_with("minimax-m4") {
            return Some(make(Wire::ClaudeEffort, STANDARD));
        }
        return claude_effort_levels(&model).map(|levels| make(Wire::ClaudeEffort, levels));
    }
    if responses {
        return openai_levels(&model).map(|levels| make(Wire::Responses, levels));
    }
    if !compatible {
        return None;
    }
    if provider == "deepseek"
        || model.starts_with("deepseek-v4")
        || matches!(
            model.as_str(),
            "deepseek-chat" | "deepseek-reasoner" | "deepseek-pro" | "deepseek-flash"
        )
    {
        return Some(make(Wire::Deepseek, DEEPSEEK));
    }
    if model.starts_with("glm-5.2") {
        return Some(make(Wire::Deepseek, GLM_52));
    }
    if model.starts_with("glm-5.3") || model.starts_with("glm-5.4") {
        return Some(make(Wire::Deepseek, GLM_NEW));
    }
    if ["glm-5", "glm-5.1", "glm-4.7", "glm-4.6", "glm-4.5"]
        .iter()
        .any(|prefix| model == *prefix || model.starts_with(&format!("{prefix}-")))
    {
        return Some(make(Wire::Toggle, TOGGLE));
    }
    if model.starts_with("grok-3-mini") {
        return Some(make(Wire::ChatEffort, LOW_HIGH));
    }
    let aliyun = crate::aliyun::is_aliyun_type(&provider)
        || config
            .base_url
            .as_deref()
            .is_some_and(|url| url.contains("dashscope") || url.contains("modelstudio"));
    if aliyun
        && (model.starts_with("qwen4")
            || model.starts_with("qwen3.8")
            || model.starts_with("qwen3.7")
            || model.starts_with("qwen3.6")
            || model.starts_with("qwen3.5")
            || (model.starts_with("qwen3-") && !model.contains("instruct")))
    {
        // Newer models reject simultaneous effort and budget. Keep the
        // existing dialect if the administrator supplied one in extra_body.
        let budget = config.extra_body.contains_key("thinking_budget");
        let effort = config.extra_body.contains_key("reasoning_effort");
        if budget && effort {
            return None;
        }
        return Some(
            if effort || (!budget && (model.starts_with("qwen4") || model.starts_with("qwen3.8"))) {
                make(
                    Wire::QwenEffort,
                    if model.starts_with("qwen3.8") { QWEN_38 } else { QWEN_EFFORT },
                )
            } else {
                make(Wire::QwenBudget, QWEN_BUDGET)
            },
        );
    }
    if model.starts_with("gemini-2.5") || model.starts_with("gemini-3") {
        return Some(make(
            Wire::ChatEffort,
            if model.starts_with("gemini-3-pro") { LOW_HIGH } else { STANDARD },
        ));
    }
    if model.starts_with("gpt-oss") {
        return Some(make(Wire::ChatEffort, STANDARD));
    }
    if let Some(levels) = openai_levels(&model) {
        return Some(make(Wire::ChatEffort, levels));
    }
    None
}

impl DriftProviderConfig {
    /// Provider/model-specific levels discoverable over ACP. Empty means the
    /// current endpoint has no known native control, not a simulated one.
    pub fn thinking_levels(&self) -> &'static [&'static str] {
        profile(self).map_or(&[], |p| p.levels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_reasoning_models_and_unknown_endpoints() {
        for (provider, model, expected) in [
            ("openai", "gpt-5.2", Wire::Responses),
            ("openai-compatible", "gemini-3-pro-preview", Wire::ChatEffort),
            ("deepseek", "deepseek-v4-pro", Wire::Deepseek),
            ("aliyun", "qwen3.5-plus", Wire::QwenBudget),
            ("aliyun", "qwen4-max", Wire::QwenEffort),
            ("anthropic", "claude-sonnet-4-6", Wire::ClaudeEffort),
            ("anthropic-compatible", "claude-opus-4-5", Wire::ClaudeEffort),
            ("ollama", "gpt-oss:20b", Wire::ChatEffort),
            ("anthropic-compatible", "mimo-v2.6-pro", Wire::Toggle),
            ("anthropic-compatible", "k3", Wire::ChatEffort),
            ("openai-compatible", "glm-5.2", Wire::Deepseek),
            ("openai-compatible", "kimi-k3", Wire::ChatEffort),
            ("anthropic-compatible", "deepseek-v4-pro", Wire::AnthropicDeepseek),
        ] {
            let config = DriftProviderConfig::new(provider, model);
            assert_eq!(profile(&config).unwrap().wire, expected, "{provider}/{model}");
        }
        assert!(DriftProviderConfig::new("openai", "gpt-4o").thinking_levels().is_empty());
        assert!(
            DriftProviderConfig::new("openai-compatible", "custom-model")
                .thinking_levels()
                .is_empty()
        );
        let mut config = DriftProviderConfig::new("openai-compatible", "custom-model");
        config.thinking_control = Some(ThinkingControl::ReasoningEffort);
        assert_eq!(config.thinking_levels(), STANDARD);
        config.thinking_control = Some(ThinkingControl::Disabled);
        assert!(config.thinking_levels().is_empty());
    }
    #[test]
    fn claude_effort_options_follow_model_capabilities() {
        for provider in ["anthropic", "anthropic-native", "anthropic-compatible"] {
            for (model, levels) in [
                ("claude-sonnet-5-5", CLAUDE_ALL),
                ("gateway/claude-sonnet-5.5", CLAUDE_ALL),
                ("claude-sonnet-5", CLAUDE_ALL),
                ("claude-opus-5-5", CLAUDE_ALL),
                ("claude-haiku-5-5", CLAUDE_ALL),
                ("claude-fable-5-1", CLAUDE_ALL),
                ("claude-mythos-5-2", CLAUDE_ALL),
                ("claude-opus-4-7", CLAUDE_ALL),
                ("claude-opus-4-8", CLAUDE_ALL),
                ("claude-sonnet-4-6", CLAUDE_MAX),
                ("claude-opus-4-6", CLAUDE_MAX),
                ("claude-mythos-preview", CLAUDE_MAX),
                ("claude-opus-4-5-20251101", STANDARD),
            ] {
                let mut config = DriftProviderConfig::new(provider, model);
                assert_eq!(config.thinking_levels(), levels, "{provider}/{model}");
                config.thinking_control = Some(ThinkingControl::AnthropicEffort);
                assert_eq!(
                    config.thinking_levels(),
                    levels,
                    "explicit dialect: {provider}/{model}"
                );
            }
            assert!(
                DriftProviderConfig::new(provider, "claude-haiku-4-5").thinking_levels().is_empty()
            );
        }
    }

    #[tokio::test]
    async fn claude_extra_high_and_max_remain_native_and_model_specific() {
        let new = profile(&DriftProviderConfig::new("anthropic", "claude-sonnet-5-5")).unwrap();
        let old = profile(&DriftProviderConfig::new("anthropic", "claude-sonnet-4-6")).unwrap();
        for level in ["xhigh", "max"] {
            let body = crate::with_reasoning_effort(Some(level.into()), async {
                new.request_fields(Some("medium"), None)
            })
            .await;
            assert_eq!(body["output_config"]["effort"], level);
        }
        let body = crate::with_reasoning_effort(Some("xhigh".into()), async {
            old.request_fields(Some("medium"), None)
        })
        .await;
        assert_eq!(body["output_config"]["effort"], "medium");
    }

    #[test]
    fn provider_wire_fields_are_distinct() {
        let p = |wire, levels| ThinkingProfile::new(wire, levels);
        assert_eq!(
            p(Wire::Responses, OPENAI_NEW).body("high", None),
            json!({"reasoning":{"effort":"high"}})
        );
        assert_eq!(
            p(Wire::ChatEffort, STANDARD).body("medium", None),
            json!({"reasoning_effort":"medium"})
        );
        assert_eq!(
            p(Wire::Deepseek, DEEPSEEK).body("max", None),
            json!({"thinking":{"type":"enabled"},"reasoning_effort":"max"})
        );
        assert_eq!(p(Wire::Deepseek, DEEPSEEK).body("none", None)["thinking"]["type"], "disabled");
        assert_eq!(
            p(Wire::QwenBudget, QWEN_BUDGET).body("high", Some(2048)),
            json!({"enable_thinking":true,"thinking_budget":1792})
        );
        assert_eq!(
            p(Wire::QwenEffort, QWEN_EFFORT).body("high", None),
            json!({"reasoning_effort":"high"})
        );
        assert_eq!(
            p(Wire::ClaudeEffort, STANDARD).body("high", None),
            json!({"output_config":{"effort":"high"}})
        );
    }
    #[tokio::test]
    async fn stale_level_after_provider_switch_uses_configured_default() {
        let profile = profile(&DriftProviderConfig::new("deepseek", "deepseek-v4-pro")).unwrap();
        let selected = crate::with_reasoning_effort(Some("medium".into()), async {
            profile.selected(Some("low"))
        })
        .await;
        assert_eq!(selected.as_deref(), Some("low"));
    }
}
