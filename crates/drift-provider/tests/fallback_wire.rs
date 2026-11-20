//! `fallback_model`: when the main model's request is rejected for a capacity reason, the same
//! request is made once to the fallback model. Checked on the wire against a mock server that
//! answers per model.

use drift_provider::{DriftProvider, DriftProviderConfig, DriftProviderError, TextGenerator};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn completion(model: &str, text: &str) -> Value {
    json!({"id":"c","object":"chat.completion","created":0,"model":model,
        "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":text,"tool_calls":null}}],
        "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}})
}

fn sse(model: &str, text: &str) -> String {
    format!(
        "data: {{\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"{text}\"}},\"finish_reason\":null}}]}}\n\n\
         data: {{\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}}}\n\n\
         data: [DONE]\n\n"
    )
}

const URL_PATH: &str = "/v1/chat/completions";

/// A server whose `main` model answers with `main_status` (200 means success) and whose `backup`
/// model always succeeds.
async fn server(main_status: u16) -> MockServer {
    let s = MockServer::start().await;
    let main = if main_status == 200 {
        ResponseTemplate::new(200).set_body_json(completion("main", "from main"))
    } else {
        ResponseTemplate::new(main_status)
            .set_body_json(json!({"error": {"message": "nope", "code": "x"}}))
    };
    Mock::given(method("POST"))
        .and(path(URL_PATH))
        .and(body_partial_json(json!({"model": "main"})))
        .respond_with(main)
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path(URL_PATH))
        .and(body_partial_json(json!({"model": "backup"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion("backup", "from backup")))
        .mount(&s)
        .await;
    s
}

fn provider(server: &MockServer, fallback: Option<&str>) -> DriftProvider {
    let mut cfg = DriftProviderConfig::new("openai-compatible", "main")
        .with_api_key("k")
        .with_base_url(format!("{}/v1", server.uri()));
    if let Some(f) = fallback {
        cfg = cfg.with_fallback_model(f);
    }
    DriftProvider::new(cfg).unwrap()
}

fn messages() -> aisdk::core::Messages {
    vec![aisdk::core::Message::User("hi".into())]
}

/// The models asked, in order, with the SDK's own retries of one request folded into a single
/// entry: the SDK retries 429/502/503/504 itself (three times, with backoff) before drift sees the
/// error, and a blip that clears must not switch models. What matters here is which model each
/// *attempt* went to.
async fn models_asked(server: &MockServer) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in server.received_requests().await.unwrap() {
        let model = serde_json::from_slice::<Value>(&r.body).unwrap()["model"]
            .as_str()
            .unwrap()
            .to_string();
        if out.last() != Some(&model) {
            out.push(model);
        }
    }
    out
}

/// How many requests reached the server in all, SDK retries included.
async fn requests_made(server: &MockServer) -> usize {
    server.received_requests().await.unwrap().len()
}

#[tokio::test]
async fn a_rate_limited_main_model_falls_back_once_and_the_answer_is_the_fallbacks() {
    let s = server(429).await;
    let mut p = provider(&s, Some("backup"));
    let out = TextGenerator::generate_text(&mut p, messages()).await.unwrap();
    assert_eq!(out.text, "from backup");
    assert_eq!(
        out.model_used.as_deref(),
        Some("backup"),
        "the usage report names the model that answered"
    );
    assert_eq!(models_asked(&s).await, ["main", "backup"]);
}

#[tokio::test]
async fn every_capacity_status_falls_back() {
    for status in [429u16, 408, 500, 502, 503, 504, 529] {
        let s = server(status).await;
        let mut p = provider(&s, Some("backup"));
        let out = TextGenerator::generate_text(&mut p, messages())
            .await
            .unwrap_or_else(|e| panic!("{status}: {e}"));
        assert_eq!(out.text, "from backup", "{status}");
    }
}

#[tokio::test]
async fn a_request_the_main_model_got_wrong_is_not_retried_elsewhere() {
    // These say the request or the account is wrong, not that capacity ran out: the fallback
    // would fail the same way, or worse, quietly paper over a broken credential.
    for status in [400u16, 401, 403, 404, 422] {
        let s = server(status).await;
        let mut p = provider(&s, Some("backup"));
        let err = TextGenerator::generate_text(&mut p, messages()).await.err().unwrap();
        assert_eq!(drift_provider::http_status(&err).map(|c| c.as_u16()), Some(status), "{status}");
        assert_eq!(models_asked(&s).await, ["main"], "{status}: the fallback was not asked");
    }
}

#[tokio::test]
async fn without_a_fallback_a_rate_limit_is_the_error_it_always_was() {
    let s = server(429).await;
    let mut p = provider(&s, None);
    let err = TextGenerator::generate_text(&mut p, messages()).await.err().unwrap();
    assert!(drift_provider::is_rate_limited(&err));
    assert_eq!(models_asked(&s).await, ["main"]);
}

#[tokio::test]
async fn a_successful_main_model_never_touches_the_fallback() {
    let s = server(200).await;
    let mut p = provider(&s, Some("backup"));
    let out = TextGenerator::generate_text(&mut p, messages()).await.unwrap();
    assert_eq!(out.text, "from main");
    assert_eq!(models_asked(&s).await, ["main"]);
}

#[tokio::test]
async fn the_fallback_is_per_request_the_next_request_tries_the_main_model_again() {
    let s = server(429).await;
    let mut p = provider(&s, Some("backup"));
    TextGenerator::generate_text(&mut p, messages()).await.unwrap();
    TextGenerator::generate_text(&mut p, messages()).await.unwrap();
    assert_eq!(
        models_asked(&s).await,
        ["main", "backup", "main", "backup"],
        "the second request starts at the main model again, not at the fallback"
    );
}

#[tokio::test]
async fn when_the_fallback_fails_too_its_error_is_returned() {
    let s = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(URL_PATH))
        .and(body_partial_json(json!({"model": "main"})))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({"error":{"message":"busy"}})))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path(URL_PATH))
        .and(body_partial_json(json!({"model": "backup"})))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({"error":{"message":"down"}})))
        .mount(&s)
        .await;
    let mut p = provider(&s, Some("backup"));
    let err = TextGenerator::generate_text(&mut p, messages()).await.err().unwrap();
    assert_eq!(drift_provider::http_status(&err).map(|c| c.as_u16()), Some(503));
    assert_eq!(models_asked(&s).await, ["main", "backup"], "main, then the fallback, then stop");
    let total = requests_made(&s).await;
    assert!(total <= 8, "the SDK's own bounded retries only, no fallback loop: {total} requests");
}

#[tokio::test]
async fn a_streaming_request_falls_back_too_and_streams_the_fallbacks_text() {
    let s = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(URL_PATH))
        .and(body_partial_json(json!({"model": "main"})))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({"error":{"message":"busy"}})))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path(URL_PATH))
        .and(body_partial_json(json!({"model": "backup"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse("backup", "streamed"), "text/event-stream"),
        )
        .mount(&s)
        .await;
    let mut p = provider(&s, Some("backup"));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let out = p.generate_text_with_tools_streaming(messages(), None, tx).await.unwrap();
    assert_eq!(out.text, "streamed");
    let mut seen = String::new();
    while let Ok(delta) = rx.try_recv() {
        if let drift_provider::StreamDelta::Text(t) = delta {
            seen.push_str(&t);
        }
    }
    assert_eq!(seen, "streamed", "the client saw only the fallback's text, once");
    assert_eq!(models_asked(&s).await, ["main", "backup"]);
}

#[test]
fn a_fallback_that_is_the_main_model_is_refused() {
    let cfg = DriftProviderConfig::new("openai-compatible", "main")
        .with_api_key("k")
        .with_base_url("http://x/v1")
        .with_fallback_model("main");
    let err = DriftProvider::new(cfg).err().unwrap();
    assert!(matches!(err, DriftProviderError::InvalidConfig(_)), "{err:?}");
    assert!(err.to_string().contains("fallback_model"), "{err}");
}

#[test]
fn an_empty_fallback_model_is_the_same_as_none() {
    let cfg = DriftProviderConfig::new("openai-compatible", "main")
        .with_api_key("k")
        .with_base_url("http://x/v1")
        .with_fallback_model("  ");
    assert!(DriftProvider::new(cfg).is_ok());
}

#[tokio::test]
async fn the_fallback_keeps_the_providers_extra_body_and_key() {
    let s = server(429).await;
    let cfg = DriftProviderConfig::new("openai-compatible", "main")
        .with_api_key("secret-1")
        .with_base_url(format!("{}/v1", s.uri()))
        .with_fallback_model("backup")
        .with_extra_body(json!({"enable_thinking": false}).as_object().cloned().unwrap());
    let mut p = DriftProvider::new(cfg).unwrap();
    TextGenerator::generate_text(&mut p, messages()).await.unwrap();
    let reqs = s.received_requests().await.unwrap();
    assert!(reqs.len() >= 2, "the main model's attempts and then the fallback's");
    for r in &reqs {
        assert_eq!(r.headers.get("authorization").unwrap(), "Bearer secret-1");
        assert_eq!(serde_json::from_slice::<Value>(&r.body).unwrap()["enable_thinking"], false);
    }
}

/// A stream that starts answering and then breaks. Over the wire that failure carries no HTTP
/// status, so it is not a capacity rejection and the fallback is not asked; the guard that also
/// covers a failure *with* a status after output is tested on its own in the crate's unit tests.
#[tokio::test]
async fn a_stream_that_failed_after_it_began_answering_is_not_given_to_the_fallback() {
    let s = MockServer::start().await;
    // A first chunk of text, then an error event inside the stream.
    let broken = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"main\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"half an ans\"},\"finish_reason\":null}]}\n\n\
        data: {\"error\":{\"message\":\"server overloaded\",\"code\":\"overloaded\"}}\n\n";
    Mock::given(method("POST"))
        .and(path(URL_PATH))
        .and(body_partial_json(json!({"model": "main"})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(broken, "text/event-stream"))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path(URL_PATH))
        .and(body_partial_json(json!({"model": "backup"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse("backup", "SECOND"), "text/event-stream"),
        )
        .mount(&s)
        .await;
    let mut p = provider(&s, Some("backup"));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let result = p.generate_text_with_tools_streaming(messages(), None, tx).await;
    let mut seen = String::new();
    while let Ok(d) = rx.try_recv() {
        if let drift_provider::StreamDelta::Text(t) = d {
            seen.push_str(&t);
        }
    }
    assert!(
        !seen.contains("SECOND"),
        "the fallback's words were never mixed into the stream: {seen:?}"
    );
    assert!(
        !models_asked(&s).await.contains(&"backup".to_string()),
        "the fallback was not asked once the client had seen output (result: {result:?})"
    );
}
