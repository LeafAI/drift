//! What an `aliyun` provider (and `extra_body`) puts on the wire, checked against a mock server that
//! records the request. The mock answers like DashScope's OpenAI-compatible endpoint.

use drift_provider::{DriftProvider, DriftProviderConfig, DriftProviderError};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn completion(text: &str) -> Value {
    json!({"id":"c","object":"chat.completion","created":0,"model":"qwen-plus",
        "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":text,"tool_calls":null}}],
        "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}})
}

async fn mock() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/compatible-mode/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion("hello")))
        .mount(&server)
        .await;
    server
}

fn messages() -> aisdk::core::Messages {
    use aisdk::core::{Message, Messages};
    let _ = Messages::default;
    vec![Message::User("hi".into())]
}

async fn only_request(server: &MockServer) -> (Value, wiremock::Request) {
    let requests = server.received_requests().await.expect("recording is on");
    assert_eq!(requests.len(), 1, "exactly one request: {requests:#?}");
    let req = requests.into_iter().next().unwrap();
    (serde_json::from_slice(&req.body).expect("JSON body"), req)
}

fn aliyun(url: &str) -> DriftProviderConfig {
    DriftProviderConfig::new("aliyun", "qwen-plus")
        .with_api_key("sk-test-key")
        .with_base_url(format!("{url}/compatible-mode/v1"))
}

#[tokio::test]
async fn an_aliyun_provider_posts_chat_completions_with_a_bearer_key_and_the_model() {
    let server = mock().await;
    let mut p = DriftProvider::new(aliyun(&server.uri())).unwrap();
    let out = p.generate_text(messages()).await.unwrap();
    assert_eq!(out.text, "hello");
    let (body, req) = only_request(&server).await;
    assert_eq!(req.url.path(), "/compatible-mode/v1/chat/completions");
    assert_eq!(req.headers.get("authorization").unwrap(), "Bearer sk-test-key");
    assert_eq!(body["model"], "qwen-plus");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qwen_and_dashscope_are_names_for_the_same_provider() {
    for name in ["qwen", "dashscope", "Aliyun", "QWEN"] {
        let server = mock().await;
        let mut cfg = aliyun(&server.uri());
        cfg.provider_type = name.to_string();
        let mut p = DriftProvider::new(cfg).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(p.generate_text(messages()).await.unwrap().text, "hello", "{name}");
    }
}

#[test]
fn a_region_that_needs_a_workspace_is_refused_when_the_provider_is_built() {
    let cfg = DriftProviderConfig::new("aliyun", "qwen-plus")
        .with_api_key("k")
        .with_region("ap-southeast-1");
    let err = DriftProvider::new(cfg).expect_err("must be refused");
    assert!(matches!(err, DriftProviderError::InvalidConfig(_)), "{err:?}");
    assert!(err.to_string().contains("workspace_id"), "{err}");
}

#[test]
fn an_unknown_region_is_refused_and_the_supported_ones_are_listed() {
    let cfg =
        DriftProviderConfig::new("aliyun", "qwen-plus").with_api_key("k").with_region("mars-1");
    let err = DriftProvider::new(cfg).expect_err("must be refused").to_string();
    assert!(err.contains("mars-1") && err.contains("ap-southeast-1"), "{err}");
}

#[test]
fn a_region_and_workspace_build_a_provider_without_an_explicit_url() {
    let cfg = DriftProviderConfig::new("aliyun", "qwen-plus")
        .with_api_key("k")
        .with_region("ap-southeast-1")
        .with_workspace_id("llm-abc");
    assert!(DriftProvider::new(cfg).is_ok());
    let mainland = DriftProviderConfig::new("aliyun", "qwen-plus").with_api_key("k");
    assert!(DriftProvider::new(mainland).is_ok(), "no region is mainland China");
}

#[test]
fn an_explicit_base_url_wins_over_region_so_a_proxy_still_works() {
    // The region would be refused (a workspace is missing); the URL means it is never consulted.
    let cfg = DriftProviderConfig::new("aliyun", "qwen-plus")
        .with_api_key("k")
        .with_region("ap-southeast-1")
        .with_base_url("http://127.0.0.1:9/compatible-mode/v1");
    assert!(DriftProvider::new(cfg).is_ok());
}

#[test]
fn without_any_key_the_error_names_the_environment_variable() {
    // The test process may have the variable set; only check the shape when it does not.
    if std::env::var("DASHSCOPE_API_KEY").is_ok() {
        return;
    }
    let cfg = DriftProviderConfig::new("aliyun", "qwen-plus");
    let err = DriftProvider::new(cfg).expect_err("no key").to_string();
    assert!(err.contains("DASHSCOPE_API_KEY"), "{err}");
}

// ---- extra_body ---------------------------------------------------------------------------------

fn extra(v: Value) -> serde_json::Map<String, Value> {
    v.as_object().cloned().unwrap()
}

#[tokio::test]
async fn extra_body_fields_reach_the_request_alongside_the_ones_drift_sets() {
    let server = mock().await;
    let cfg = aliyun(&server.uri()).with_extra_body(extra(
        json!({"enable_thinking": false, "top_k": 20, "nested": {"a": [1]}}),
    ));
    let mut p = DriftProvider::new(cfg).unwrap();
    p.generate_text(messages()).await.unwrap();
    let (body, _) = only_request(&server).await;
    assert_eq!(body["enable_thinking"], false);
    assert_eq!(body["top_k"], 20);
    assert_eq!(body["nested"], json!({"a": [1]}));
    assert_eq!(body["model"], "qwen-plus", "drift's own fields are still there");
    assert!(body["messages"].is_array());
}

#[tokio::test]
async fn extra_body_works_on_a_plain_openai_compatible_provider_too() {
    let server = mock().await;
    let cfg = DriftProviderConfig::new("openai-compatible", "m")
        .with_api_key("k")
        .with_base_url(format!("{}/compatible-mode/v1", server.uri()))
        .with_extra_body(extra(json!({"enable_thinking": true})));
    let mut p = DriftProvider::new(cfg).unwrap();
    p.generate_text(messages()).await.unwrap();
    assert_eq!(only_request(&server).await.0["enable_thinking"], true);
}

#[tokio::test]
async fn with_no_extra_body_the_request_is_exactly_what_it_was() {
    let server = mock().await;
    let mut p = DriftProvider::new(aliyun(&server.uri())).unwrap();
    p.generate_text(messages()).await.unwrap();
    let (body, _) = only_request(&server).await;
    let mut keys: Vec<_> = body.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["messages", "model"], "nothing added when nothing is configured");
}

#[test]
fn extra_body_may_not_replace_a_field_drift_sets() {
    for key in
        ["model", "messages", "tools", "stream", "stream_options", "max_tokens", "temperature"]
    {
        let cfg = aliyun("http://x").with_extra_body(extra(json!({ key: 1, "ok_field": 2 })));
        let err = DriftProvider::new(cfg).err().unwrap_or_else(|| panic!("{key} must be refused"));
        let text = err.to_string();
        assert!(text.contains(key), "{key}: {text}");
        assert!(!text.contains("ok_field"), "only the offending key is named: {text}");
    }
}

#[tokio::test]
async fn extra_body_is_sent_on_a_streaming_request_as_well() {
    let server = MockServer::start().await;
    let sse = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/compatible-mode/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;
    let cfg = aliyun(&server.uri())
        .with_stream_include_usage(true)
        .with_extra_body(extra(json!({"enable_thinking": false})));
    let mut p = DriftProvider::new(cfg).unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    p.generate_text_with_tools_streaming(messages(), None, tx).await.unwrap();
    let (body, _) = only_request(&server).await;
    assert_eq!(body["stream"], true);
    assert_eq!(body["enable_thinking"], false, "extra_body rides on the streaming request");
    assert_eq!(
        body["stream_options"],
        json!({"include_usage": true}),
        "and does not displace the usage option drift adds itself"
    );
}

/// `extra_body` is documented for every provider type that builds its own request body (all but
/// the Anthropic and ChatGPT clients), so each of these must send it.
#[tokio::test]
async fn extra_body_reaches_the_request_on_every_chat_completions_provider_type() {
    for provider_type in ["openai", "deepseek", "llama", "openai-compatible", "aliyun"] {
        let server = mock().await;
        let cfg = DriftProviderConfig::new(provider_type, "m")
            .with_api_key("k")
            .with_base_url(format!("{}/compatible-mode/v1", server.uri()))
            .with_extra_body(extra(json!({"vendor_flag": provider_type})));
        let mut p = DriftProvider::new(cfg).unwrap_or_else(|e| panic!("{provider_type}: {e}"));
        let _ = p.generate_text(messages()).await;
        // `openai` speaks the Responses API, a path this mock does not serve, so only the request
        // body is checked, not the answer.
        let reqs = server.received_requests().await.unwrap();
        assert!(!reqs.is_empty(), "{provider_type}: no request was made");
        assert_eq!(
            serde_json::from_slice::<Value>(&reqs[0].body).unwrap()["vendor_flag"],
            provider_type,
            "{provider_type} dropped extra_body"
        );
    }
}

#[test]
fn extra_body_naming_a_reserved_field_is_refused_on_every_provider_type_that_sends_it() {
    for provider_type in ["openai", "deepseek", "llama", "openai-compatible", "aliyun"] {
        let cfg = DriftProviderConfig::new(provider_type, "m")
            .with_api_key("k")
            .with_base_url("http://x/v1")
            .with_extra_body(extra(json!({"model": "other"})));
        let err = DriftProvider::new(cfg).err().unwrap_or_else(|| panic!("{provider_type}"));
        assert!(err.to_string().contains("extra_body"), "{provider_type}: {err}");
    }
}
