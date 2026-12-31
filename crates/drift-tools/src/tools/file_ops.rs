//! File operation tools for the Drift AI agent.

use crate::{
    ChangeReport, FileChange, Tool, ToolError, fs_read_perm, fs_write_perm,
    normalize_path_lexically, pre_image, resolve_path,
};
use drift_core::SessionContext;
use drift_core::permissions::{Permission, PermissionSet};
use glob::glob;
use std::path::Path;

/// Returns true when an active policy explicitly denies reading `path`.
///
/// Consults only the deny list, so allow-only and no-policy configurations
/// never skip anything — `file_glob` stays backward compatible while still
/// honoring explicit sub-path denies discovered during traversal.
fn path_denied(permissions: Option<&PermissionSet>, path: &Path) -> bool {
    permissions.is_some_and(|p| {
        p.is_denied(&Permission::FsRead(normalize_path_lexically(&path.to_string_lossy())))
    })
}

/// Searches for files matching a glob pattern.
pub struct FileGlobTool;

impl Tool for FileGlobTool {
    fn name(&self) -> &str {
        "file_glob"
    }

    fn description(&self) -> &str {
        "Searches for files matching a glob pattern (e.g., '**/*.rs'). `matches` holds files only; \
         directories that matched are listed in `directories`."
    }

    fn required_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Vec<Permission> {
        let dir = input.get("working_dir").and_then(|v| v.as_str()).unwrap_or(".");
        let dir = resolve_path(ctx, dir);
        let pattern = input.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
        // `execute` globs `working_dir.join(pattern)`. An absolute or `..`-bearing
        // pattern escapes working_dir (Path::join drops the base for absolute
        // patterns), so the permission must reflect the real path the glob
        // traverses — not just working_dir — or the check could be bypassed.
        let target = dir.join(pattern);
        vec![Permission::FsRead(normalize_path_lexically(&target.to_string_lossy()))]
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern to match files against (e.g., '**/*.rs')"
                },
                "working_dir": {
                    "type": "string",
                    "description": "Working directory for the glob search (defaults to current directory)"
                }
            },
            "required": ["pattern"],
            "additionalProperties": false
        })).unwrap()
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
        let pattern = input["pattern"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'pattern' field".into()))?;

        let working_dir = input["working_dir"].as_str();

        let base_path = if let Some(wd) = working_dir {
            let wd_path = resolve_path(ctx, wd);
            if !wd_path.exists() {
                return Err(Box::new(ToolError::ExecutionError(format!(
                    "working directory not found: {}",
                    wd_path.display()
                ))));
            }
            if !wd_path.is_dir() {
                return Err(Box::new(ToolError::ExecutionError(format!(
                    "working directory is not a directory: {}",
                    wd_path.display()
                ))));
            }
            wd_path
        } else {
            ctx.cwd.clone()
        };

        let full_pattern = base_path.join(pattern);
        let pattern_str = full_pattern
            .to_str()
            .ok_or_else(|| ToolError::InvalidInput("failed to convert path to string".into()))?;

        let entries = glob(pattern_str).map_err(|e| {
            ToolError::ExecutionError(format!("invalid glob pattern '{}': {}", pattern, e))
        })?;

        // Kept apart: callers read `matches` as files, and reading a directory fails.
        let mut matches = Vec::new();
        let mut directories = Vec::new();
        for entry in entries {
            match entry {
                Ok(path) => {
                    if path_denied(permissions, &path) {
                        continue;
                    }
                    let shown =
                        path.strip_prefix(&base_path).unwrap_or(&path).display().to_string();
                    if path.is_dir() {
                        directories.push(shown);
                    } else {
                        matches.push(shown);
                    }
                }
                Err(e) => {
                    return Err(Box::new(ToolError::ExecutionError(format!(
                        "glob traversal error: {}",
                        e
                    ))));
                }
            }
        }

        matches.sort();
        directories.sort();

        let mut result = serde_json::json!({
            "pattern": pattern,
            "working_dir": base_path.display().to_string(),
            "matches": matches,
            "count": matches.len()
        });
        if !directories.is_empty() {
            result["directories"] = serde_json::json!(directories);
        }
        Ok(result)
    }
}

/// Deletes a file at the given path.
pub struct FileDeleteTool;

impl Tool for FileDeleteTool {
    fn name(&self) -> &str {
        "file_delete"
    }

    fn description(&self) -> &str {
        "Deletes a file at the specified path."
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
                    "description": "Path to the file to delete"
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
        if path.is_dir() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "path is a directory, not a file: {}",
                path.display()
            ))));
        }

        std::fs::remove_file(path).map_err(|e| {
            ToolError::ExecutionError(format!("failed to delete {}: {}", path.display(), e))
        })?;

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "deleted": true
        }))
    }
}

/// Appends content to a file at the given path.
pub struct FileAppendTool;

impl FileAppendTool {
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

        if path.is_dir() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "path is a directory, not a file: {}",
                path.display()
            ))));
        }

        // Looked at just before appending. This is the one tool where the report
        // is derived (previous text + appended text) rather than read back:
        // another process appending in the instant between the look and the
        // write would make the report miss its bytes. Reading back afterwards
        // would double the I/O and still race, so the derivation is the honest
        // choice.
        let before = capture.then(|| pre_image(path));
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                ToolError::ExecutionError(format!(
                    "failed to create parent directories for {}: {}",
                    path.display(),
                    e
                ))
            })?;
        }

        use std::io::Write;
        let mut file =
            std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| {
                ToolError::ExecutionError(format!("failed to open {}: {}", path.display(), e))
            })?;

        file.write_all(content.as_bytes()).map_err(|e| {
            ToolError::ExecutionError(format!("failed to append to {}: {}", path.display(), e))
        })?;

        let change = before.and_then(|pre| pre.report_append(path, content));
        Ok((
            serde_json::json!({
                "path": path.display().to_string(),
                "bytes_appended": content.len()
            }),
            change,
        ))
    }
}

impl Tool for FileAppendTool {
    fn name(&self) -> &str {
        "file_append"
    }

    fn description(&self) -> &str {
        "Appends content to a file. Creates the file if it does not exist."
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
                    "description": "Path to the file to append to"
                },
                "content": {
                    "type": "string",
                    "description": "Content to append to the file"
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
        FileAppendTool::run(input, ctx, false).map(|(value, _)| value)
    }

    fn execute_reporting_change(
        &self,
        input: &serde_json::Value,
        _permissions: Option<&PermissionSet>,
        ctx: &SessionContext,
        _progress: Option<crate::ProgressSink<'_>>,
    ) -> Result<(serde_json::Value, Option<ChangeReport>), Box<dyn std::error::Error + Send + Sync>>
    {
        FileAppendTool::run(input, ctx, true)
    }
}

/// Copies a file from source to destination.
pub struct FileCopyTool;

impl Tool for FileCopyTool {
    fn name(&self) -> &str {
        "file_copy"
    }

    fn description(&self) -> &str {
        "Copies a file from source to destination. Overwrites if destination exists."
    }

    fn required_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Vec<Permission> {
        let mut perms = fs_read_perm(input, "source", ctx);
        perms.extend(fs_write_perm(input, "destination", ctx));
        perms
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": "Source file path to copy from"
                },
                "destination": {
                    "type": "string",
                    "description": "Destination file path to copy to"
                }
            },
            "required": ["source", "destination"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let source = input["source"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'source' field".into()))?;

        let destination = input["destination"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'destination' field".into()))?;

        let source = resolve_path(ctx, source);
        let source_path = source.as_path();
        if !source_path.exists() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "source file not found: {}",
                source_path.display()
            ))));
        }
        if !source_path.is_file() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "source path is a directory, not a file: {}",
                source_path.display()
            ))));
        }

        let destination = resolve_path(ctx, destination);
        let dest_path = destination.as_path();
        if dest_path.is_dir() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "destination path is a directory: {}",
                dest_path.display()
            ))));
        }

        if let Some(parent) = dest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                ToolError::ExecutionError(format!(
                    "failed to create parent directories for {}: {}",
                    dest_path.display(),
                    e
                ))
            })?;
        }

        let bytes_copied = std::fs::copy(source_path, dest_path).map_err(|e| {
            ToolError::ExecutionError(format!(
                "failed to copy {} to {}: {}",
                source_path.display(),
                dest_path.display(),
                e
            ))
        })?;

        Ok(serde_json::json!({
            "source": source_path.display().to_string(),
            "destination": dest_path.display().to_string(),
            "bytes_copied": bytes_copied,
            "copied": true
        }))
    }
}

/// Moves a file from source to destination.
pub struct FileMoveTool;

impl Tool for FileMoveTool {
    fn name(&self) -> &str {
        "file_move"
    }

    fn required_permissions(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Vec<Permission> {
        // A move reads and removes the source, then writes the destination.
        let mut perms = fs_read_perm(input, "source", ctx);
        perms.extend(fs_write_perm(input, "source", ctx));
        perms.extend(fs_write_perm(input, "destination", ctx));
        perms
    }

    fn description(&self) -> &str {
        "Moves/renames a file from source to destination. Overwrites if destination exists."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": "Source file path to move from"
                },
                "destination": {
                    "type": "string",
                    "description": "Destination file path to move to"
                }
            },
            "required": ["source", "destination"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let source = input["source"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'source' field".into()))?;

        let destination = input["destination"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'destination' field".into()))?;

        let source = resolve_path(ctx, source);
        let source_path = source.as_path();
        if !source_path.exists() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "source file not found: {}",
                source_path.display()
            ))));
        }
        if !source_path.is_file() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "source path is a directory, not a file: {}",
                source_path.display()
            ))));
        }

        let destination = resolve_path(ctx, destination);
        let dest_path = destination.as_path();
        if dest_path.is_dir() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "destination path is a directory: {}",
                dest_path.display()
            ))));
        }

        if let Some(parent) = dest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| {
                ToolError::ExecutionError(format!(
                    "failed to create parent directories for {}: {}",
                    dest_path.display(),
                    e
                ))
            })?;
        }

        match std::fs::rename(source_path, dest_path) {
            Ok(_) => {}
            Err(_) => {
                std::fs::copy(source_path, dest_path).map_err(|e| {
                    ToolError::ExecutionError(format!(
                        "failed to copy {} to {}: {}",
                        source_path.display(),
                        dest_path.display(),
                        e
                    ))
                })?;
                std::fs::remove_file(source_path).map_err(|e| {
                    ToolError::ExecutionError(format!(
                        "failed to remove source {} after copy: {}",
                        source_path.display(),
                        e
                    ))
                })?;
            }
        }

        Ok(serde_json::json!({
            "source": source_path.display().to_string(),
            "destination": dest_path.display().to_string(),
            "moved": true
        }))
    }
}

/// Checks if a path exists and returns type information.
pub struct FileExistsTool;

impl Tool for FileExistsTool {
    fn name(&self) -> &str {
        "file_exists"
    }

    fn description(&self) -> &str {
        "Checks if a path exists and returns whether it is a file or directory."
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
                    "description": "Path to check for existence"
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

        if path.is_empty() {
            return Err(Box::new(ToolError::InvalidInput("path cannot be an empty string".into())));
        }

        let path = resolve_path(ctx, path);
        let path = path.as_path();
        let exists = path.exists();
        let is_file = path.is_file();
        let is_dir = path.is_dir();

        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "exists": exists,
            "is_file": is_file,
            "is_dir": is_dir
        }))
    }
}

/// Edits a file by replacing a range of lines with new content.
pub struct FileEditTool;

impl FileEditTool {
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

        let path = resolve_path(ctx, path);
        let path = path.as_path();

        // ── Pattern-based mode ──────────────────────────────────────
        let old_string = input["old_string"].as_str();

        if let Some(old) = old_string {
            let new = input["new_string"].as_str().unwrap_or("");
            let replace_all = input["replace_all"].as_bool().unwrap_or(false);

            if !path.exists() {
                return Err(Box::new(ToolError::ExecutionError(format!(
                    "file not found: {}",
                    path.display()
                ))));
            }
            if path.is_dir() {
                return Err(Box::new(ToolError::ExecutionError(format!(
                    "path is a directory: {}",
                    path.display()
                ))));
            }

            let file_content = std::fs::read_to_string(path).map_err(|e| {
                ToolError::ExecutionError(format!("failed to read {}: {}", path.display(), e))
            })?;

            // Exact first; then the two whitespace-only relaxations a model's
            // quote most often needs (see `edit_match`). The reply names the
            // mode so the model knows its quote was not verbatim.
            //
            // `file_read` shows lines without their terminators, so a quote from
            // a CRLF file arrives with LF. Both strings take on the file's own
            // line ending first, or the edit would leave the file with a mix.
            let (crlf_old, crlf_new);
            let (old, new) = match super::edit_match::line_ending(&file_content) {
                "\r\n" => {
                    crlf_old = super::edit_match::with_line_ending(old, "\r\n");
                    crlf_new = super::edit_match::with_line_ending(new, "\r\n");
                    (crlf_old.as_str(), crlf_new.as_str())
                }
                _ => (old, new),
            };
            let (mode, occurrences) = super::edit_match::locate(&file_content, old, new);

            if occurrences.is_empty() {
                return Err(Box::new(ToolError::ExecutionError(format!(
                    "old_string not found in {} (also tried ignoring trailing whitespace and \
                     indentation): {old:?}",
                    path.display()
                ))));
            }

            if occurrences.len() > 1 && !replace_all {
                // Compute line numbers for each occurrence
                let byte_positions: Vec<usize> = occurrences
                    .iter()
                    .map(|l| file_content[..l.start].lines().count() + 1)
                    .collect();
                return Err(Box::new(ToolError::ExecutionError(format!(
                    "old_string matches {} times at lines {:?}. Use replace_all: true or provide a more specific string.\nFirst match: {old:?}",
                    occurrences.len(),
                    byte_positions,
                ))));
            }

            let applied: &[super::edit_match::Located] =
                if replace_all { &occurrences } else { &occurrences[..1] };
            let mut new_content = String::with_capacity(file_content.len());
            let mut cursor = 0;
            for l in applied {
                new_content.push_str(&file_content[cursor..l.start]);
                new_content.push_str(&l.replacement);
                cursor = l.end;
            }
            new_content.push_str(&file_content[cursor..]);

            std::fs::write(path, &new_content).map_err(|e| {
                ToolError::ExecutionError(format!("failed to write {}: {}", path.display(), e))
            })?;

            let change = capture.then(|| {
                FileChange { path: path.to_path_buf(), old: Some(file_content), new: new_content }
                    .into_report()
            });
            let mut result = serde_json::json!({
                "path": path.display().to_string(),
                "mode": "pattern",
                "replacements": applied.len(),
            });
            if mode != super::edit_match::MatchMode::Exact {
                result["match"] = serde_json::Value::String(mode.as_str().to_string());
                result["note"] = serde_json::Value::String(format!(
                    "old_string was not an exact match; matched ignoring {}. The file's own \
                     whitespace was kept. Re-read the region before further edits.",
                    match mode {
                        super::edit_match::MatchMode::TrailingWhitespace => "trailing whitespace",
                        _ => "trailing whitespace and indentation",
                    }
                ));
            }
            return Ok((result, change));
        }

        // ── Line-based mode (existing logic) ───────────────────────
        let start_line = input["start_line"].as_u64().ok_or_else(|| {
            ToolError::InvalidInput(
                "either old_string + new_string (preferred) or (start_line, end_line, content) is required".into(),
            )
        })? as usize;

        let end_line = input["end_line"]
            .as_u64()
            .ok_or_else(|| ToolError::InvalidInput("missing or invalid 'end_line' field".into()))?
            as usize;

        let content = input["content"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'content' field".into()))?;

        if !path.exists() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "file not found: {}",
                path.display()
            ))));
        }

        if path.is_dir() {
            return Err(Box::new(ToolError::ExecutionError(format!(
                "path is a directory, not a file: {}",
                path.display()
            ))));
        }

        if start_line < 1 {
            return Err(Box::new(ToolError::InvalidInput("start_line must be >= 1".into())));
        }

        if start_line > end_line {
            return Err(Box::new(ToolError::InvalidInput("start_line must be <= end_line".into())));
        }

        let file_content = std::fs::read_to_string(path).map_err(|e| {
            ToolError::ExecutionError(format!("failed to read {}: {}", path.display(), e))
        })?;

        let mut lines: Vec<String> = file_content.lines().map(|s| s.to_string()).collect();
        let total_lines = lines.len();

        let start_idx = start_line - 1;
        let end_idx = std::cmp::min(end_line - 1, total_lines.saturating_sub(1));

        if start_idx >= total_lines {
            lines.extend(content.lines().map(|s| s.to_string()));
        } else {
            let new_lines: Vec<String> = content.lines().map(|s| s.to_string()).collect();
            lines.splice(start_idx..=end_idx, new_lines);
        }

        let eol = super::edit_match::line_ending(&file_content);
        let mut new_content = lines.join(eol);
        if file_content.ends_with('\n') || file_content.is_empty() {
            new_content.push_str(eol);
        }

        std::fs::write(path, &new_content).map_err(|e| {
            ToolError::ExecutionError(format!("failed to write {}: {}", path.display(), e))
        })?;

        let change = capture.then(|| {
            FileChange { path: path.to_path_buf(), old: Some(file_content), new: new_content }
                .into_report()
        });
        Ok((
            serde_json::json!({
                "path": path.display().to_string(),
                "start_line": start_line,
                "end_line": end_line,
                "actual_end_line": std::cmp::min(end_line, total_lines),
                "total_lines_before": total_lines,
                "total_lines_after": lines.len(),
                "edited": true
            }),
            change,
        ))
    }
}

impl Tool for FileEditTool {
    fn name(&self) -> &str {
        "file_edit"
    }

    fn description(&self) -> &str {
        "Edits a file by pattern matching (preferred) or line range. PRIMARY: provide old_string + new_string — old_string must be unique unless replace_all is true. Exact text is matched first; if that fails, whole-line matches that differ only in trailing whitespace or indentation are accepted and the result says so (`match`). FALLBACK: provide start_line/end_line/content for line-based edits."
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
                    "description": "Path to the file to edit"
                },
                "start_line": {
                    "type": "integer",
                    "description": "Start line number (1-based, inclusive). Use with end_line/content for line-based edits."
                },
                "end_line": {
                    "type": "integer",
                    "description": "End line number (1-based, inclusive). Use with start_line/content for line-based edits."
                },
                "content": {
                    "type": "string",
                    "description": "New content for line-based mode."
                },
                "old_string": {
                    "type": "string",
                    "description": "Exact text to find and replace. Must match uniquely unless replace_all is true."
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text (use empty string to delete)."
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace all occurrences of old_string. Default false."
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
        FileEditTool::run(input, ctx, false).map(|(value, _)| value)
    }

    fn execute_reporting_change(
        &self,
        input: &serde_json::Value,
        _permissions: Option<&PermissionSet>,
        ctx: &SessionContext,
        _progress: Option<crate::ProgressSink<'_>>,
    ) -> Result<(serde_json::Value, Option<ChangeReport>), Box<dyn std::error::Error + Send + Sync>>
    {
        FileEditTool::run(input, ctx, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use tempfile::{NamedTempFile, tempdir};

    #[test]
    fn test_file_glob_tool_name() {
        assert_eq!(FileGlobTool.name(), "file_glob");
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
    fn test_file_glob_matches_are_files_and_directories_are_listed_apart() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.rs"), "x").unwrap();
        let ctx = ctx_with_cwd(dir.path());
        let out = FileGlobTool.execute(&serde_json::json!({"pattern": "**/*"}), &ctx).unwrap();
        assert_eq!(out["matches"], serde_json::json!(["src/a.rs"]));
        assert_eq!(out["directories"], serde_json::json!(["src"]));
        assert_eq!(out["count"], 1);

        let out = FileGlobTool.execute(&serde_json::json!({"pattern": "**/*.rs"}), &ctx).unwrap();
        assert!(out.get("directories").is_none(), "{out}");
    }

    #[test]
    fn test_file_glob_no_working_dir_resolves_against_session_cwd() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "content").unwrap();
        let ctx = ctx_with_cwd(dir.path());

        // No "working_dir" given at all: must fall back to ctx.cwd, not the
        // process's own std::env::current_dir().
        let input = serde_json::json!({"pattern": "*.txt"});
        let result = FileGlobTool.execute(&input, &ctx).unwrap();

        assert_eq!(
            result["count"].as_u64().unwrap(),
            1,
            "glob with no working_dir must search the session's own cwd: {result:?}"
        );
    }

    #[test]
    fn test_file_glob_relative_working_dir_resolves_against_session_cwd() {
        let dir = tempdir().unwrap();
        let subdir = dir.path().join("sub");
        fs::create_dir(&subdir).unwrap();
        fs::write(subdir.join("b.txt"), "content").unwrap();
        let ctx = ctx_with_cwd(dir.path());

        let input = serde_json::json!({"pattern": "*.txt", "working_dir": "sub"});
        let result = FileGlobTool.execute(&input, &ctx).unwrap();

        assert_eq!(
            result["count"].as_u64().unwrap(),
            1,
            "a relative working_dir must resolve against the session's own cwd: {result:?}"
        );
    }

    #[test]
    fn test_file_glob_required_permission_reflects_resolved_target() {
        // working_dir + relative pattern stays under working_dir.
        let ctx = SessionContext::test();
        let input = serde_json::json!({"pattern": "*.rs", "working_dir": "/srv/app"});
        let perms = FileGlobTool.required_permissions(&input, &ctx);
        assert_eq!(perms, vec![Permission::FsRead("/srv/app/*.rs".to_string())]);

        // Absolute pattern escapes working_dir; the declared permission must
        // reflect the escaped target so policy can deny it.
        let input = serde_json::json!({"pattern": "/etc/passwd", "working_dir": "/srv/app"});
        let perms = FileGlobTool.required_permissions(&input, &ctx);
        assert_eq!(perms, vec![Permission::FsRead("/etc/passwd".to_string())]);

        // `..` traversal is collapsed lexically, matching the rest of the fs tools,
        // so the declared permission names the real escaped target.
        let input = serde_json::json!({"pattern": "../../etc/*", "working_dir": "/srv/app"});
        let perms = FileGlobTool.required_permissions(&input, &ctx);
        assert_eq!(perms, vec![Permission::FsRead("/etc/*".to_string())]);
    }

    #[test]
    fn test_file_glob_match_all_files() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("file1.txt"), "content1").unwrap();
        fs::write(dir.path().join("file2.txt"), "content2").unwrap();
        fs::write(dir.path().join("file3.log"), "content3").unwrap();

        let input = serde_json::json!({
            "pattern": "*.txt",
            "working_dir": dir.path().to_str().unwrap()
        });
        let result = FileGlobTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["count"].as_u64().unwrap(), 2);
        assert_eq!(result["matches"].as_array().unwrap().len(), 2);
        assert!(result["matches"].as_array().unwrap().contains(&serde_json::json!("file1.txt")));
        assert!(result["matches"].as_array().unwrap().contains(&serde_json::json!("file2.txt")));
    }

    #[test]
    fn test_file_glob_recursive_search() {
        let dir = tempdir().unwrap();
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        fs::write(dir.path().join("root.txt"), "root").unwrap();
        fs::write(subdir.join("nested.txt"), "nested").unwrap();

        let input = serde_json::json!({
            "pattern": "**/*.txt",
            "working_dir": dir.path().to_str().unwrap()
        });
        let result = FileGlobTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["count"].as_u64().unwrap(), 2);
    }

    #[test]
    fn test_file_glob_skips_explicitly_denied_subpath() {
        let dir = tempdir().unwrap();
        let subdir = dir.path().join("secret");
        fs::create_dir(&subdir).unwrap();
        fs::write(dir.path().join("root.txt"), "root").unwrap();
        fs::write(subdir.join("nested.txt"), "nested").unwrap();

        let input = serde_json::json!({
            "pattern": "**/*.txt",
            "working_dir": dir.path().to_str().unwrap()
        });

        // No policy: both files match (backward-compatible baseline).
        let baseline = FileGlobTool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(baseline["count"].as_u64().unwrap(), 2);

        // Allow-only policy never denies, so the result is unchanged.
        let allow_only = PermissionSet::from_allowed_patterns([format!(
            "fs:read:{}*",
            normalize_path_lexically(&dir.path().to_string_lossy())
        )]);
        let allow_only_result = FileGlobTool
            .execute_with_permissions(&input, Some(&allow_only), &SessionContext::test())
            .unwrap();
        assert_eq!(allow_only_result["count"].as_u64().unwrap(), 2);

        // Explicit sub-path deny subtracts the secret/ match.
        let mut denied = allow_only.clone();
        denied.deny(format!("fs:read:{}*", normalize_path_lexically(&subdir.to_string_lossy())));
        let denied_result = FileGlobTool
            .execute_with_permissions(&input, Some(&denied), &SessionContext::test())
            .unwrap();
        assert_eq!(denied_result["count"].as_u64().unwrap(), 1);
        let matches = denied_result["matches"].as_array().unwrap();
        assert!(matches.iter().any(|m| m.as_str().unwrap().contains("root.txt")));
        assert!(matches.iter().all(|m| !m.as_str().unwrap().contains("nested.txt")));
    }

    #[test]
    fn test_file_glob_no_matches() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("file.txt"), "content").unwrap();

        let input = serde_json::json!({
            "pattern": "*.rs",
            "working_dir": dir.path().to_str().unwrap()
        });
        let result = FileGlobTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["count"].as_u64().unwrap(), 0);
        assert_eq!(result["matches"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_file_glob_invalid_pattern() {
        let dir = tempdir().unwrap();

        let input = serde_json::json!({
            "pattern": "***.txt",
            "working_dir": dir.path().to_str().unwrap()
        });
        let result = FileGlobTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_glob_missing_pattern() {
        let input = serde_json::json!({});
        let result = FileGlobTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_glob_working_dir_not_found() {
        let input = serde_json::json!({
            "pattern": "*.txt",
            "working_dir": "/nonexistent/directory"
        });
        let result = FileGlobTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_glob_working_dir_is_file() {
        let tmp = NamedTempFile::new().unwrap();

        let input = serde_json::json!({
            "pattern": "*.txt",
            "working_dir": tmp.path().to_str().unwrap()
        });
        let result = FileGlobTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_edit_tool_name() {
        assert_eq!(FileEditTool.name(), "file_edit");
    }

    #[test]
    fn test_file_edit_replace_single_line() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "line1").unwrap();
        writeln!(tmp, "line2").unwrap();
        writeln!(tmp, "line3").unwrap();

        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 2,
            "end_line": 2,
            "content": "modified"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["edited"].as_bool().unwrap());
        assert_eq!(result["total_lines_before"].as_u64().unwrap(), 3);
        assert_eq!(result["total_lines_after"].as_u64().unwrap(), 3);

        let content = fs::read_to_string(tmp.path()).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines, vec!["line1", "modified", "line3"]);
    }

    #[test]
    fn test_file_edit_replace_multiple_lines() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "line1").unwrap();
        writeln!(tmp, "line2").unwrap();
        writeln!(tmp, "line3").unwrap();
        writeln!(tmp, "line4").unwrap();

        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 2,
            "end_line": 3,
            "content": "new\nlines"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["edited"].as_bool().unwrap());
        assert_eq!(result["total_lines_before"].as_u64().unwrap(), 4);
        assert_eq!(result["total_lines_after"].as_u64().unwrap(), 4);

        let content = fs::read_to_string(tmp.path()).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines, vec!["line1", "new", "lines", "line4"]);
    }

    #[test]
    fn test_file_edit_end_line_exceeds_file_length() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "line1").unwrap();
        writeln!(tmp, "line2").unwrap();

        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 2,
            "end_line": 100,
            "content": "end"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["edited"].as_bool().unwrap());
        assert_eq!(result["actual_end_line"].as_u64().unwrap(), 2);

        let content = fs::read_to_string(tmp.path()).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines, vec!["line1", "end"]);
    }

    #[test]
    fn test_file_edit_append_when_start_past_end() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "line1").unwrap();
        writeln!(tmp, "line2").unwrap();

        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 10,
            "end_line": 20,
            "content": "appended"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["edited"].as_bool().unwrap());

        let content = fs::read_to_string(tmp.path()).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines, vec!["line1", "line2", "appended"]);
    }

    #[test]
    fn test_file_edit_start_line_zero() {
        let tmp = NamedTempFile::new().unwrap();

        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 0,
            "end_line": 1,
            "content": "test"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_edit_start_greater_than_end() {
        let tmp = NamedTempFile::new().unwrap();

        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "start_line": 3,
            "end_line": 1,
            "content": "test"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_edit_file_not_found() {
        let input = serde_json::json!({
            "path": "/nonexistent/file.txt",
            "start_line": 1,
            "end_line": 1,
            "content": "test"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_edit_path_is_directory() {
        let dir = tempdir().unwrap();

        let input = serde_json::json!({
            "path": dir.path().to_str().unwrap(),
            "start_line": 1,
            "end_line": 1,
            "content": "test"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_edit_missing_path() {
        let input = serde_json::json!({
            "start_line": 1,
            "end_line": 1,
            "content": "test"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    // ── Pattern-based edit tests ──────────────────────────────────

    #[test]
    fn test_file_edit_pattern_basic() {
        let tmp = std::env::temp_dir().join(format!("drift-edit-pat-{}", std::process::id()));
        std::fs::write(&tmp, "hello world\nfoo bar\n").unwrap();
        let input = serde_json::json!({
            "path": tmp.to_str().unwrap(),
            "old_string": "hello world",
            "new_string": "hi there"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["replacements"].as_u64().unwrap(), 1);
        let content = std::fs::read_to_string(&tmp).unwrap();
        assert!(content.contains("hi there"));
        assert!(!content.contains("hello world"));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_file_edit_pattern_relaxed_indentation_keeps_the_files_indentation_and_says_so() {
        let tmp = std::env::temp_dir().join(format!("drift-edit-relaxed-{}", std::process::id()));
        std::fs::write(&tmp, "impl X {\n    fn f() {\n        1\n    }\n}\n").unwrap();
        let input = serde_json::json!({
            "path": tmp.to_str().unwrap(),
            "old_string": "fn f() {\n    1\n}",
            "new_string": "fn f() {\n    2\n}"
        });
        let result = FileEditTool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["replacements"].as_u64().unwrap(), 1);
        assert_eq!(result["match"], "indentation");
        assert!(result["note"].as_str().unwrap().contains("not an exact match"));
        assert_eq!(
            std::fs::read_to_string(&tmp).unwrap(),
            "impl X {\n    fn f() {\n        2\n    }\n}\n"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_file_edit_keeps_crlf_line_endings_in_both_modes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.cs");
        let edit = |args: serde_json::Value| {
            std::fs::write(&file, "one\r\n\ttwo\r\nthree\r\n").unwrap();
            let mut input = args;
            input["path"] = file.to_str().unwrap().into();
            let result = FileEditTool.execute(&input, &SessionContext::test()).unwrap();
            (result, std::fs::read_to_string(&file).unwrap())
        };
        // A one-line quote replaced by several lines.
        let (_, out) = edit(serde_json::json!({"old_string": "two", "new_string": "2\n\t2b"}));
        assert_eq!(out, "one\r\n\t2\r\n\t2b\r\nthree\r\n");
        // A multi-line quote is an exact match, not a relaxed one.
        let (result, out) =
            edit(serde_json::json!({"old_string": "one\n\ttwo", "new_string": "1\n\t2"}));
        assert_eq!(out, "1\r\n\t2\r\nthree\r\n");
        assert!(result.get("match").is_none(), "{result}");
        // Line mode must not rewrite the endings of untouched lines.
        let (_, out) = edit(serde_json::json!({"start_line": 2, "end_line": 2, "content": "x\ny"}));
        assert_eq!(out, "one\r\nx\r\ny\r\nthree\r\n");
    }

    #[test]
    fn test_file_edit_pattern_exact_match_carries_no_note() {
        let tmp = std::env::temp_dir().join(format!("drift-edit-exact-{}", std::process::id()));
        std::fs::write(&tmp, "a\nb\n").unwrap();
        let input = serde_json::json!({ "path": tmp.to_str().unwrap(), "old_string": "b", "new_string": "c" });
        let result = FileEditTool.execute(&input, &SessionContext::test()).unwrap();
        assert!(result.get("match").is_none() && result.get("note").is_none(), "{result}");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_file_edit_pattern_not_found() {
        let tmp = std::env::temp_dir().join(format!("drift-edit-nf-{}", std::process::id()));
        std::fs::write(&tmp, "line1\nline2\n").unwrap();
        let input = serde_json::json!({
            "path": tmp.to_str().unwrap(),
            "old_string": "nonexistent",
            "new_string": "x"
        });
        let err = FileEditTool.execute(&input, &SessionContext::test()).unwrap_err().to_string();
        assert!(err.contains("not found"));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_file_edit_pattern_multiple_matches() {
        let tmp = std::env::temp_dir().join(format!("drift-edit-multi-{}", std::process::id()));
        std::fs::write(&tmp, "dup\nother\ndup\n").unwrap();
        let input = serde_json::json!({
            "path": tmp.to_str().unwrap(),
            "old_string": "dup",
            "new_string": "x"
        });
        let err = FileEditTool.execute(&input, &SessionContext::test()).unwrap_err().to_string();
        assert!(err.contains("matches 2 times"));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_file_edit_pattern_replace_all() {
        let tmp = std::env::temp_dir().join(format!("drift-edit-all-{}", std::process::id()));
        std::fs::write(&tmp, "dup\nother\ndup\n").unwrap();
        let input = serde_json::json!({
            "path": tmp.to_str().unwrap(),
            "old_string": "dup",
            "new_string": "x",
            "replace_all": true
        });
        let result = FileEditTool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["replacements"].as_u64().unwrap(), 2);
        let content = std::fs::read_to_string(&tmp).unwrap();
        assert_eq!(content, "x\nother\nx\n");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_file_delete_tool_name() {
        assert_eq!(FileDeleteTool.name(), "file_delete");
    }

    #[test]
    fn test_file_delete_success() {
        let tmp = NamedTempFile::new().unwrap();
        let path_str = tmp.path().to_str().unwrap();

        let input = serde_json::json!({"path": path_str});
        let result = FileDeleteTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["deleted"].as_bool().unwrap());
        assert!(!tmp.path().exists());
    }

    #[test]
    fn test_file_delete_missing_path() {
        let input = serde_json::json!({});
        let result = FileDeleteTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_delete_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/file/path.txt"});
        let result = FileDeleteTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_delete_is_directory() {
        let dir = tempdir().unwrap();
        let input = serde_json::json!({"path": dir.path().to_str().unwrap()});
        let result = FileDeleteTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_append_tool_name() {
        assert_eq!(FileAppendTool.name(), "file_append");
    }

    #[test]
    fn test_file_append_existing_file() {
        let mut tmp = NamedTempFile::new().unwrap();
        writeln!(tmp, "initial content").unwrap();

        let input = serde_json::json!({
            "path": tmp.path().to_str().unwrap(),
            "content": "appended content"
        });
        let result = FileAppendTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["bytes_appended"].as_u64().unwrap(), 16);

        let content = std::fs::read_to_string(tmp.path()).unwrap();
        assert_eq!(content, "initial content\nappended content");
    }

    #[test]
    fn test_file_append_create_new_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("newfile.txt");

        let input = serde_json::json!({
            "path": file_path.to_str().unwrap(),
            "content": "new content"
        });
        let _result = FileAppendTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(file_path.exists());
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "new content");
    }

    #[test]
    fn test_file_append_missing_path() {
        let input = serde_json::json!({"content": "test"});
        let result = FileAppendTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_append_missing_content() {
        let input = serde_json::json!({"path": "/tmp/test.txt"});
        let result = FileAppendTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_append_is_directory() {
        let dir = tempdir().unwrap();
        let input = serde_json::json!({
            "path": dir.path().to_str().unwrap(),
            "content": "test"
        });
        let result = FileAppendTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_exists_tool_name() {
        assert_eq!(FileExistsTool.name(), "file_exists");
    }

    #[test]
    fn test_file_exists_file_true() {
        let tmp = NamedTempFile::new().unwrap();

        let input = serde_json::json!({"path": tmp.path().to_str().unwrap()});
        let result = FileExistsTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["exists"].as_bool().unwrap());
        assert!(result["is_file"].as_bool().unwrap());
        assert!(!result["is_dir"].as_bool().unwrap());
    }

    #[test]
    fn test_file_exists_directory_true() {
        let dir = tempdir().unwrap();

        let input = serde_json::json!({"path": dir.path().to_str().unwrap()});
        let result = FileExistsTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["exists"].as_bool().unwrap());
        assert!(!result["is_file"].as_bool().unwrap());
        assert!(result["is_dir"].as_bool().unwrap());
    }

    #[test]
    fn test_file_exists_not_found() {
        let input = serde_json::json!({"path": "/nonexistent/path"});
        let result = FileExistsTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(!result["exists"].as_bool().unwrap());
        assert!(!result["is_file"].as_bool().unwrap());
        assert!(!result["is_dir"].as_bool().unwrap());
    }

    #[test]
    fn test_file_exists_missing_path() {
        let input = serde_json::json!({});
        let result = FileExistsTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_exists_empty_path() {
        let input = serde_json::json!({"path": ""});
        let result = FileExistsTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_copy_tool_name() {
        assert_eq!(FileCopyTool.name(), "file_copy");
    }

    #[test]
    fn test_file_copy_success() {
        let mut src = NamedTempFile::new().unwrap();
        write!(src, "content to copy").unwrap();

        let dir = tempdir().unwrap();
        let dest_path = dir.path().join("dest.txt");

        let input = serde_json::json!({
            "source": src.path().to_str().unwrap(),
            "destination": dest_path.to_str().unwrap()
        });
        let result = FileCopyTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["copied"].as_bool().unwrap());
        assert_eq!(result["bytes_copied"].as_u64().unwrap(), 15);
        assert!(dest_path.exists());
        assert_eq!(std::fs::read_to_string(&dest_path).unwrap(), "content to copy");
        assert!(src.path().exists());
    }

    #[test]
    fn test_file_copy_overwrites_existing() {
        let mut src = NamedTempFile::new().unwrap();
        write!(src, "new content").unwrap();

        let mut dest = NamedTempFile::new().unwrap();
        write!(dest, "old content").unwrap();

        let input = serde_json::json!({
            "source": src.path().to_str().unwrap(),
            "destination": dest.path().to_str().unwrap()
        });
        let result = FileCopyTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["copied"].as_bool().unwrap());
        assert_eq!(std::fs::read_to_string(dest.path()).unwrap(), "new content");
    }

    #[test]
    fn test_file_copy_missing_source() {
        let input = serde_json::json!({"destination": "/tmp/dest.txt"});
        let result = FileCopyTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_copy_missing_destination() {
        let input = serde_json::json!({"source": "/tmp/src.txt"});
        let result = FileCopyTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_copy_source_not_found() {
        let input = serde_json::json!({
            "source": "/nonexistent/source.txt",
            "destination": "/tmp/dest.txt"
        });
        let result = FileCopyTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_copy_source_is_directory() {
        let dir = tempdir().unwrap();
        let input = serde_json::json!({
            "source": dir.path().to_str().unwrap(),
            "destination": "/tmp/dest.txt"
        });
        let result = FileCopyTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_copy_destination_is_directory() {
        let src = NamedTempFile::new().unwrap();
        let dest_dir = tempdir().unwrap();

        let input = serde_json::json!({
            "source": src.path().to_str().unwrap(),
            "destination": dest_dir.path().to_str().unwrap()
        });
        let result = FileCopyTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_copy_creates_parent_dirs() {
        let mut src = NamedTempFile::new().unwrap();
        write!(src, "test content").unwrap();

        let dir = tempdir().unwrap();
        let dest_path = dir.path().join("nested/dir/dest.txt");

        let input = serde_json::json!({
            "source": src.path().to_str().unwrap(),
            "destination": dest_path.to_str().unwrap()
        });
        let result = FileCopyTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["copied"].as_bool().unwrap());
        assert!(dest_path.exists());
    }

    #[test]
    fn test_file_move_tool_name() {
        assert_eq!(FileMoveTool.name(), "file_move");
    }

    #[test]
    fn test_file_move_success() {
        let dir = tempdir().unwrap();
        let src_path = dir.path().join("src.txt");
        let dest_path = dir.path().join("dest.txt");
        std::fs::write(&src_path, "content to move").unwrap();

        let input = serde_json::json!({
            "source": src_path.to_str().unwrap(),
            "destination": dest_path.to_str().unwrap()
        });
        let result = FileMoveTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["moved"].as_bool().unwrap());
        assert!(dest_path.exists());
        assert!(!src_path.exists());
        assert_eq!(std::fs::read_to_string(&dest_path).unwrap(), "content to move");
    }

    #[test]
    fn test_file_move_overwrites_existing() {
        let dir = tempdir().unwrap();
        let src_path = dir.path().join("src.txt");
        let dest_path = dir.path().join("dest.txt");
        std::fs::write(&src_path, "new content").unwrap();
        std::fs::write(&dest_path, "old content").unwrap();

        let input = serde_json::json!({
            "source": src_path.to_str().unwrap(),
            "destination": dest_path.to_str().unwrap()
        });
        let result = FileMoveTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["moved"].as_bool().unwrap());
        assert_eq!(std::fs::read_to_string(&dest_path).unwrap(), "new content");
        assert!(!src_path.exists());
    }

    #[test]
    fn test_file_move_missing_source() {
        let input = serde_json::json!({"destination": "/tmp/dest.txt"});
        let result = FileMoveTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_move_missing_destination() {
        let input = serde_json::json!({"source": "/tmp/src.txt"});
        let result = FileMoveTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_move_source_not_found() {
        let input = serde_json::json!({
            "source": "/nonexistent/source.txt",
            "destination": "/tmp/dest.txt"
        });
        let result = FileMoveTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_move_source_is_directory() {
        let dir = tempdir().unwrap();
        let input = serde_json::json!({
            "source": dir.path().to_str().unwrap(),
            "destination": "/tmp/dest.txt"
        });
        let result = FileMoveTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_move_destination_is_directory() {
        let src = NamedTempFile::new().unwrap();
        let dest_dir = tempdir().unwrap();

        let input = serde_json::json!({
            "source": src.path().to_str().unwrap(),
            "destination": dest_dir.path().to_str().unwrap()
        });
        let result = FileMoveTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_file_move_creates_parent_dirs() {
        let dir = tempdir().unwrap();
        let src_path = dir.path().join("src.txt");
        let dest_path = dir.path().join("nested/dir/dest.txt");
        std::fs::write(&src_path, "test content").unwrap();

        let input = serde_json::json!({
            "source": src_path.to_str().unwrap(),
            "destination": dest_path.to_str().unwrap()
        });
        let result = FileMoveTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["moved"].as_bool().unwrap());
        assert!(dest_path.exists());
        assert!(!src_path.exists());
    }
}
