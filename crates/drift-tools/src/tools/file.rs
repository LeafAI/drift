//! File system tools for the Drift AI agent.

use crate::{Tool, ToolError};
use grep_regex::RegexMatcher;
use grep_searcher::sinks::UTF8;
use grep_searcher::Searcher;
use ignore::WalkBuilder;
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

/// Searches for lines matching a regex pattern in a file.
pub struct FileSearchTool;

const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;

impl Tool for FileSearchTool {
    fn name(&self) -> &str {
        "file/search"
    }

    fn description(&self) -> &str {
        "Searches for lines matching a regular expression pattern in a file."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to search"
                },
                "pattern": {
                    "type": "string",
                    "description": "Regular expression pattern to search for"
                }
            },
            "required": ["path", "pattern"],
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

        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'pattern' field".into()))?;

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

        let metadata = std::fs::metadata(path).map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to get metadata for {}: {}",
                path.display(),
                e
            ))
        })?;

        if metadata.len() > MAX_FILE_SIZE {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "file too large: {} ({} bytes, max {} bytes)",
                path.display(),
                metadata.len(),
                MAX_FILE_SIZE
            ))));
        }

        let matcher = RegexMatcher::new(pattern)?;
        let mut matches: Vec<serde_json::Value> = Vec::new();

        Searcher::new()
            .search_path(
                &matcher,
                path,
                UTF8(|lnum, line| {
                    matches.push(serde_json::json!({
                        "line_number": lnum,
                        "content": line.trim_end()
                    }));
                    Ok(true)
                }),
            )
            .map_err(|e| {
                ToolError::ExecutionError(format!(
                    "failed to search {}: {}",
                    path.display(),
                    e
                ))
            })?;

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "pattern": pattern,
            "matches": matches,
            "count": matches.len()
        }))
    }
}

/// Gets metadata information about a file.
pub struct FileInfoTool;

impl Tool for FileInfoTool {
    fn name(&self) -> &str {
        "file/info"
    }

    fn description(&self) -> &str {
        "Gets metadata information about a file or directory."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file or directory"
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

        let metadata = path.metadata().map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to get metadata for {}: {}",
                path.display(),
                e
            ))
        })?;

        let modified = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "size": metadata.len(),
            "modified": modified,
            "is_directory": metadata.is_dir(),
            "is_file": metadata.is_file(),
            "is_symlink": metadata.file_type().is_symlink()
        }))
    }
}

/// Recursively searches for lines matching a regex pattern in multiple files.
pub struct FileGrepTool;

impl Tool for FileGrepTool {
    fn name(&self) -> &str {
        "file/grep"
    }

    fn description(&self) -> &str {
        "Recursively searches for lines matching a regular expression pattern in multiple files or directories. Respects .gitignore rules."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the directory or file to search"
                },
                "pattern": {
                    "type": "string",
                    "description": "Regular expression pattern to search for"
                }
            },
            "required": ["path", "pattern"],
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

        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'pattern' field".into()))?;

        let path = Path::new(path);
        if !path.exists() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "path not found: {}",
                path.display()
            ))));
        }

        let matcher = RegexMatcher::new(pattern)?;
        let mut all_matches: Vec<serde_json::Value> = Vec::new();

        let walker = WalkBuilder::new(path)
            .standard_filters(true)
            .git_global(true)
            .git_ignore(true)
            .git_exclude(true)
            .hidden(true)
            .parents(true)
            .build();

        for entry in walker {
            let entry = entry.map_err(|e| {
                ToolError::ExecutionError(format!("failed to walk directory: {}", e))
            })?;

            if entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                let file_path = entry.path();
                let mut file_matches: Vec<serde_json::Value> = Vec::new();

                let search_result = Searcher::new().search_path(
                    &matcher,
                    file_path,
                    UTF8(|lnum, line| {
                        file_matches.push(serde_json::json!({
                            "line_number": lnum,
                            "content": line.trim_end()
                        }));
                        Ok(true)
                    }),
                );

                if search_result.is_err() {
                    continue;
                }

                if !file_matches.is_empty() {
                    all_matches.push(serde_json::json!({
                        "file": file_path.display().to_string(),
                        "matches": file_matches,
                        "count": file_matches.len()
                    }));
                }
            }
        }

        let total_count: usize = all_matches
            .iter()
            .map(|m| m["count"].as_u64().unwrap_or(0) as usize)
            .sum();

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "pattern": pattern,
            "files": all_matches,
            "total_files": all_matches.len(),
            "total_matches": total_count
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::{tempdir, NamedTempFile};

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

    #[test]
    fn test_file_search_tool_name() {
        assert_eq!(FileSearchTool.name(), "file/search");
    }

    #[test]
    fn test_file_search_success() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "first line").unwrap();
        writeln!(tmp, "second line with hello").unwrap();
        writeln!(tmp, "third line").unwrap();
        writeln!(tmp, "fourth line hello world").unwrap();

        let input =
            serde_json::json!({"path": tmp.path().to_str().unwrap(), "pattern": "hello"});
        let result = FileSearchTool.execute(&input).unwrap();

        assert_eq!(result["count"].as_u64().unwrap(), 2);
        assert_eq!(result["matches"].as_array().unwrap().len(), 2);
        assert_eq!(result["matches"][0]["line_number"].as_u64().unwrap(), 2);
        assert_eq!(
            result["matches"][0]["content"].as_str().unwrap(),
            "second line with hello"
        );
    }

    #[test]
    fn test_file_search_no_matches() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "first line").unwrap();
        writeln!(tmp, "second line").unwrap();

        let input = serde_json::json!({"path": tmp.path().to_str().unwrap(), "pattern": "notfound"});
        let result = FileSearchTool.execute(&input).unwrap();

        assert_eq!(result["count"].as_u64().unwrap(), 0);
        assert_eq!(result["matches"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_file_search_missing_path() {
        let input = serde_json::json!({"pattern": "test"});
        let result = FileSearchTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_search_missing_pattern() {
        let input = serde_json::json!({"path": "/tmp/test.txt"});
        let result = FileSearchTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_search_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/file.txt", "pattern": "test"});
        let result = FileSearchTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_search_invalid_regex() {
        let tmp = NamedTempFile::new().unwrap();
        let input =
            serde_json::json!({"path": tmp.path().to_str().unwrap(), "pattern": "[invalid-regex"});
        let result = FileSearchTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_info_tool_name() {
        assert_eq!(FileInfoTool.name(), "file/info");
    }

    #[test]
    fn test_file_info_file_success() {
        let mut tmp = NamedTempFile::new().unwrap();
        write!(tmp, "hello world").unwrap();

        let input = serde_json::json!({"path": tmp.path().to_str().unwrap()});
        let result = FileInfoTool.execute(&input).unwrap();

        assert_eq!(result["size"].as_u64().unwrap(), 11);
        assert_eq!(result["is_file"].as_bool().unwrap(), true);
        assert_eq!(result["is_directory"].as_bool().unwrap(), false);
        assert_eq!(result["is_symlink"].as_bool().unwrap(), false);
        assert!(result["modified"].is_number());
    }

    #[test]
    fn test_file_info_directory_success() {
        let dir = tempdir().unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap()});
        let result = FileInfoTool.execute(&input).unwrap();

        assert_eq!(result["is_file"].as_bool().unwrap(), false);
        assert_eq!(result["is_directory"].as_bool().unwrap(), true);
        assert_eq!(result["is_symlink"].as_bool().unwrap(), false);
    }

    #[test]
    fn test_file_info_missing_path() {
        let input = serde_json::json!({});
        let result = FileInfoTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_info_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/file/or/dir"});
        let result = FileInfoTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_grep_tool_name() {
        assert_eq!(FileGrepTool.name(), "file/grep");
    }

    #[test]
    fn test_file_grep_success_single_file() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "first line").unwrap();
        writeln!(tmp, "second line with hello").unwrap();
        writeln!(tmp, "third line").unwrap();
        writeln!(tmp, "fourth line hello world").unwrap();

        let input =
            serde_json::json!({"path": tmp.path().to_str().unwrap(), "pattern": "hello"});
        let result = FileGrepTool.execute(&input).unwrap();

        assert_eq!(result["total_matches"].as_u64().unwrap(), 2);
        assert_eq!(result["total_files"].as_u64().unwrap(), 1);
        assert_eq!(result["files"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_file_grep_success_directory() {
        let dir = tempdir().unwrap();
        let file1 = dir.path().join("file1.txt");
        let file2 = dir.path().join("file2.txt");
        let subdir = dir.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        let file3 = subdir.join("file3.txt");

        std::fs::write(&file1, "hello world\nfoo bar\n").unwrap();
        std::fs::write(&file2, "no match here\n").unwrap();
        std::fs::write(&file3, "hello again\nhello twice\n").unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap(), "pattern": "hello"});
        let result = FileGrepTool.execute(&input).unwrap();

        assert_eq!(result["total_matches"].as_u64().unwrap(), 3);
        assert_eq!(result["total_files"].as_u64().unwrap(), 2);
    }

    #[test]
    fn test_file_grep_no_matches() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("test.txt");
        std::fs::write(&file, "first line\nsecond line\n").unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap(), "pattern": "notfound"});
        let result = FileGrepTool.execute(&input).unwrap();

        assert_eq!(result["total_matches"].as_u64().unwrap(), 0);
        assert_eq!(result["total_files"].as_u64().unwrap(), 0);
    }

    #[test]
    fn test_file_grep_invalid_regex() {
        let dir = tempdir().unwrap();
        let input =
            serde_json::json!({"path": dir.path().to_str().unwrap(), "pattern": "[invalid-regex"});
        let result = FileGrepTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_grep_path_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/path", "pattern": "test"});
        let result = FileGrepTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_grep_empty_directory() {
        let dir = tempdir().unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap(), "pattern": "test"});
        let result = FileGrepTool.execute(&input).unwrap();

        assert_eq!(result["total_matches"].as_u64().unwrap(), 0);
        assert_eq!(result["total_files"].as_u64().unwrap(), 0);
    }

    #[test]
    fn test_file_grep_missing_path() {
        let input = serde_json::json!({"pattern": "test"});
        let result = FileGrepTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_grep_missing_pattern() {
        let dir = tempdir().unwrap();
        let input = serde_json::json!({"path": dir.path().to_str().unwrap()});
        let result = FileGrepTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_grep_respects_gitignore() {
        let dir = tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir(&git_dir).unwrap();

        let gitignore = dir.path().join(".gitignore");
        std::fs::write(&gitignore, "ignored.txt\n").unwrap();

        let included = dir.path().join("included.txt");
        let ignored = dir.path().join("ignored.txt");
        std::fs::write(&included, "hello from included\n").unwrap();
        std::fs::write(&ignored, "hello from ignored\n").unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap(), "pattern": "hello"});
        let result = FileGrepTool.execute(&input).unwrap();

        assert_eq!(result["total_files"].as_u64().unwrap(), 1);
        assert_eq!(result["total_matches"].as_u64().unwrap(), 1);
    }
}
