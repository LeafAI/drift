//! Directory tools for the Drift AI agent.

use crate::{Tool, ToolError, fs_read_perm, fs_write_perm, resolve_path};
use drift_core::SessionContext;
use drift_core::permissions::Permission;

/// Creates a directory (and parent directories if needed) at the given path.
pub struct DirectoryCreateTool;

impl Tool for DirectoryCreateTool {
    fn name(&self) -> &str {
        "directory_create"
    }

    fn description(&self) -> &str {
        "Creates a directory at the specified path. Creates parent directories if they don't exist (mkdir -p behavior)."
    }

    fn required_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Vec<Permission> {
        fs_write_perm(input, "path", ctx)
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the directory to create"
                }
            },
            "required": ["path"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'path' field".into()))?;

        let path = resolve_path(ctx, path);
        let path = path.as_path();

        if path.exists() {
            if path.is_dir() {
                return Ok(serde_json::json!({
                    "path": path.display().to_string(),
                    "created": false,
                    "already_exists": true,
                    "is_directory": true
                }));
            } else {
                return Err(Box::new(ToolError::ExecutionError(format!(
                    "path exists but is not a directory: {}",
                    path.display()
                ))));
            }
        }

        std::fs::create_dir_all(path).map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to create directory {}: {}",
                path.display(),
                e
            ))
        })?;

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "created": true,
            "already_exists": false,
            "is_directory": true
        }))
    }
}

/// Lists the contents of a directory at the given path.
pub struct DirectoryListTool;

impl Tool for DirectoryListTool {
    fn name(&self) -> &str {
        "directory_list"
    }

    fn description(&self) -> &str {
        "Lists the contents of a directory, returning file and subdirectory names."
    }

    fn required_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Vec<Permission> {
        fs_read_perm(input, "path", ctx)
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the directory to list"
                }
            },
            "required": ["path"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'path' field".into()))?;

        let path = resolve_path(ctx, path);
        let path = path.as_path();
        if !path.exists() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "directory not found: {}",
                path.display()
            ))));
        }
        if !path.is_dir() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "not a directory: {}",
                path.display()
            ))));
        }

        let entries = std::fs::read_dir(path).map_err(|e| {
            ToolError::ExecutionError(format!("failed to read directory {}: {}", path.display(), e))
        })?;

        let mut files = Vec::new();
        let mut directories = Vec::new();

        for entry in entries {
            let entry = entry.map_err(|e| {
                ToolError::ExecutionError(format!(
                    "failed to read entry in {}: {}",
                    path.display(),
                    e
                ))
            })?;
            let file_name = entry.file_name().to_string_lossy().to_string();
            let file_type = entry.file_type().map_err(|e| {
                ToolError::ExecutionError(format!(
                    "failed to get file type for {}: {}",
                    file_name, e
                ))
            })?;

            if file_type.is_dir() {
                directories.push(file_name);
            } else {
                files.push(file_name);
            }
        }

        files.sort();
        directories.sort();

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "files": files,
            "directories": directories
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::{NamedTempFile, tempdir};

    #[test]
    fn test_directory_create_tool_name() {
        assert_eq!(DirectoryCreateTool.name(), "directory_create");
    }

    #[test]
    fn test_directory_create_new_directory() {
        let dir = tempdir().unwrap();
        let new_dir_path = dir.path().join("new_directory");

        let input = serde_json::json!({"path": new_dir_path.to_str().unwrap()});
        let result = DirectoryCreateTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["created"].as_bool().unwrap());
        assert!(!result["already_exists"].as_bool().unwrap());
        assert!(result["is_directory"].as_bool().unwrap());
        assert!(new_dir_path.exists());
        assert!(new_dir_path.is_dir());
    }

    #[test]
    fn test_directory_create_nested_directories() {
        let dir = tempdir().unwrap();
        let nested_dir_path = dir.path().join("level1/level2/level3");

        let input = serde_json::json!({"path": nested_dir_path.to_str().unwrap()});
        let result = DirectoryCreateTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["created"].as_bool().unwrap());
        assert!(nested_dir_path.exists());
        assert!(nested_dir_path.is_dir());
    }

    /// Builds a [`SessionContext`] with `cwd` set to `dir`, so a relative
    /// path resolves against it rather than the process's own
    /// `std::env::current_dir()` -- the two must differ for these tests to
    /// actually prove anything.
    fn ctx_with_cwd(dir: &std::path::Path) -> SessionContext {
        SessionContext {
            session_id: drift_core::SessionId("test-session".to_string()),
            session_dir: dir.to_path_buf(),
            cwd: dir.to_path_buf(),
            session_manager: None,
            path_override: None,
        }
    }

    #[test]
    fn test_directory_create_relative_path_resolves_against_session_cwd() {
        let dir = tempdir().unwrap();
        let ctx = ctx_with_cwd(dir.path());

        let input = serde_json::json!({"path": "relative_subdir"});
        let result = DirectoryCreateTool.execute(&input, &ctx).unwrap();

        assert!(result["created"].as_bool().unwrap());
        assert!(
            dir.path().join("relative_subdir").is_dir(),
            "a relative path must be created under the session's own cwd, not the process cwd"
        );
    }

    #[test]
    fn test_directory_list_relative_path_resolves_against_session_cwd() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "content").unwrap();
        let ctx = ctx_with_cwd(dir.path());

        let input = serde_json::json!({"path": "."});
        let result = DirectoryListTool.execute(&input, &ctx).unwrap();

        let files: Vec<&str> =
            result["files"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert!(
            files.contains(&"a.txt"),
            "a relative '.' path must list the session's own cwd, not the process cwd: {result:?}"
        );
    }

    #[test]
    fn test_directory_create_already_exists() {
        let dir = tempdir().unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap()});
        let result = DirectoryCreateTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(!result["created"].as_bool().unwrap());
        assert!(result["already_exists"].as_bool().unwrap());
        assert!(result["is_directory"].as_bool().unwrap());
    }

    #[test]
    fn test_directory_create_path_is_file() {
        let tmp = NamedTempFile::new().unwrap();

        let input = serde_json::json!({"path": tmp.path().to_str().unwrap()});
        let result = DirectoryCreateTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_directory_create_missing_path() {
        let input = serde_json::json!({});
        let result = DirectoryCreateTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_directory_list_tool_name() {
        assert_eq!(DirectoryListTool.name(), "directory_list");
    }

    #[test]
    fn test_directory_list_success() {
        let dir = tempdir().unwrap();
        let dir_path = dir.path();

        fs::write(dir_path.join("file1.txt"), "content1").unwrap();
        fs::write(dir_path.join("file2.txt"), "content2").unwrap();
        fs::create_dir(dir_path.join("subdir")).unwrap();
        fs::write(dir_path.join("subdir").join("nested.txt"), "nested").unwrap();

        let input = serde_json::json!({"path": dir_path.to_str().unwrap()});
        let result = DirectoryListTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["path"].as_str().unwrap(), dir_path.to_str().unwrap());
        assert_eq!(result["files"].as_array().unwrap().len(), 2);
        assert_eq!(result["directories"].as_array().unwrap().len(), 1);
        assert!(result["files"].as_array().unwrap().contains(&serde_json::json!("file1.txt")));
        assert!(result["files"].as_array().unwrap().contains(&serde_json::json!("file2.txt")));
        assert!(result["directories"].as_array().unwrap().contains(&serde_json::json!("subdir")));
    }

    #[test]
    fn test_directory_list_empty_directory() {
        let dir = tempdir().unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap()});
        let result = DirectoryListTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["files"].as_array().unwrap().len(), 0);
        assert_eq!(result["directories"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_directory_list_missing_path() {
        let input = serde_json::json!({});
        let result = DirectoryListTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_directory_list_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/directory/path"});
        let result = DirectoryListTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_directory_list_not_a_directory() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let input = serde_json::json!({"path": tmp.path().to_str().unwrap()});
        let result = DirectoryListTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }
}
