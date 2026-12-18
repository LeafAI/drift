//! Gemini's OpenAI endpoint can send complete, unindexed calls in separate
//! events and terminate them with "stop". Only the first call is signed.
use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::{AssistantMessage, Message, ToolCallInfo, ToolResultInfo};
use aisdk::extensions::Extensions;
use drift_provider::{DriftProvider, DriftProviderConfig, StreamDelta};
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const MODEL: &str = "gemini-4-hydrogen";

fn stream(choices: Vec<Value>) -> ResponseTemplate {
    let mut body = String::new();
    for choice in choices {
        let chunk = json!({
            "object":"chat.completion.chunk", "id":"turn", "created":1, "model":MODEL,
            "choices":[choice]
        });
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

#[tokio::test]
async fn gemini_stream_keeps_parallel_calls_and_replays_the_signature_on_its_original_call() {
    let server = MockServer::start().await;
    let signature = json!({"google":{"thought_signature":"opaque-signature"}});
    let call = |id: &str, city: &str| {
        json!({
            "id":id, "type":"function",
            "function":{"name":"get_code", "arguments":json!({"city":city}).to_string()}
        })
    };
    let mut first = call("a", "Paris");
    first["extra_content"] = signature.clone();
    Mock::given(method("POST"))
        .respond_with(stream(vec![
            json!({"index":0,"delta":{"role":"assistant","tool_calls":[first]}}),
            json!({"index":0,"delta":{"role":"assistant","tool_calls":[call("b","London")]}}),
            json!({"index":0,"delta":{"role":"assistant"},"finish_reason":"stop"}),
        ]))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(stream(vec![
            json!({"delta":{"content":"Done"}}),
            json!({"delta":{},"finish_reason":"stop"}),
        ]))
        .expect(1)
        .mount(&server)
        .await;

    let mut provider = DriftProvider::new(
        DriftProviderConfig::new("openai-compatible", MODEL)
            .with_base_url(server.uri())
            .with_api_key("test"),
    )
    .unwrap();
    let mut history = vec![Message::User("Get both city codes".into())];
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let answer = provider
        .generate_text_with_tools_streaming(history.clone(), None, tx.clone())
        .await
        .unwrap();
    assert_eq!(answer.tool_calls.len(), 2);
    // The inactivity timer receives progress, but the chat stays free of
    // empty messages while Gemini streams the tool calls.
    assert_eq!(rx.try_recv().unwrap(), StreamDelta::Activity);
    while let Ok(delta) = rx.try_recv() {
        assert_eq!(delta, StreamDelta::Activity);
    }
    let mut calls = Vec::new();
    let mut results = Vec::new();
    for (tc, (id, city, code)) in
        answer.tool_calls.iter().zip([("a", "Paris", "PAR"), ("b", "London", "LON")])
    {
        assert_eq!(tc.id.as_deref(), Some(id));
        assert_eq!(tc.name, "get_code");
        assert_eq!(tc.arguments, json!({"city":city}));
        let mut info = ToolCallInfo::new(&tc.name);
        info.id(id);
        info.input(tc.arguments.clone());
        calls.push(info);
        let mut result = ToolResultInfo::new(&tc.name);
        result.id(id);
        result.output(json!(code));
        results.push(Message::Tool(result));
    }
    let extensions = Extensions::default();
    extensions.insert(answer.provider_replay.expect("signed tool call"));
    history.push(Message::Assistant(AssistantMessage {
        content: LanguageModelResponseContentType::ReasonedResponse {
            reasoning: String::new(),
            text: String::new(),
            tool_calls: calls,
            extensions,
        },
        usage: None,
    }));
    history.extend(results);
    let reply = provider.generate_text_with_tools_streaming(history, None, tx).await.unwrap();
    assert_eq!(reply.text, "Done");
    assert!(reply.tool_calls.is_empty());
    assert!(matches!(rx.recv().await, Some(StreamDelta::Text(s)) if s == "Done"));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let body: Value = requests[1].body_json().unwrap();
    let calls = &body["messages"][1]["tool_calls"];
    assert_eq!(calls[0]["id"], "a");
    assert_eq!(calls[0]["extra_content"], signature);
    assert_eq!(calls[1]["id"], "b");
    assert!(calls[1].get("extra_content").is_none());
}
