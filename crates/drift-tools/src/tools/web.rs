//! Web fetch tool for the Drift AI agent.

use crate::{Tool, ToolError};

/// Fetches content from a URL via HTTP GET.
pub struct WebFetchTool;

impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web/fetch"
    }

    fn description(&self) -> &str {
        "Fetches content from a URL via HTTP GET."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "URL to fetch content from"
                }
            },
            "required": ["url"],
            "additionalProperties": false
        })).unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let url = input["url"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'url' field".into()))?;

        if url.is_empty() {
            return Err(Box::new(ToolError::InvalidInput(
                "url must not be empty".into(),
            )));
        }

        let response = ureq::get(url).call().map_err(|e| {
            ToolError::ExecutionError(format!("HTTP request failed: {}", e))
        })?;

        let status = response.status();
        let body = response.into_string().map_err(|e| {
            ToolError::ExecutionError(format!("failed to read response body: {}", e))
        })?;

        Ok(serde_json::json!({
            "url": url,
            "status": status,
            "body": body
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_web_fetch_name() {
        assert_eq!(WebFetchTool.name(), "web/fetch");
    }

    #[test]
    fn test_web_fetch_missing_url() {
        let input = serde_json::json!({});
        let result = WebFetchTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_web_fetch_empty_url() {
        let input = serde_json::json!({"url": ""});
        let result = WebFetchTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_web_fetch_invalid_url() {
        let input = serde_json::json!({"url": "not-a-valid-url"});
        let result = WebFetchTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_web_fetch_https_url() {
        let input = serde_json::json!({"url": "https://httpbin.org/get"});
        let result = WebFetchTool.execute(&input);

        match result {
            Ok(val) => {
                assert_eq!(val["status"].as_u64().unwrap(), 200);
                assert!(!val["body"].as_str().unwrap().is_empty());
            }
            Err(_e) => {
                // Network not available in CI / offline — skip
            }
        }
    }
}
