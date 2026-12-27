use super::*;

// ========================================================================
// Tool Registry Filtering Tests
// ========================================================================

#[tokio::test]
async fn test_tool_filtering_with_filter_list() {
    struct FilteredTool1;
    impl DriftTool for FilteredTool1 {
        fn name(&self) -> &str {
            "filtered_tool1"
        }
        fn description(&self) -> &str {
            "First filtered tool"
        }
        fn execute(
            &self,
            input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({ "tool": "tool1", "input": input }))
        }
    }

    struct FilteredTool2;
    impl DriftTool for FilteredTool2 {
        fn name(&self) -> &str {
            "filtered_tool2"
        }
        fn description(&self) -> &str {
            "Second filtered tool"
        }
        fn execute(
            &self,
            input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({ "tool": "tool2", "input": input }))
        }
    }

    struct ExcludedTool;
    impl DriftTool for ExcludedTool {
        fn name(&self) -> &str {
            "excluded_tool"
        }
        fn description(&self) -> &str {
            "Excluded tool"
        }
        fn execute(
            &self,
            input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({ "tool": "excluded", "input": input }))
        }
    }

    let mut registry = ToolRegistry::new();
    registry.register("filtered_tool1", FilteredTool1);
    registry.register("filtered_tool2", FilteredTool2);
    registry.register("excluded_tool", ExcludedTool);
    let registry = Arc::new(registry);

    let filter: Vec<String> = vec!["filtered_tool1".to_string(), "filtered_tool2".to_string()];
    let tool_list = drift_provider::create_filtered_tool_list_from_registry(
        &registry,
        Some(filter.as_slice()),
        SessionContext::test(),
        false,
    );
    let tools = tool_list.tools.lock().unwrap();

    assert_eq!(tools.len(), 2);
    let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert!(tool_names.contains(&"filtered_tool1"));
    assert!(tool_names.contains(&"filtered_tool2"));
    assert!(!tool_names.contains(&"excluded_tool"));
}

#[tokio::test]
async fn test_tool_filtering_no_filter_returns_all() {
    let mut registry = ToolRegistry::new();
    registry.register("tool_a", MockTool);
    let registry = Arc::new(registry);

    let tool_list = create_tool_list_from_registry(&registry, SessionContext::test(), false);
    let tools = tool_list.tools.lock().unwrap();
    assert_eq!(tools.len(), 1);
}
