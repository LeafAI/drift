//! E2E test: a real request against the ChatGPT-subscription backend
//! (`https://chatgpt.com/backend-api/codex/responses`) using drift's own
//! `openai-chatgpt` provider, through the exact same `DriftProvider::new`
//! + `generate_text` path the ACP server uses.
//!
//! Requires a valid drift ChatGPT credential file (`drift auth
//! chatgpt-login`, or `~/.drift/chatgpt_auth.json` populated some other
//! way) to already exist -- this test does not perform an interactive
//! login itself.
//!
//! Run with:
//!   cargo test -p drift-provider --test chatgpt_e2e -- --ignored --nocapture

use drift_provider::{DriftProvider, DriftProviderConfig};

#[tokio::test]
#[ignore = "requires a real, already-logged-in ~/.drift/chatgpt_auth.json and network access"]
async fn live_chatgpt_backend_responds_to_a_simple_prompt() {
    let config = DriftProviderConfig::new("openai-chatgpt", "gpt-5.5");
    let mut provider = DriftProvider::new(config).expect("failed to build openai-chatgpt provider");

    let messages =
        vec![aisdk::core::messages::Message::User("Reply with exactly the word: OK".into())];

    let response =
        provider.generate_text(messages).await.expect("live ChatGPT backend request failed");

    println!("response.text = {:?}", response.text);
    println!("response.usage = {:?}", response.usage);

    assert!(!response.text.trim().is_empty(), "expected a non-empty reply from ChatGPT backend");
}

#[tokio::test]
#[ignore = "requires a real, already-logged-in ~/.drift/chatgpt_auth.json and network access"]
async fn live_chatgpt_backend_executes_a_tool_call() {
    use aisdk::core::tools::{Tool, ToolExecute, ToolList};
    use schemars::schema_for;
    use serde::Deserialize;

    #[derive(Deserialize, schemars::JsonSchema)]
    struct NoArgs {}

    let tool = Tool::builder()
        .name("get_secret_number")
        .description("Returns a secret number the user needs.")
        .input_schema(schema_for!(NoArgs))
        .execute(ToolExecute::from_sync(|_ctx, _input| {
            Ok(serde_json::json!({ "secret_number": 42 }).to_string())
        }))
        .build()
        .unwrap();
    let tools = ToolList::new(vec![tool]);

    let config = DriftProviderConfig::new("openai-chatgpt", "gpt-5.5");
    let mut provider = DriftProvider::new(config).expect("failed to build openai-chatgpt provider");

    let messages = vec![aisdk::core::messages::Message::User(
        "Call get_secret_number and tell me only the number it returns.".into(),
    )];

    let response = provider
        .generate_text_with_tools(messages, Some(tools))
        .await
        .expect("live ChatGPT backend tool-call request failed");

    println!("response.tool_calls = {:?}", response.tool_calls);
    println!("response.text = {:?}", response.text);

    assert!(
        !response.tool_calls.is_empty(),
        "expected the model to call get_secret_number, got: {response:?}"
    );
    assert_eq!(response.tool_calls[0].name, "get_secret_number");
}
