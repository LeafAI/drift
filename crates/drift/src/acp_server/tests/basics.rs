use super::*;

// Coverage for "does 'deepseek' default to requiring reasoning_content"
// now lives in drift-provider's
// `default_requires_reasoning_content_is_true_only_for_deepseek_variants`
// and `effective_requires_reasoning_content_*` tests, next to
// `DriftProviderConfig` itself.

#[tokio::test]
async fn test_session_manager_add_and_get_messages() {
    let manager = make_session_manager();
    let session = manager.create_session_with_id("test-session", "Test".to_string()).await;

    manager.add_message(&session.id, Message::User("Hello".into())).await.unwrap();

    let messages = manager.get_messages(&session.id).await.unwrap();
    assert_eq!(messages.len(), 1);
}

#[test]
fn test_acp_server_list_tools_empty() {
    let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
    let registry = ToolRegistry::new();
    let mcp_manager = McpClientManager::new();
    let session_manager = make_session_manager();

    let server = AcpServer::new(
        config,
        registry,
        mcp_manager,
        session_manager,
        None,
        None,
        false,
        CompactionConfig::default(),
        PermissionRuntime::default(),
        String::new(),
        None,
        MemoryBinding::empty(),
        crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
        Default::default(),
        Duration::from_secs(30),
        std::sync::Arc::new(crate::config::DriftConfig::default()),
    )
    .unwrap();
    assert!(server.list_tools().is_empty());
}

#[test]
fn test_acp_server_list_tools_with_tools() {
    let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
    let mut registry = ToolRegistry::new();
    registry.register("mock_tool", MockTool);
    let mcp_manager = McpClientManager::new();
    let session_manager = make_session_manager();

    let server = AcpServer::new(
        config,
        registry,
        mcp_manager,
        session_manager,
        None,
        None,
        false,
        CompactionConfig::default(),
        PermissionRuntime::default(),
        String::new(),
        None,
        MemoryBinding::empty(),
        crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
        Default::default(),
        Duration::from_secs(30),
        std::sync::Arc::new(crate::config::DriftConfig::default()),
    )
    .unwrap();
    let tools = server.list_tools();
    assert_eq!(tools.len(), 1);
    assert!(tools.contains(&"mock_tool".to_string()));
}

#[test]
fn test_acp_server_state_access() {
    let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
    let registry = ToolRegistry::new();
    let mcp_manager = McpClientManager::new();
    let session_manager = make_session_manager();

    let server = AcpServer::new(
        config,
        registry,
        mcp_manager,
        session_manager,
        None,
        None,
        false,
        CompactionConfig::default(),
        PermissionRuntime::default(),
        String::new(),
        None,
        MemoryBinding::empty(),
        crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
        Default::default(),
        Duration::from_secs(30),
        std::sync::Arc::new(crate::config::DriftConfig::default()),
    )
    .unwrap();
    let state = server.state();
    assert!(state.tool_registry.list().is_empty());
}

#[test]
fn test_acp_server_error_display() {
    let error = AcpServerError::SessionNotFound("test".to_string());
    assert!(error.to_string().contains("test"));
}

#[test]
fn test_acp_server_error_invalid_request() {
    let error = AcpServerError::InvalidRequest("bad request".to_string());
    assert!(error.to_string().contains("bad request"));
}

#[test]
fn test_tool_error_display() {
    let error = AcpServerError::ToolError("execution failed".to_string());
    assert!(error.to_string().contains("execution failed"));
}

#[test]
fn test_message_builder_creates_messages() {
    let messages =
        Message::builder().system("You are helpful").user("Hello").assistant("Hi there").build();

    assert_eq!(messages.len(), 3);
}

#[test]
fn test_message_build_single() {
    let message = Message::User("Test".into());
    match message {
        Message::User(_) => {}
        _ => panic!("Expected User message"),
    }
}

#[test]
fn test_extract_text_from_prompt_empty() {
    let blocks = Vec::new();
    let text = extract_text_from_prompt(&blocks);
    assert!(text.is_empty());
}

#[test]
fn test_extract_text_from_prompt_with_text() {
    let blocks = vec![
        create_text_content_block("Hello".to_string()),
        create_text_content_block("World".to_string()),
    ];
    let text = extract_text_from_prompt(&blocks);
    assert_eq!(text, "Hello\nWorld");
}

#[test]
fn test_create_text_content_block() {
    let block = create_text_content_block("test".to_string());
    match block {
        ContentBlock::Text(text_content) => {
            assert_eq!(text_content.text, "test");
        }
        _ => panic!("Expected Text content block"),
    }
}

#[test]
fn attachment_admission_accepts_inline_text_and_rejects_invalid_images_and_blobs() {
    let resource:ContentBlock=serde_json::from_value(serde_json::json!({"type":"resource","resource":{"uri":"attachment:///notes.txt","mimeType":"text/plain","text":"example"}})).unwrap();
    assert!(validate_attachments(std::slice::from_ref(&resource)).is_ok());
    assert!(attachment_text(std::slice::from_ref(&resource)).contains("example"));
    let image = ContentBlock::Image(agent_client_protocol::schema::v1::ImageContent::new(
        "aGVsbG8=",
        "image/png",
    ));
    assert!(validate_attachments(&[image]).is_err());
    let blob:ContentBlock=serde_json::from_value(serde_json::json!({"type":"resource","resource":{"uri":"file:///etc/passwd","mimeType":"application/octet-stream","blob":"aGVsbG8="}})).unwrap();
    assert!(validate_attachments(&[blob]).is_err());
    assert!(validate_attachments(&vec![resource; MAX_ATTACHMENTS + 1]).is_err());
}

#[test]
fn test_extract_media_from_prompt_empty_for_text_only_blocks() {
    let blocks = vec![create_text_content_block("just text".to_string())];
    let media = extract_media_from_prompt(&blocks);
    assert!(media.is_empty());
}

#[test]
fn test_extract_media_from_prompt_collects_image_blocks() {
    use agent_client_protocol::schema::v1::ImageContent;
    let blocks = vec![
        create_text_content_block("what is this?".to_string()),
        ContentBlock::Image(ImageContent::new("aGVsbG8=", "image/png")),
    ];
    let media = extract_media_from_prompt(&blocks);
    assert_eq!(media.len(), 1);
    assert_eq!(media[0].data, "aGVsbG8=");
    assert_eq!(media[0].mime_type, "image/png");
}

#[test]
fn test_extract_media_from_prompt_collects_multiple_images_in_order() {
    use agent_client_protocol::schema::v1::ImageContent;
    let blocks = vec![
        ContentBlock::Image(ImageContent::new("aW1hZ2Ux", "image/png")),
        ContentBlock::Image(ImageContent::new("aW1hZ2Uy", "image/jpeg")),
    ];
    let media = extract_media_from_prompt(&blocks);
    assert_eq!(media.len(), 2);
    assert_eq!(media[0].mime_type, "image/png");
    assert_eq!(media[1].mime_type, "image/jpeg");
}

#[test]
fn test_extract_media_from_prompt_collects_audio_blocks() {
    use agent_client_protocol::schema::v1::AudioContent;
    let blocks = vec![ContentBlock::Audio(AudioContent::new("YXVkaW8=", "audio/wav"))];
    let media = extract_media_from_prompt(&blocks);
    assert_eq!(media.len(), 1);
    assert_eq!(media[0].data, "YXVkaW8=");
    assert_eq!(media[0].mime_type, "audio/wav");
}
