//! Opaque provider state that must accompany an assistant turn when it is sent back.

use serde::{Deserialize, Serialize};

/// Reasoning items a provider returned for one assistant turn. Dropping them forces the model to
/// re-derive its reasoning on the next call of the same turn, which is billed again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderReplay {
    pub provider: String,
    pub model: String,
    pub items: Vec<serde_json::Value>,
}

impl ProviderReplay {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Items that may be sent to `provider`/`model`; none when produced by anything else.
    pub fn items_for(&self, provider: &str, model: &str) -> &[serde_json::Value] {
        if self.provider == provider && self.model == model { &self.items } else { &[] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replay() -> ProviderReplay {
        ProviderReplay {
            provider: "openai-chatgpt".into(),
            model: "m1".into(),
            items: vec![serde_json::json!({"type": "reasoning", "encrypted_content": "x"})],
        }
    }

    #[test]
    fn items_are_only_offered_to_the_provider_and_model_that_produced_them() {
        let r = replay();
        assert_eq!(r.items_for("openai-chatgpt", "m1").len(), 1);
        assert!(r.items_for("openai-chatgpt", "m2").is_empty());
        assert!(r.items_for("anthropic", "m1").is_empty());
    }

    #[test]
    fn survives_a_json_round_trip() {
        let r = replay();
        let back: ProviderReplay =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }
}
