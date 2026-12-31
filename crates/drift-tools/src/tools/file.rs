//! File system tools for the Drift AI agent.

use crate::{
    ChangeReport, Tool, ToolError, fs_read_perm, fs_write_perm, normalize_path_lexically,
    pre_image, resolve_path,
};
use drift_core::SessionContext;
use drift_core::permissions::{Permission, PermissionSet};
use grep_regex::RegexMatcher;
use grep_searcher::Searcher;
use grep_searcher::sinks::UTF8;
use ignore::WalkBuilder;
use std::path::Path;

/// Returns true when an active policy explicitly denies reading `path`.
///
/// Consults only the deny list, so allow-only and no-policy configurations
/// never skip anything — recursive tools stay backward compatible while still
/// honoring explicit sub-path denies discovered during the walk.
fn path_denied(permissions: Option<&PermissionSet>, path: &Path) -> bool {
    permissions.is_some_and(|p| {
        p.is_denied(&Permission::FsRead(normalize_path_lexically(&path.to_string_lossy())))
    })
}

/// Reads a line range of a file. Both `start_line` and `end_line` are required
/// (1-based, inclusive) to prevent accidental full-file reads.
pub struct FileReadTool;

impl Tool for FileReadTool {
    fn name(&self) -> &str {
        "file_read"
    }

    fn description(&self) -> &str {
        "Reads a line range of a file. Both `start_line` and `end_line` (1-based, inclusive) are required to prevent context pollution."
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
                    "description": "Path to the file to read"
                },
                "start_line": {
                    "type": "integer",
                    "description": "Start line (1-based, inclusive). Can be shifted for reading large files across multiple calls to reduce context usage."
                },
                "end_line": {
                    "type": "integer",
                    "description": "End line (1-based, inclusive). Can be a large number to read enough content at once."
                }
            },
            "required": ["path", "start_line", "end_line"],
            "additionalProperties": false
        })).unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'path' field".into()))?;

        let start_line = input["start_line"]
            .as_u64()
            .ok_or_else(|| ToolError::InvalidInput("missing 'start_line' field".into()))?
            as usize;

        let end_line = input["end_line"]
            .as_u64()
            .ok_or_else(|| ToolError::InvalidInput("missing 'end_line' field".into()))?
            as usize;

        if start_line < 1 {
            return Err(Box::new(ToolError::InvalidInput("start_line must be >= 1".into())));
        }
        if start_line > end_line {
            return Err(Box::new(ToolError::InvalidInput("start_line must be <= end_line".into())));
        }

        let path = resolve_path(ctx, path);
        let path = path.as_path();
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

        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let start = (start_line - 1).min(total);
        let end = end_line.min(total);
        let sliced = if start < end { lines[start..end].join("\n") } else { String::new() };

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "content": sliced,
            "total_lines": total,
            "start_line": start_line,
            "end_line": end_line
        }))
    }
}

/// Writes content to a file at the given path.
pub struct FileWriteTool;

impl FileWriteTool {
    /// The one implementation behind both `execute` and
    /// `execute_reporting_change`, so they cannot drift apart. `capture`
    /// says whether the caller wants the change reported; the previous
    /// content is only read when it does, so the plain `execute` path does
    /// exactly the I/O it always did.
    fn run(
        input: &serde_json::Value,
        ctx: &SessionContext,
        capture: bool,
    ) -> Result<(serde_json::Value, Option<ChangeReport>), Box<dyn std::error::Error + Send + Sync>>
    {
        let path = input["path"].as_str().map(|p| resolve_path(ctx, p));
        let run = || Self::run_alone(input, ctx, capture);
        match path {
            Some(path) => crate::file_lock::exclusively(&path, run),
            None => run(),
        }
    }

    fn run_alone(
        input: &serde_json::Value,
        ctx: &SessionContext,
        capture: bool,
    ) -> Result<(serde_json::Value, Option<ChangeReport>), Box<dyn std::error::Error + Send + Sync>>
    {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'path' field".into()))?;

        let content = input["content"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'content' field".into()))?;

        let path = resolve_path(ctx, path);
        let path = path.as_path();
        // An unreadable or non-UTF-8 previous version means there is nothing
        // trustworthy to compare against; the write itself is unaffected and
        // simply reports no change.
        let before = capture.then(|| pre_image(path));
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

        let change = before.and_then(|pre| pre.report_replacement(path, content));
        Ok((
            serde_json::json!({
                "path": path.display().to_string(),
                "bytes_written": content.len()
            }),
            change,
        ))
    }
}

impl Tool for FileWriteTool {
    fn name(&self) -> &str {
        "file_write"
    }

    fn description(&self) -> &str {
        "Writes content to a file. Creates parent directories if needed."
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
                    "description": "Path to the file to write"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file"
                }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        FileWriteTool::run(input, ctx, false).map(|(value, _)| value)
    }

    fn execute_reporting_change(
        &self,
        input: &serde_json::Value,
        _permissions: Option<&PermissionSet>,
        ctx: &SessionContext,
        _progress: Option<crate::ProgressSink<'_>>,
    ) -> Result<(serde_json::Value, Option<ChangeReport>), Box<dyn std::error::Error + Send + Sync>>
    {
        FileWriteTool::run(input, ctx, true)
    }
}

/// Searches for lines matching a regex pattern in a file.
pub struct FileSearchTool;

const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;

impl Tool for FileSearchTool {
    fn name(&self) -> &str {
        "file_search"
    }

    fn description(&self) -> &str {
        "Searches for lines matching a regular expression pattern in a file."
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
                    "description": "Path to the file to search"
                },
                "pattern": {
                    "type": "string",
                    "description": "Regular expression pattern to search for"
                }
            },
            "required": ["path", "pattern"],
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

        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'pattern' field".into()))?;

        let path = resolve_path(ctx, path);
        let path = path.as_path();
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
                ToolError::ExecutionError(format!("failed to search {}: {}", path.display(), e))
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
        "file_info"
    }

    fn description(&self) -> &str {
        "Gets metadata information about a file or directory."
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
                    "description": "Path to the file or directory"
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
        "file_grep"
    }

    fn description(&self) -> &str {
        "Recursively searches for lines matching a regular expression pattern in multiple files or directories. Respects .gitignore rules."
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
                    "description": "Path to the directory or file to search"
                },
                "pattern": {
                    "type": "string",
                    "description": "Regular expression pattern to search for"
                }
            },
            "required": ["path", "pattern"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.execute_with_permissions(input, None, ctx)
    }

    fn execute_with_permissions(
        &self,
        input: &serde_json::Value,
        permissions: Option<&PermissionSet>,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'path' field".into()))?;

        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'pattern' field".into()))?;

        let path = resolve_path(ctx, path);
        let path = path.as_path();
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

                if path_denied(permissions, file_path) {
                    continue;
                }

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

        let total_count: usize =
            all_matches.iter().map(|m| m["count"].as_u64().unwrap_or(0) as usize).sum();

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
    use crate::expand_tilde;
    use std::io::Write;
    use tempfile::{NamedTempFile, tempdir};

    #[test]
    fn test_file_read_tool_name() {
        assert_eq!(FileReadTool.name(), "file_read");
    }

    #[test]
    fn test_file_write_tool_name() {
        assert_eq!(FileWriteTool.name(), "file_write");
    }

    /// Builds a [`SessionContext`] with `cwd` set to `dir`, so a relative
    /// path resolves against it rather than the process's own
    /// `std::env::current_dir()`.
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
    fn test_file_read_relative_path_resolves_against_session_cwd() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello from session cwd").unwrap();
        let ctx = ctx_with_cwd(dir.path());

        let input = serde_json::json!({"path": "a.txt", "start_line": 1, "end_line": 1});
        let result = FileReadTool.execute(&input, &ctx).unwrap();

        assert_eq!(result["content"].as_str().unwrap(), "hello from session cwd");
    }

    #[test]
    fn test_file_write_relative_path_resolves_against_session_cwd() {
        let dir = tempdir().unwrap();
        let ctx = ctx_with_cwd(dir.path());

        let input = serde_json::json!({"path": "out.txt", "content": "written"});
        FileWriteTool.execute(&input, &ctx).unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("out.txt")).unwrap(),
            "written",
            "a relative path must be written under the session's own cwd, not the process cwd"
        );
    }

    #[test]
    fn test_file_read_single_line() {
        let mut tmp = NamedTempFile::new().unwrap();
        write!(tmp, "hello world").unwrap();

        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 1,
            "end_line": 1
        });
        let result = FileReadTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["content"].as_str().unwrap(), "hello world");
        assert_eq!(result["total_lines"].as_u64().unwrap(), 1);
    }

    #[test]
    fn test_file_read_with_line_range() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "line1").unwrap();
        writeln!(tmp, "line2").unwrap();
        writeln!(tmp, "line3").unwrap();
        writeln!(tmp, "line4").unwrap();
        writeln!(tmp, "line5").unwrap();

        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 2,
            "end_line": 4
        });
        let result = FileReadTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["content"].as_str().unwrap(), "line2\nline3\nline4");
        assert_eq!(result["total_lines"].as_u64().unwrap(), 5);
        assert_eq!(result["start_line"].as_u64().unwrap(), 2);
        assert_eq!(result["end_line"].as_u64().unwrap(), 4);
    }

    #[test]
    fn test_file_read_missing_start_line() {
        let tmp = NamedTempFile::new().unwrap();
        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "end_line": 1
        });
        let result = FileReadTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_read_missing_end_line() {
        let tmp = NamedTempFile::new().unwrap();
        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 1
        });
        let result = FileReadTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_read_start_line_zero_invalid() {
        let tmp = NamedTempFile::new().unwrap();
        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 0,
            "end_line": 1
        });
        let result = FileReadTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_read_start_gt_end_invalid() {
        let tmp = NamedTempFile::new().unwrap();
        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 5,
            "end_line": 3
        });
        let result = FileReadTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_read_missing_path() {
        let input = serde_json::json!({});
        let result = FileReadTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_read_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/file/path.txt"});
        let result = FileReadTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_read_not_a_file() {
        let input = serde_json::json!({"path": std::env::temp_dir().to_str().unwrap()});
        let result = FileReadTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_write_success() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("test.txt");
        let path_str = file_path.to_str().unwrap();

        let input = serde_json::json!({"path": path_str, "content": "test content"});
        let result = FileWriteTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["bytes_written"].as_u64().unwrap() > 0);
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "test content");
    }

    #[test]
    fn test_file_write_creates_parents() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("sub/dir/deep/test.txt");
        let path_str = file_path.to_str().unwrap();

        let input = serde_json::json!({"path": path_str, "content": "nested"});
        let _result = FileWriteTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(file_path.exists());
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "nested");
    }

    #[test]
    fn test_file_write_missing_content() {
        let input = serde_json::json!({"path": "/tmp/test.txt"});
        let result = FileWriteTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_search_tool_name() {
        assert_eq!(FileSearchTool.name(), "file_search");
    }

    #[test]
    fn test_file_search_success() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "first line").unwrap();
        writeln!(tmp, "second line with hello").unwrap();
        writeln!(tmp, "third line").unwrap();
        writeln!(tmp, "fourth line hello world").unwrap();

        let input = serde_json::json!({"path": tmp.path().to_str().unwrap(), "pattern": "hello"});
        let result = FileSearchTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["count"].as_u64().unwrap(), 2);
        assert_eq!(result["matches"].as_array().unwrap().len(), 2);
        assert_eq!(result["matches"][0]["line_number"].as_u64().unwrap(), 2);
        assert_eq!(result["matches"][0]["content"].as_str().unwrap(), "second line with hello");
    }

    #[test]
    fn test_file_search_no_matches() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "first line").unwrap();
        writeln!(tmp, "second line").unwrap();

        let input =
            serde_json::json!({"path": tmp.path().to_str().unwrap(), "pattern": "notfound"});
        let result = FileSearchTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["count"].as_u64().unwrap(), 0);
        assert_eq!(result["matches"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_file_search_missing_path() {
        let input = serde_json::json!({"pattern": "test"});
        let result = FileSearchTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_search_missing_pattern() {
        let input = serde_json::json!({"path": "/tmp/test.txt"});
        let result = FileSearchTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_search_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/file.txt", "pattern": "test"});
        let result = FileSearchTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_search_invalid_regex() {
        let tmp = NamedTempFile::new().unwrap();
        let input =
            serde_json::json!({"path": tmp.path().to_str().unwrap(), "pattern": "[invalid-regex"});
        let result = FileSearchTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_info_tool_name() {
        assert_eq!(FileInfoTool.name(), "file_info");
    }

    #[test]
    fn test_file_info_file_success() {
        let mut tmp = NamedTempFile::new().unwrap();
        write!(tmp, "hello world").unwrap();

        let input = serde_json::json!({"path": tmp.path().to_str().unwrap()});
        let result = FileInfoTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["size"].as_u64().unwrap(), 11);
        assert!(result["is_file"].as_bool().unwrap());
        assert!(!result["is_directory"].as_bool().unwrap());
        assert!(!result["is_symlink"].as_bool().unwrap());
        assert!(result["modified"].is_number());
    }

    #[test]
    fn test_file_info_directory_success() {
        let dir = tempdir().unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap()});
        let result = FileInfoTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(!result["is_file"].as_bool().unwrap());
        assert!(result["is_directory"].as_bool().unwrap());
        assert!(!result["is_symlink"].as_bool().unwrap());
    }

    #[test]
    fn test_file_info_missing_path() {
        let input = serde_json::json!({});
        let result = FileInfoTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_info_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/file/or/dir"});
        let result = FileInfoTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_grep_tool_name() {
        assert_eq!(FileGrepTool.name(), "file_grep");
    }

    #[test]
    fn test_file_grep_success_single_file() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "first line").unwrap();
        writeln!(tmp, "second line with hello").unwrap();
        writeln!(tmp, "third line").unwrap();
        writeln!(tmp, "fourth line hello world").unwrap();

        let input = serde_json::json!({"path": tmp.path().to_str().unwrap(), "pattern": "hello"});
        let result = FileGrepTool.execute(&input, &SessionContext::test()).unwrap();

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
        let result = FileGrepTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["total_matches"].as_u64().unwrap(), 3);
        assert_eq!(result["total_files"].as_u64().unwrap(), 2);
    }

    #[test]
    fn test_file_grep_skips_explicitly_denied_subpath() {
        let dir = tempdir().unwrap();
        let file1 = dir.path().join("file1.txt");
        let subdir = dir.path().join("secret");
        std::fs::create_dir(&subdir).unwrap();
        let file2 = subdir.join("file2.txt");

        std::fs::write(&file1, "hello world\n").unwrap();
        std::fs::write(&file2, "hello secret\n").unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap(), "pattern": "hello"});

        // No policy: both files match (backward-compatible baseline).
        let baseline = FileGrepTool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(baseline["total_files"].as_u64().unwrap(), 2);

        // Allow-only policy: never denies, so the walk is unchanged.
        let allow_only = PermissionSet::from_allowed_patterns([format!(
            "fs:read:{}*",
            normalize_path_lexically(&dir.path().to_string_lossy())
        )]);
        let allow_only_result = FileGrepTool
            .execute_with_permissions(&input, Some(&allow_only), &SessionContext::test())
            .unwrap();
        assert_eq!(allow_only_result["total_files"].as_u64().unwrap(), 2);

        // Explicit sub-path deny: the secret/ file is subtracted from results.
        let mut denied = allow_only.clone();
        denied.deny(format!("fs:read:{}*", normalize_path_lexically(&subdir.to_string_lossy())));
        let denied_result = FileGrepTool
            .execute_with_permissions(&input, Some(&denied), &SessionContext::test())
            .unwrap();
        assert_eq!(denied_result["total_files"].as_u64().unwrap(), 1);
        let only_file = denied_result["files"][0]["file"].as_str().unwrap();
        assert!(only_file.contains("file1.txt"));
        assert!(!only_file.contains("secret"));
    }

    #[test]
    fn test_file_grep_no_matches() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("test.txt");
        std::fs::write(&file, "first line\nsecond line\n").unwrap();

        let input =
            serde_json::json!({"path": dir.path().to_str().unwrap(), "pattern": "notfound"});
        let result = FileGrepTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["total_matches"].as_u64().unwrap(), 0);
        assert_eq!(result["total_files"].as_u64().unwrap(), 0);
    }

    #[test]
    fn test_file_grep_invalid_regex() {
        let dir = tempdir().unwrap();
        let input =
            serde_json::json!({"path": dir.path().to_str().unwrap(), "pattern": "[invalid-regex"});
        let result = FileGrepTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_grep_path_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/path", "pattern": "test"});
        let result = FileGrepTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_grep_empty_directory() {
        let dir = tempdir().unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap(), "pattern": "test"});
        let result = FileGrepTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["total_matches"].as_u64().unwrap(), 0);
        assert_eq!(result["total_files"].as_u64().unwrap(), 0);
    }

    #[test]
    fn test_file_grep_missing_path() {
        let input = serde_json::json!({"pattern": "test"});
        let result = FileGrepTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_grep_missing_pattern() {
        let dir = tempdir().unwrap();
        let input = serde_json::json!({"path": dir.path().to_str().unwrap()});
        let result = FileGrepTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_expand_tilde() {
        let home = dirs::home_dir().unwrap();
        let home_str = home.to_string_lossy().to_string();

        assert_eq!(expand_tilde("~/foo/bar.txt"), format!("{}/foo/bar.txt", home_str));
        assert_eq!(expand_tilde("~"), home_str);
        assert_eq!(expand_tilde("/absolute/path"), "/absolute/path");
        assert_eq!(expand_tilde("relative/path"), "relative/path");
        assert_eq!(expand_tilde("~otheruser/file"), "~otheruser/file"); // only expand plain ~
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
        let result = FileGrepTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["total_files"].as_u64().unwrap(), 1);
        assert_eq!(result["total_matches"].as_u64().unwrap(), 1);
    }
}
