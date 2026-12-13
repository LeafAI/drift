//! Verify the native request payload, not merely the capability metadata.
//! The fake server intentionally rejects each request so the tests need no
//! real credentials, inference quota or upstream response fixtures.
use drift_provider::{DriftProvider, DriftProviderConfig, ThinkingControl, with_reasoning_effort};
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            json!({"error":{"type":"invalid_request_error","message":"wire fixture"}}),
        ))
        .mount(&server)
        .await;
    server
}

async fn send(provider: &mut DriftProvider, effort: Option<&str>, streaming: bool) {
    let messages = vec![aisdk::core::Message::User("test request".into())];
    with_reasoning_effort(effort.map(str::to_owned), async {
        if streaming {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            assert!(provider.generate_text_with_tools_streaming(messages, None, tx).await.is_err());
        } else {
            assert!(provider.generate_text(messages).await.is_err());
        }
    })
    .await;
}

async fn bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[tokio::test]
async fn provider_adapters_send_native_levels_on_both_request_paths() {
    for (ty, model, effort, expected, bearer) in [
        ("openai", "gpt-5.2", "high", json!({"reasoning":{"effort":"high"}}), false),
        (
            "openai-compatible",
            "gemini-3-flash-preview",
            "medium",
            json!({"reasoning_effort":"medium"}),
            false,
        ),
        (
            "deepseek",
            "deepseek-v4-pro",
            "max",
            json!({"thinking":{"type":"enabled"},"reasoning_effort":"max"}),
            false,
        ),
        (
            "aliyun",
            "qwen3.5-plus",
            "medium",
            json!({"enable_thinking":true,"thinking_budget":4096}),
            false,
        ),
        ("aliyun", "qwen4-max", "high", json!({"reasoning_effort":"high"}), false),
        (
            "anthropic",
            "claude-sonnet-4-6",
            "high",
            json!({"output_config":{"effort":"high"}}),
            false,
        ),
        ("anthropic", "claude-sonnet-4-6", "low", json!({"output_config":{"effort":"low"}}), true),
        (
            "anthropic-compatible",
            "claude-opus-4-5",
            "medium",
            json!({"output_config":{"effort":"medium"}}),
            false,
        ),
        (
            "anthropic-compatible",
            "mimo-v2.6-pro",
            "none",
            json!({"thinking":{"type":"disabled"}}),
            false,
        ),
        ("anthropic-compatible", "k3", "max", json!({"reasoning_effort":"max"}), false),
        (
            "openai-compatible",
            "glm-5.2",
            "high",
            json!({"thinking":{"type":"enabled"},"reasoning_effort":"high"}),
            false,
        ),
        ("openai-compatible", "kimi-k3", "high", json!({"reasoning_effort":"high"}), false),
        (
            "anthropic-compatible",
            "qwen3.7-max",
            "low",
            json!({"thinking":{"type":"enabled","budget_tokens":1024}}),
            false,
        ),
        (
            "anthropic-compatible",
            "qwen3.7-plus",
            "none",
            json!({"thinking":{"type":"disabled"}}),
            false,
        ),
        ("ollama", "gpt-oss:20b", "medium", json!({"reasoning_effort":"medium"}), false),
    ] {
        let server = server().await;
        let mut config = DriftProviderConfig::new(ty, model)
            .with_api_key("test-key")
            .with_base_url(&server.uri());
        if bearer {
            config.auth_type = Some("bearer".into());
        }
        let mut provider =
            DriftProvider::new(config).unwrap_or_else(|e| panic!("{ty}/{model}: {e}"));
        send(&mut provider, Some(effort), false).await;
        send(&mut provider, Some(effort), true).await;
        let bodies = bodies(&server).await;
        assert_eq!(bodies.len(), 2, "{ty}/{model}: {bodies:?}");
        for body in bodies {
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&body[key], value, "{ty}/{model}: missing native {key}: {body}");
            }
        }
    }
}

#[tokio::test]
async fn default_and_override_do_not_mutate_the_shared_provider() {
    let server = server().await;
    let config = DriftProviderConfig::new("openai-compatible", "custom-gateway")
        .with_api_key("test-key")
        .with_base_url(&server.uri())
        .with_reasoning_effort("low");
    let mut config = config;
    config.thinking_control = Some(ThinkingControl::ReasoningEffort);
    let mut provider = DriftProvider::new(config).unwrap();
    send(&mut provider, Some("high"), false).await;
    send(&mut provider, None, false).await;
    send(&mut provider, Some("max"), false).await;
    let bodies = bodies(&server).await;
    assert_eq!(
        bodies.iter().map(|b| b["reasoning_effort"].as_str().unwrap()).collect::<Vec<_>>(),
        ["high", "low", "low"]
    );
}

#[tokio::test]
async fn qwen_request_override_preserves_unrelated_provider_extra_body() {
    let server = server().await;
    let config = DriftProviderConfig::new("aliyun", "qwen3.5-plus")
        .with_api_key("test-key")
        .with_base_url(&server.uri())
        .with_extra_body(
            json!({"enable_thinking":false,"thinking_budget":128,"custom_flag":true})
                .as_object()
                .unwrap()
                .clone(),
        );
    let mut provider = DriftProvider::new(config).unwrap();
    send(&mut provider, Some("high"), false).await;
    send(&mut provider, None, false).await;
    let bodies = bodies(&server).await;
    assert_eq!(bodies[0]["enable_thinking"], true);
    assert_eq!(bodies[0]["thinking_budget"], 8192);
    assert_eq!(bodies[0]["custom_flag"], true);
    assert_eq!(bodies[1]["enable_thinking"], false);
    assert_eq!(bodies[1]["thinking_budget"], 128);
}

#[tokio::test]
async fn sonnet_55_exposes_and_sends_all_effort_levels_across_transports() {
    for (ty, bearer) in [("anthropic", false), ("anthropic", true), ("anthropic-compatible", false)]
    {
        let server = server().await;
        let mut config = DriftProviderConfig::new(ty, "claude-sonnet-5-5")
            .with_api_key("test-key")
            .with_base_url(&server.uri());
        if bearer {
            config.auth_type = Some("bearer".into());
        }
        assert_eq!(config.thinking_levels(), ["default", "low", "medium", "high", "xhigh", "max"]);
        let mut provider = DriftProvider::new(config).unwrap();
        let levels = ["low", "medium", "high", "xhigh", "max"];
        for level in levels {
            send(&mut provider, Some(level), false).await;
            send(&mut provider, Some(level), true).await;
        }
        send(&mut provider, None, false).await;
        let bodies = bodies(&server).await;
        assert_eq!(bodies.len(), 11, "{ty}/{bearer}");
        for (i, level) in levels.iter().enumerate() {
            for body in &bodies[i * 2..i * 2 + 2] {
                assert_eq!(body["output_config"]["effort"], *level, "{ty}/{bearer}: {body}");
                assert_ne!(body["thinking"]["type"], "disabled");
            }
        }
        assert!(bodies[10].get("output_config").is_none());
    }
}
