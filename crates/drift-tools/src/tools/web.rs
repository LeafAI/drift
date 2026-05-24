//! Web tools for the Drift AI agent.

use crate::{Tool, ToolError};
use std::path::Path;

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

/// Downloads content from a URL and saves it to a local file.
pub struct WebDownloadTool;

impl Tool for WebDownloadTool {
    fn name(&self) -> &str {
        "web/download"
    }

    fn description(&self) -> &str {
        "Downloads content from a URL and saves it to a local file."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "URL to download content from"
                },
                "destination": {
                    "type": "string",
                    "description": "Local file path to save the downloaded content"
                }
            },
            "required": ["url", "destination"],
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

        let destination = input["destination"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'destination' field".into()))?;

        if url.is_empty() {
            return Err(Box::new(ToolError::InvalidInput(
                "url must not be empty".into(),
            )));
        }

        if destination.is_empty() {
            return Err(Box::new(ToolError::InvalidInput(
                "destination must not be empty".into(),
            )));
        }

        let dest_path = Path::new(destination);
        if dest_path.is_dir() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "destination path is a directory: {}",
                dest_path.display()
            ))));
        }

        if let Some(parent) = dest_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    ToolError::ExecutionError(format!(
                        "failed to create parent directories for {}: {}",
                        dest_path.display(),
                        e
                    ))
                })?;
            }
        }

        let response = ureq::get(url).call().map_err(|e| {
            ToolError::ExecutionError(format!("HTTP request failed: {}", e))
        })?;

        let status = response.status();
        if status != 200 {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "HTTP request returned non-200 status code: {}",
                status
            ))));
        }

        let mut reader = response.into_reader();
        let mut file = std::fs::File::create(dest_path).map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to create destination file {}: {}",
                dest_path.display(),
                e
            ))
        })?;

        let bytes_downloaded = std::io::copy(&mut reader, &mut file).map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to write to destination file {}: {}",
                dest_path.display(),
                e
            ))
        })?;

        Ok(serde_json::json!({
            "url": url,
            "destination": dest_path.display().to_string(),
            "status": status,
            "bytes_downloaded": bytes_downloaded,
            "downloaded": true
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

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

    #[test]
    fn test_web_download_tool_name() {
        assert_eq!(WebDownloadTool.name(), "web/download");
    }

    #[test]
    fn test_web_download_missing_url() {
        let input = serde_json::json!({"destination": "/tmp/test.txt"});
        let result = WebDownloadTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_missing_destination() {
        let input = serde_json::json!({"url": "https://example.com"});
        let result = WebDownloadTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_empty_url() {
        let input = serde_json::json!({"url": "", "destination": "/tmp/test.txt"});
        let result = WebDownloadTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_empty_destination() {
        let input = serde_json::json!({"url": "https://example.com", "destination": ""});
        let result = WebDownloadTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_invalid_url() {
        let input = serde_json::json!({
            "url": "not-a-valid-url",
            "destination": "/tmp/test.txt"
        });
        let result = WebDownloadTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_destination_is_directory() {
        let dest_dir = tempdir().unwrap();
        let input = serde_json::json!({
            "url": "https://example.com",
            "destination": dest_dir.path().to_str().unwrap()
        });
        let result = WebDownloadTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_web_download_creates_parent_dirs() {
        let dir = tempdir().unwrap();
        let dest_path = dir.path().join("nested/dir/test.txt");

        let input = serde_json::json!({
            "url": "https://httpbin.org/get",
            "destination": dest_path.to_str().unwrap()
        });
        let result = WebDownloadTool.execute(&input);

        match result {
            Ok(val) => {
                assert_eq!(val["downloaded"].as_bool().unwrap(), true);
                assert!(dest_path.exists());
            }
            Err(_e) => {
                // Network not available in CI / offline — skip
            }
        }
    }

    #[test]
    fn test_web_download_success() {
        let dir = tempdir().unwrap();
        let dest_path = dir.path().join("test_download.txt");

        let input = serde_json::json!({
            "url": "https://httpbin.org/get",
            "destination": dest_path.to_str().unwrap()
        });
        let result = WebDownloadTool.execute(&input);

        match result {
            Ok(val) => {
                assert_eq!(val["downloaded"].as_bool().unwrap(), true);
                assert_eq!(val["status"].as_u64().unwrap(), 200);
                assert!(dest_path.exists());
                assert!(val["bytes_downloaded"].as_u64().unwrap() > 0);
            }
            Err(_e) => {
                // Network not available in CI / offline — skip
            }
        }
    }
}
