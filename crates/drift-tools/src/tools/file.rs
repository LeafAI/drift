//! File system tools for the Drift AI agent.

use crate::{Tool, ToolError};
use std::path::Path;

/// Reads the contents of a file at the given path.
pub struct FileReadTool;

impl Tool for FileReadTool {
    fn name(&self) -> &str {
        "file/read"
    }

    fn description(&self) -> &str {
        "Reads the contents of a file at the given path."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to read"
                }
            },
            "required": ["path"],
            "additionalProperties": false
        })).unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'path' field".into()))?;

        let path = Path::new(path);
        if !path.exists() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "file not found: {}",
                path.display()
            ))));
        }
        if !path.is_file() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "not a file: {}",
                path.display()
            ))));
        }

        let content = std::fs::read_to_string(path).map_err(|e| {
            ToolError::ExecutionError(format!("failed to read {}: {}", path.display(), e))
        })?;

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "content": content
        }))
    }
}

/// Writes content to a file at the given path.
pub struct FileWriteTool;

impl Tool for FileWriteTool {
    fn name(&self) -> &str {
        "file/write"
    }

    fn description(&self) -> &str {
        "Writes content to a file. Creates parent directories if needed."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to write"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file"
                }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })).unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'path' field".into()))?;

        let content = input["content"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'content' field".into()))?;

        let path = Path::new(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ToolError::ExecutionError(format!(
                    "failed to create parent directories for {}: {}",
                    path.display(),
                    e
                ))
            })?;
        }

        std::fs::write(path, content).map_err(|e| {
            ToolError::ExecutionError(format!("failed to write {}: {}", path.display(), e))
        })?;

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "bytes_written": content.len()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;
    use std::io::Write;

    #[test]
    fn test_file_read_tool_name() {
        assert_eq!(FileReadTool.name(), "file/read");
    }

    #[test]
    fn test_file_write_tool_name() {
        assert_eq!(FileWriteTool.name(), "file/write");
    }

    #[test]
    fn test_file_read_success() {
        let mut tmp = NamedTempFile::new().unwrap();
        write!(tmp, "hello world").unwrap();

        let input = serde_json::json!({"path": tmp.path().to_str().unwrap()});
        let result = FileReadTool.execute(&input).unwrap();

        assert_eq!(result["content"].as_str().unwrap(), "hello world");
    }

    #[test]
    fn test_file_read_missing_path() {
        let input = serde_json::json!({});
        let result = FileReadTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_read_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/file/path.txt"});
        let result = FileReadTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_read_not_a_file() {
        let input = serde_json::json!({"path": std::env::temp_dir().to_str().unwrap()});
        let result = FileReadTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_write_success() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("test.txt");
        let path_str = file_path.to_str().unwrap();

        let input = serde_json::json!({"path": path_str, "content": "test content"});
        let result = FileWriteTool.execute(&input).unwrap();

        assert!(result["bytes_written"].as_u64().unwrap() > 0);
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "test content"
        );
    }

    #[test]
    fn test_file_write_creates_parents() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("sub/dir/deep/test.txt");
        let path_str = file_path.to_str().unwrap();

        let input = serde_json::json!({"path": path_str, "content": "nested"});
        let _result = FileWriteTool.execute(&input).unwrap();

        assert!(file_path.exists());
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "nested");
    }

    #[test]
    fn test_file_write_missing_content() {
        let input = serde_json::json!({"path": "/tmp/test.txt"});
        let result = FileWriteTool.execute(&input);
        assert!(result.is_err());
    }
}
