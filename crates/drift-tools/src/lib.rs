//! Drift Tools - ACP Compatible Built-in Tools
//!
//! Collection of 25+ ACP-compatible built-in tools for the Drift AI Agent framework.

use drift_core::SessionContext;
pub(crate) use drift_core::permissions::Permission;
use drift_core::permissions::{PermissionError, PermissionSet};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Lexically normalizes a path by resolving `.` and `..` segments without
/// touching the filesystem. This prevents traversal sequences (e.g.
/// `/allowed/../etc/passwd`) from defeating the naive prefix matching used by
/// `PermissionSet`: the permission is built from the resolved target, so an
/// allow rule for `/allowed/*` no longer matches a path that escapes it.
pub(crate) fn normalize_path_lexically(input: &str) -> String {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    for comp in std::path::Path::new(input).components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

/// Expands `~` at the beginning of a path to the user's home directory.
pub(crate) fn expand_tilde(path: &str) -> String {
    if (path.starts_with("~/") || path == "~")
        && let Some(home) = dirs::home_dir()
    {
        let home_str = home.to_string_lossy();
        return format!("{}{}", home_str, &path[1..]);
    }
    path.to_string()
}

/// Resolves a possibly-relative path string from tool input against the
/// session's own working directory (`ctx.cwd`), the single canonical
/// resolution every path-touching tool must apply -- both when actually
/// touching the filesystem in `execute` and when classifying the
/// permission it requires in `required_permissions` (see that trait
/// method's doc for why the two must never disagree).
///
/// Order: `~` expansion first, then join with `ctx.cwd` *only* if the
/// (tilde-expanded) path is not already absolute -- an absolute path is
/// used exactly as given, matching a user/model's expectation that an
/// absolute path always means the same location regardless of which
/// session issued the call.
///
/// Returns the resolved [`std::path::PathBuf`]; callers needing a
/// `Permission` string use [`resolve_path_string`] instead, which also
/// applies [`normalize_path_lexically`] to the result.
pub(crate) fn resolve_path(ctx: &SessionContext, path: &str) -> std::path::PathBuf {
    let expanded = expand_tilde(path);
    let expanded_path = std::path::Path::new(&expanded);
    if expanded_path.is_absolute() {
        expanded_path.to_path_buf()
    } else {
        ctx.cwd.join(expanded_path)
    }
}

/// Like [`resolve_path`], but returns the lexically-normalized string form
/// used to build a [`Permission`] -- resolving `.`/`..` segments the same
/// way [`normalize_path_lexically`] already does for an absolute input, so
/// a relative path escaping via `../` is classified against where it
/// actually lands, not the literal (still session-cwd-relative) string.
pub(crate) fn resolve_path_string(ctx: &SessionContext, path: &str) -> String {
    normalize_path_lexically(&resolve_path(ctx, path).to_string_lossy())
}

/// Builds an `FsRead` permission from a string `field` in `input`, resolved
/// against the session's own `ctx.cwd` (see [`resolve_path_string`]).
/// Returns an empty vec when the field is absent so that malformed input
/// still reaches `execute` (which produces the canonical input error).
pub(crate) fn fs_read_perm(
    input: &serde_json::Value,
    field: &str,
    ctx: &SessionContext,
) -> Vec<Permission> {
    match input.get(field).and_then(|v| v.as_str()) {
        Some(p) => vec![Permission::FsRead(resolve_path_string(ctx, p))],
        None => Vec::new(),
    }
}

/// Public re-export of [`fs_read_perm`] for cross-crate tests.
#[doc(hidden)]
pub fn fs_read_perm_for_test(
    input: &serde_json::Value,
    field: &str,
    ctx: &SessionContext,
) -> Vec<Permission> {
    fs_read_perm(input, field, ctx)
}

/// Builds an `FsWrite` permission from a string `field` in `input`, resolved
/// against the session's own `ctx.cwd` (see [`resolve_path_string`]).
pub(crate) fn fs_write_perm(
    input: &serde_json::Value,
    field: &str,
    ctx: &SessionContext,
) -> Vec<Permission> {
    match input.get(field).and_then(|v| v.as_str()) {
        Some(p) => vec![Permission::FsWrite(resolve_path_string(ctx, p))],
        None => Vec::new(),
    }
}

/// Callback a long-running synchronous tool can invoke to report
/// intermediate progress (e.g. "fetched 3 pages, 12 pending") while it's
/// still executing. Deliberately a plain `Fn`, not a channel/tokio type:
/// `drift-tools` has no async runtime dependency for this, and a caller
/// running the tool on a blocking thread (as background tasks do) can
/// safely call this synchronously -- typically it just writes into a
/// shared `RwLock` cell the caller reads from elsewhere (see
/// `drift_core::background_task::ProgressHandle`).
pub type ProgressSink<'a> = &'a (dyn Fn(serde_json::Value) + Send + Sync);

/// The generic `timeout_secs` property injected into a tool's schema by
/// [`Tool::schema_with_timeout`] when the tool doesn't already declare one
/// of its own. Public (not just used by the `Tool` trait default) so
/// callers building a schema for something that isn't a `drift_tools::Tool`
/// -- e.g. `drift-provider`'s MCP tool schemas, which also go through the
/// same `timeout_secs`-reading outer wrapper (`AcpServer::
/// effective_tool_timeout`) despite living outside the registry -- can
/// apply the identical injection.
pub fn inject_generic_timeout_secs(mut schema: schemars::Schema) -> schemars::Schema {
    let Some(obj) = schema.as_object_mut() else { return schema };
    let has_properties_object = obj.get("properties").map(|p| p.is_object()).unwrap_or(false);
    if !has_properties_object {
        obj.insert("properties".to_string(), serde_json::json!({}));
    }
    let Some(props) = obj.get_mut("properties").and_then(|p| p.as_object_mut()) else {
        return schema;
    };
    if !props.contains_key("timeout_secs") {
        props.insert(
            "timeout_secs".to_string(),
            serde_json::json!({
                "type": "integer",
                "minimum": 1,
                "description": "Optional wall-clock timeout in seconds for this call. \
                    Raises (never lowers) the tool-calling loop's default per-call budget \
                    when set higher than it -- use this for a call expected to run longer \
                    than the default."
            }),
        );
    }
    schema
}

pub trait Tool: Sync + Send {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "additionalProperties": true
        }))
        .unwrap_or_else(|_| serde_json::from_value(serde_json::json!(true)).unwrap())
    }

    /// [`parameters_schema`](Self::parameters_schema) with an optional
    /// `timeout_secs` property injected, so every tool -- not just ones
    /// that declare it themselves (`shell_exec`) -- advertises to the model
    /// that it can ask the ACP tool-calling loop's outer wrapper for a
    /// longer-than-default budget. See `AcpServer::effective_tool_timeout`
    /// (drift/acp_server.rs), which already reads `timeout_secs` generically
    /// off *any* tool call's arguments -- this only makes that capability
    /// discoverable in the schema every tool actually sends to the model.
    ///
    /// A tool that already declares its own `timeout_secs` property (with a
    /// tool-specific description, e.g. `shell_exec`'s "the command is
    /// killed if it exceeds this") is left untouched: this only adds the
    /// generic property when the tool's own schema doesn't already have
    /// one, so a tool's more specific documentation is never clobbered by
    /// the generic wording.
    fn schema_with_timeout(&self) -> schemars::Schema {
        background::inject_background_arg(
            self.name(),
            inject_generic_timeout_secs(self.parameters_schema()),
        )
    }

    /// Returns the permissions this call would require, for ask-mode gap
    /// classification *before* `execute` runs.
    ///
    /// `ctx` is available so a tool whose input carries a relative path
    /// (most filesystem tools' `path`, `shell_exec`'s optional `cwd`, etc.)
    /// can classify the permission for the path it will *actually* touch --
    /// resolved against `ctx.cwd` (the session's own working directory,
    /// never the agent process's shared `std::env::current_dir()`) -- the
    /// same resolution `execute` itself must apply. Getting this wrong
    /// doesn't just report the wrong directory: it means the permission
    /// gap is classified against one path while the call actually reads or
    /// writes a different one, in a multi-session process where sessions
    /// have different `cwd`s.
    ///
    /// Default: no permissions required, `ctx` unused (matches tools with
    /// no filesystem/exec footprint, e.g. `plan`/`ask_user`).
    fn required_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Vec<Permission> {
        Vec::new()
    }
    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>>;

    /// Executes the tool with access to the active [`PermissionSet`], if any.
    ///
    /// Defaults to plain [`Tool::execute`], ignoring `permissions`. Tools that
    /// recurse beyond the path they declare up front (e.g. `file_grep`,
    /// `file_glob`) override this to skip individual walked paths that the
    /// policy explicitly denies. Purely additive: allow-only or no-policy
    /// configurations behave exactly as before.
    fn execute_with_permissions(
        &self,
        input: &serde_json::Value,
        _permissions: Option<&PermissionSet>,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.execute(input, ctx)
    }

    /// Executes the tool with access to both the active [`PermissionSet`]
    /// and an optional [`ProgressSink`] the tool may call zero or more
    /// times before returning to report live progress.
    ///
    /// Defaults to [`Tool::execute_with_permissions`], ignoring `progress` --
    /// existing tools and callers are entirely unaffected. Only tools whose
    /// `execute` runs a long internal loop worth reporting on (currently
    /// `web_crawl`) override this.
    fn execute_with_progress(
        &self,
        input: &serde_json::Value,
        permissions: Option<&PermissionSet>,
        ctx: &SessionContext,
        _progress: Option<ProgressSink<'_>>,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.execute_with_permissions(input, permissions, ctx)
    }

    /// Executes the tool and also reports the file change it made, if any.
    ///
    /// The returned JSON is *exactly* what [`Tool::execute_with_progress`]
    /// returns -- it is what the model reads, and attaching a change to it
    /// must never alter it. The [`FileChange`] is a side report for a client
    /// that wants to render a diff -- already size-capped, see [`ChangeReport`];
    /// it is `None` for every tool that does not modify a file, which is why this defaults to delegating and reporting
    /// nothing: existing tools and plugins are unaffected.
    ///
    /// A tool that does override this must still do exactly what `execute`
    /// does. If it cannot capture the change (an unreadable previous version,
    /// say) it returns `None` rather than guessing. [`ChangeReport`] is
    /// already size-capped, so nothing downstream holds a large file's text.
    fn execute_reporting_change(
        &self,
        input: &serde_json::Value,
        permissions: Option<&PermissionSet>,
        ctx: &SessionContext,
        progress: Option<ProgressSink<'_>>,
    ) -> Result<(serde_json::Value, Option<ChangeReport>), Box<dyn std::error::Error + Send + Sync>>
    {
        self.execute_with_progress(input, permissions, ctx, progress).map(|v| (v, None))
    }
}

#[derive(Error, Debug)]
pub enum ToolError {
    #[error("Tool execution failed: {0}")]
    ExecutionError(String),

    #[error("Invalid tool input: {0}")]
    InvalidInput(String),

    #[error("Tool not found: {0}")]
    ToolNotFound(String),

    #[error("JSON serialization error: {0}")]
    JsonError(#[from] serde_json::Error),

    #[error("Regex compilation error: {0}")]
    RegexError(#[from] grep_regex::Error),
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ToolInput {
    pub name: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ToolOutput {
    pub success: bool,
    pub result: serde_json::Value,
    pub error: Option<String>,
}

pub mod background;
pub mod cancel;
pub mod client_tools;
pub mod code_mode_prompt;
pub mod file_change;
mod file_lock;
pub mod hooks_config;
pub mod hooks_engine;
pub mod mcp_client;
pub mod mcp_config;
pub mod oom;
mod path_hint;
pub mod permission_prompt;
pub mod plugin_content;
pub mod plugins_config;
pub mod process_group;
pub mod tools;
pub mod user_prompt;

pub use client_tools::{
    CANONICAL_CLIENT_TOOLS, CanonicalClientTool, ClientCapabilityGate, ClientExtTool,
    ClientToolInvoker, canonical_client_tool, canonical_client_tool_schema, parse_client_ext_tools,
};
pub use code_mode_prompt::{
    MAX_OUTPUT_BYTES, MAX_SECONDS, MAX_TOOL_CALLS, code_exec_guidance, code_exec_tool_description,
    code_exec_tool_schema, js_name, with_code_exec_guidance,
};
pub use file_change::{
    ChangeRecorder, ChangeReport, FileChange, MAX_DIFF_SIDE_BYTES, PreImage, pre_image,
};
pub use mcp_client::{McpClientManager, McpClientProvider, McpError, McpToolInfo};
pub use mcp_config::{
    McpConfigError, McpConfigSource, McpServerConfig, McpServerWithSource, McpServersConfig,
    McpTransport,
};
pub use permission_prompt::{
    AutoApprovingNullPrompter, AutoApprovingPrompter, NullPermissionPrompter,
    PLAN_MODE_DENY_REASON, PermissionPrompter, PromptDecision, PromptedCall, ResolvedPermission,
    SessionPermissionOverlay, resolve_permission, resolve_permission_with_mode,
};
pub use tools::claude::{ReportFindingsTool, SkillTool};
pub use tools::directory::{DirectoryCreateTool, DirectoryListTool};
pub use tools::file::{FileGrepTool, FileInfoTool, FileReadTool, FileSearchTool, FileWriteTool};
pub use tools::file_ops::{
    FileAppendTool, FileCopyTool, FileDeleteTool, FileEditTool, FileExistsTool, FileGlobTool,
    FileMoveTool,
};
pub use tools::media::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_DIMENSION_PX, MediaReadTool, cap_media_content,
    validate_and_cap_tool_media,
};
pub use tools::plugin_tools::{AgentTool, CommandTool};
pub use tools::script::ScriptExecTool;
pub use tools::shell::ShellExecTool;
pub use tools::web::{WebCrawlTool, WebDownloadTool, WebFetchTool};
pub use user_prompt::{UserAnswer, UserPrompter};

#[derive(Default)]
pub struct ToolRegistry {
    // BTreeMap (not HashMap) so iteration order is sorted and deterministic.
    // The `tools` array sent to the LLM is part of the provider's cached
    // prefix; a nondeterministic order would make otherwise-identical requests
    // differ between turns and break prompt/prefix caching.
    tools: std::collections::BTreeMap<String, Box<dyn Tool + Sync + Send>>,
    permissions: Option<PermissionSet>,
    canonicalize_paths: bool,
    /// File changes made by tools run through this registry, held until the
    /// call's completion is announced. See [`ChangeRecorder`].
    changes: std::sync::Arc<ChangeRecorder>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: std::collections::BTreeMap::new(),
            changes: std::sync::Arc::default(),
            permissions: None,
            canonicalize_paths: false,
        }
    }

    pub fn set_permissions(&mut self, permissions: PermissionSet) {
        self.permissions = Some(permissions);
    }

    /// Enables opt-in symlink-aware permission checking.
    ///
    /// When enabled, after a declared `FsRead`/`FsWrite` permission passes the
    /// normal lexical check, an **existing** path is additionally canonicalized
    /// (resolving symlinks) and the resolved target is re-checked against the
    /// policy. This closes the gap where a symlink on an allowed path resolves
    /// to a file outside the allowed set at open time. Disabled by default:
    /// the lexical contract is unchanged, and non-existent write targets (which
    /// cannot be canonicalized) are never blocked by this check.
    pub fn set_canonicalize_paths(&mut self, enabled: bool) {
        self.canonicalize_paths = enabled;
    }

    pub fn register<T: Tool + Sync + Send + 'static>(&mut self, name: &str, tool: T) {
        self.tools.insert(name.to_string(), Box::new(tool));
    }

    pub fn get(&self, name: &str) -> Option<&(dyn Tool + Sync + Send)> {
        self.tools.get(name).map(|tool| tool.as_ref())
    }

    /// Returns the registered tool names in sorted (deterministic) order.
    ///
    /// Backed by a `BTreeMap`, iteration is already key-ordered — no per-call
    /// sort needed. A stable order keeps the `tools` array in the LLM request
    /// byte-identical across turns, which provider prompt/prefix caching
    /// depends on.
    pub fn list(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// Checks permissions for `name` against `input`, then executes the tool.
    ///
    /// Equivalent to [`execute_checked_with`](Self::execute_checked_with) with
    /// `None`, i.e. the registry's own configured policy and the opt-in
    /// allow-all bypass when no policy is set (backward compatible).
    pub fn execute_checked(
        &self,
        name: &str,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.execute_checked_with(name, input, None, ctx)
    }

    /// Like [`execute_checked`](Self::execute_checked) but the authorization
    /// check runs against a caller-supplied `check_set` when provided.
    ///
    /// - `check_set = None`: check against the registry's configured policy with
    ///   the opt-in allow-all bypass (identical to the historical
    ///   `execute_checked`).
    /// - `check_set = Some(set)`: enforce strictly against `set` (no bypass).
    ///   Used by the ask-permission flow to authorize a call against an
    ///   effective set built from the per-session grants.
    ///
    /// In both cases `execute_with_permissions` receives the registry's own
    /// `self.permissions`, so recursive tools (`file_grep`, `file_glob`) keep
    /// subtracting explicitly-denied sub-paths via the configured deny list.
    pub fn execute_checked_with(
        &self,
        name: &str,
        input: &serde_json::Value,
        check_set: Option<&PermissionSet>,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.execute_checked_with_progress(name, input, check_set, ctx, None)
    }

    /// Like [`execute_checked_with`](Self::execute_checked_with) but also
    /// threads an optional [`ProgressSink`] through to the tool, which it may
    /// call zero or more times before returning to report live progress
    /// (e.g. `web_crawl`'s fetched/pending counts). `progress = None` behaves
    /// identically to `execute_checked_with`.
    pub fn execute_checked_with_progress(
        &self,
        name: &str,
        input: &serde_json::Value,
        check_set: Option<&PermissionSet>,
        ctx: &SessionContext,
        progress: Option<ProgressSink<'_>>,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.execute_checked_detailed(name, input, check_set, ctx, progress).map(|(value, _)| value)
    }

    /// Like [`execute_checked_with_progress`](Self::execute_checked_with_progress)
    /// but also returns the [`ChangeReport`] a file-modifying tool made, if any.
    ///
    /// This is the one place a tool is authorized and run; the other
    /// `execute_checked*` methods wrap it and drop the change, so the checks a
    /// call goes through are the same whichever entry point a caller uses. The
    /// JSON half of the result is identical to what they return.
    pub fn execute_checked_detailed(
        &self,
        name: &str,
        input: &serde_json::Value,
        check_set: Option<&PermissionSet>,
        ctx: &SessionContext,
        progress: Option<ProgressSink<'_>>,
    ) -> Result<(serde_json::Value, Option<ChangeReport>), Box<dyn std::error::Error + Send + Sync>>
    {
        let tool = self.get(name).ok_or_else(|| {
            Box::new(ToolError::ToolNotFound(name.to_string()))
                as Box<dyn std::error::Error + Send + Sync>
        })?;
        self.check_tool_permissions_with(name, input, check_set, ctx)
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
        // With reporting off the tool runs exactly as it always did: nothing is
        // read before a write, so the feature costs nothing when unused.
        let hinted = |e| self.with_path_hint(name, input, check_set, ctx, e);
        if !self.changes.is_enabled() {
            let value = tool
                .execute_with_progress(input, self.permissions.as_ref(), ctx, progress)
                .map_err(hinted)?;
            return Ok((value, None));
        }
        let (value, change) = tool
            .execute_reporting_change(input, self.permissions.as_ref(), ctx, progress)
            .map_err(hinted)?;
        // Recorded here, in the one place every execution path runs a tool, so
        // the callers (aisdk's inline pass, the hooks path, the ask path) need
        // no knowledge of it. Held for whoever announces the call's completion.
        if let Some(report) = &change {
            self.changes.record(&ctx.session_id.0, name, input, report.clone());
        }
        Ok((value, change))
    }

    /// Says what to try next when a file tool failed because of the path it was
    /// given (see [`path_hint`]). Suggestions are limited to files the same
    /// policy would let the caller read.
    fn with_path_hint(
        &self,
        name: &str,
        input: &serde_json::Value,
        check_set: Option<&PermissionSet>,
        ctx: &SessionContext,
        error: Box<dyn std::error::Error + Send + Sync>,
    ) -> Box<dyn std::error::Error + Send + Sync> {
        const TOOLS: &[&str] =
            &["file_read", "file_search", "file_edit", "file_info", "media_read"];
        let (Some(ToolError::ExecutionError(message)), Some(path)) =
            (error.downcast_ref::<ToolError>(), input["path"].as_str())
        else {
            return error;
        };
        if !TOOLS.contains(&name) {
            return error;
        }
        let policy = check_set.or(self.permissions.as_ref());
        let readable = |found: &std::path::Path| {
            let perm = Permission::FsRead(normalize_path_lexically(&found.to_string_lossy()));
            policy.is_none_or(|p| {
                p.check(&perm).is_ok()
                    && canonicalize_fs_permission(&perm)
                        .filter(|_| self.canonicalize_paths)
                        .is_none_or(|resolved| p.check(&resolved).is_ok())
            })
        };
        match path_hint::hint(&resolve_path(ctx, path), &ctx.cwd, readable) {
            Some(hint) => Box::new(ToolError::ExecutionError(format!("{message}.{hint}"))),
            None => error,
        }
    }

    /// The file changes this registry's tools have made and not yet had
    /// announced.
    pub fn changes(&self) -> &std::sync::Arc<ChangeRecorder> {
        &self.changes
    }

    /// Returns the permissions a tool requires for `input`, or an empty vec when
    /// the tool is unknown. Drives ask-mode classification before execution.
    ///
    /// `ctx` is required (not optional) because a relative path in `input`
    /// (e.g. `file_read`'s `path`, `shell_exec`'s default `cwd`) must be
    /// classified against the *session's* working directory
    /// (`ctx.cwd`) -- not the agent process's own `std::env::current_dir()`,
    /// which is shared across every session in one resident process. See
    /// `Tool::required_permissions`'s own doc for the same rationale at the
    /// per-tool level.
    pub fn required_permissions(
        &self,
        name: &str,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Vec<Permission> {
        self.get(name).map(|t| t.required_permissions(input, ctx)).unwrap_or_default()
    }

    /// Generates a markdown-formatted documentation string describing all
    /// registered tools with their parameters. Injected into the system prompt
    /// so the LLM sees detailed tool usage docs (adds body size for gate).
    pub fn generate_tool_documentation(&self) -> String {
        let mut doc = String::from("## Available Tools\n\n");
        doc.push_str("The following tools are available. Prefer dedicated tools over shell equivalents: use `file_read` instead of `cat`, `file_grep` instead of `grep`, `file_glob` instead of `find`.\n\n");
        let mut names: Vec<String> = self.list();
        names.sort();
        for name in &names {
            if let Some(tool) = self.get(name) {
                doc.push_str(&format!("### {}\n", tool.name()));
                doc.push_str(&format!("{}\n\n", tool.description()));
                let schema = tool.schema_with_timeout();
                if let Some(props) =
                    schema.as_object().and_then(|s| s.get("properties")).and_then(|p| p.as_object())
                {
                    doc.push_str("Parameters:\n");
                    let required: Vec<&str> = schema
                        .as_object()
                        .and_then(|s| s.get("required"))
                        .and_then(|r| r.as_array())
                        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                        .unwrap_or_default();
                    for (pname, pdef) in props {
                        let ptype = pdef
                            .as_object()
                            .and_then(|p| p.get("type"))
                            .and_then(|t| t.as_str())
                            .unwrap_or("string");
                        let pdesc = pdef
                            .as_object()
                            .and_then(|p| p.get("description"))
                            .and_then(|d| d.as_str())
                            .unwrap_or("");
                        let req_mark =
                            if required.contains(&pname.as_str()) { " *(required)*" } else { "" };
                        doc.push_str(&format!("- `{pname}`: {ptype}{req_mark} — {pdesc}\n"));
                    }
                    doc.push('\n');
                }
            }
        }
        doc
    }

    /// Backward-compatible public check entry point: checks `name`/`input`
    /// against the registry's configured policy (with the opt-in allow-all
    /// bypass).
    pub fn check_tool_permissions(
        &self,
        name: &str,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<(), PermissionError> {
        self.check_tool_permissions_with(name, input, None, ctx)
    }

    /// Core permission check. When `check_set` is `Some`, enforces strictly
    /// against it; when `None`, uses the registry's configured policy and the
    /// opt-in allow-all bypass (no policy configured -> allow). Applies the
    /// opt-in symlink canonicalization re-check against the same set.
    fn check_tool_permissions_with(
        &self,
        name: &str,
        input: &serde_json::Value,
        check_set: Option<&PermissionSet>,
        ctx: &SessionContext,
    ) -> Result<(), PermissionError> {
        let tool = self
            .get(name)
            .ok_or_else(|| PermissionError::Denied(format!("Tool not found: {}", name)))?;

        let required_permissions = tool.required_permissions(input, ctx);
        if required_permissions.is_empty() {
            return Ok(());
        }

        let permissions = match check_set {
            Some(p) => p,
            None => match self.permissions.as_ref() {
                Some(p) => p,
                None => return Ok(()),
            },
        };

        for perm in required_permissions {
            permissions.check(&perm)?;
            if self.canonicalize_paths
                && let Some(resolved) = canonicalize_fs_permission(&perm)
            {
                permissions.check(&resolved)?;
            }
        }

        Ok(())
    }
}

/// Tool name surfaced to the LLM for the clarifying-question tool.
pub const ASK_USER_TOOL_NAME: &str = "ask_user";
/// Tool name surfaced to the LLM for the ordered-plan tool.
pub const PLAN_TOOL_NAME: &str = "plan";
/// Tool name surfaced to the LLM for the self-compaction tool.
pub const COMPACT_TOOL_NAME: &str = "compact";
/// Tool name surfaced to the LLM for the delayed-wakeup tool.
pub const SCHEDULE_WAKEUP_TOOL_NAME: &str = "schedule_wakeup";
/// Tool name surfaced to the LLM for the background website-crawl tool.
pub const WEB_CRAWL_TOOL_NAME: &str = "web_crawl";
/// Tool name surfaced to the LLM for the session-metadata-update tool.
/// Named after ACP's own `SessionInfoUpdate` type (the `session/update`
/// notification variant this tool ultimately triggers), not `session_update`
/// (too easily confused with the generic `session/update` notification
/// method itself, which covers far more than metadata).
pub const SESSION_INFO_UPDATE_TOOL_NAME: &str = "session_info_update";
/// Tool name surfaced to the LLM for spawning a persisted, backgrounded
/// sub-session ("delegation") that runs its own multi-turn tool-calling
/// loop.
pub const DELEGATE_TOOL_NAME: &str = "delegate";
/// Tool name surfaced to the LLM for inspecting a delegation's current state
/// and, optionally, sending it a follow-up message -- the model-invocable
/// counterpart to the human-facing `/delegate <id>` slash command.
pub const DELEGATION_CHECK_TOOL_NAME: &str = "delegation_check";
/// Tool name surfaced to the LLM for running a script that composes other tool calls.
pub const CODE_EXEC_TOOL_NAME: &str = "code_exec";
/// Reaches the tools that are not in the model's list; see `tools.mode` in the configuration.
pub const USE_TOOL_NAME: &str = "use_tool";
/// Stops a background task of the session.
pub const TASK_STOP_TOOL_NAME: &str = "task_stop";
/// Tool name for listing remembered outbound ACP peers. See `docs/agent-peers.md`.
pub const AGENT_PEERS_TOOL_NAME: &str = "agent_peers";
/// Not offered to the model until the dial exists. The schema is fixed now.
pub const AGENT_OPEN_TOOL_NAME: &str = "agent_open";
/// Manage sessions on an already connected ACP peer.
pub const AGENT_SESSION_TOOL_NAME: &str = "agent_session";
/// Send a literal prompt to an already connected ACP peer.
pub const AGENT_PROMPT_TOOL_NAME: &str = "agent_prompt";
/// Discover local active sessions owned by the current identity.
pub const SESSION_LIST_TOOL_NAME: &str = "session_list";
/// Send a message to another session in this Drift process.
pub const PROMPT_TOOL_NAME: &str = "prompt";

/// Not offered to the model until the dial exists. The schema is fixed now.
pub const AGENT_CLOSE_TOOL_NAME: &str = "agent_close";

/// True for tools intercepted in the loop rather than run through the normal
/// synchronous `ToolRegistry` dispatch path. Most of these (`ask_user`,
/// `plan`, `compact`, `schedule_wakeup`, `session_info_update`) are
/// schema-only and have no `ToolRegistry` entry at all. `web_crawl` is the
/// exception: it stays registered in the `ToolRegistry` as before (so its
/// normal permission checks and schema still apply), but is intercepted here
/// so its actual execution can be spawned in the background instead of
/// blocking the turn.
pub fn is_special_tool(name: &str) -> bool {
    name == ASK_USER_TOOL_NAME
        || name == PLAN_TOOL_NAME
        || name == COMPACT_TOOL_NAME
        || name == SCHEDULE_WAKEUP_TOOL_NAME
        || name == WEB_CRAWL_TOOL_NAME
        || name == SESSION_INFO_UPDATE_TOOL_NAME
        || name == DELEGATE_TOOL_NAME
        || name == DELEGATION_CHECK_TOOL_NAME
        || name == CODE_EXEC_TOOL_NAME
        || name == USE_TOOL_NAME
        || name == TASK_STOP_TOOL_NAME
        || name == AGENT_PEERS_TOOL_NAME
        || name == AGENT_OPEN_TOOL_NAME
        || name == AGENT_SESSION_TOOL_NAME
        || name == AGENT_PROMPT_TOOL_NAME
        || name == SESSION_LIST_TOOL_NAME
        || name == PROMPT_TOOL_NAME
        || name == AGENT_CLOSE_TOOL_NAME
}

/// `groups` names the tools that can be reached, one group per line.
pub fn use_tool_description(groups: &str) -> String {
    format!(
        "Use a tool that is not in your tool list. The tools below exist and work; only their \
         definitions are left out to save space.\n\
         1. `use_tool({{\"name\": \"<tool>\"}})` returns the tool's description and parameters. Do \
         this once per tool, unless you already have the definition in this conversation.\n\
         2. `use_tool({{\"name\": \"<tool>\", \"arguments\": {{...}}}})` runs it, with `arguments` \
         as the parameters say. The answer, permissions and approvals are those of the tool itself.\n\
         `name` can also be a group, which lists its tools; without a name you get every group as \
         it is now. Prefer a tool of your own list when it does the job.\n\
         {groups}"
    )
}

pub fn use_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "description": "The tool, or a group of tools." },
            "arguments": {
                "type": "object",
                "description": "The tool's parameters. Leave out to get its definition instead of running it.",
                "additionalProperties": true
            }
        },
        "additionalProperties": false
    })
}

pub fn compact_tool_description() -> &'static str {
    "Summarize older conversation messages to free up context. Use when the \
     conversation has grown long and earlier turns are no longer needed \
     verbatim. Recent messages are preserved; older ones are replaced by a \
     single summary. Takes no arguments."
}

pub fn compact_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

pub fn ask_user_tool_description() -> &'static str {
    "Ask the user a clarifying question when a decision is ambiguous or you lack \
     information only the user has. Provide 2-4 concrete options. The result may \
     include an 'extra' field: free-text the user chose to add alongside their \
     selected option (e.g. a caveat or additional detail) -- read it when present, \
     it is not always empty."
}

pub fn ask_user_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "question": { "type": "string", "description": "The question to ask." },
            "options": {
                "type": "array",
                "items": { "type": "string" },
                "description": "2-4 answer choices."
            }
        },
        "required": ["question", "options"],
        "additionalProperties": false
    })
}

pub fn plan_tool_description() -> &'static str {
    "Manage an ordered task plan. Use 'add' to create items, 'update' to change \
     content/status/order, 'close' to mark done, 'list' to read the current plan. \
     'add'/'update'/'close' return only the single affected item (with its full \
     content); use 'list' to read every item."
}

pub fn plan_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "op": { "type": "string", "enum": ["add", "update", "close", "list"] },
            "id": { "type": "integer", "description": "Item id (update/close)." },
            "content": { "type": "string", "description": "Item text (add/update)." },
            "order": { "type": "integer", "description": "Explicit order (add/update)." },
            "status": { "type": "string", "enum": ["open", "in_progress", "closed"] }
        },
        "required": ["op"],
        "additionalProperties": false
    })
}

pub fn schedule_wakeup_tool_description() -> &'static str {
    "Schedule when to resume work: sleeps in the background until the \
     requested time, then re-injects `prompt` as a new user turn in this \
     same session and continues automatically. Use for autonomous loop \
     pacing, polling for external state (a CI run, a deploy, a remote \
     queue), and reminders. \
     Do NOT schedule a short-interval wakeup to poll for background work you \
     started with a tool that reports completion on its own — you're already \
     re-invoked when that work finishes, so polling wastes a cycle. \
     Provide exactly ONE of:\n\
     - `delay_seconds`: relative, in [60, 86400] seconds (1 minute to 1 day).\n\
     - `wakeup_at`: an absolute RFC 3339 timestamp at least 60 seconds in \
       the future (no upper bound — use this for \"remind me next Tuesday\" \
       style requests `delay_seconds`' 1-day cap can't express).\n\
     Use the same `prompt` text each time so a recurring wakeup keeps \
     repeating the same task; with `wakeup_at` + `recurring`, each \
     subsequent firing keeps the same interval between *targets* (not \
     between the previous firing and now), so the cadence doesn't drift \
     later by however long each turn took to run. Returns a `task_id`: the \
     wakeup is listed under `/task` and the user can stop it (including a \
     recurring chain) with `/task cancel <task_id>`.\n\
     A recurring wakeup for this session whose interval matches one that is \
     already running does NOT start a second chain: your prompt is merged \
     into the existing one (the result reports \
     `merged_into_existing: true`), and every prompt merged into a chain is \
     injected together when it next fires. So re-calling this each turn to \
     \"keep the loop alive\" is harmless -- it will not multiply wakeups -- \
     but it is also unnecessary: one recurring call keeps ticking on its own."
}

pub fn schedule_wakeup_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "delay_seconds": {
                "type": "number",
                "description": "Seconds from now to wake up. Clamped to [60, 86400] (1 minute to 1 day). Mutually exclusive with wakeup_at — provide exactly one."
            },
            "wakeup_at": {
                "type": "string",
                "description": "Absolute RFC 3339 timestamp to wake up at, at least 60 seconds in the future (no upper bound). Mutually exclusive with delay_seconds — provide exactly one."
            },
            "reason": {
                "type": "string",
                "description": "One short sentence explaining the chosen time. Shown to the user."
            },
            "prompt": {
                "type": "string",
                "description": "The message to inject as a new user turn when the wakeup fires."
            },
            "recurring": {
                "type": "boolean",
                "description": "Whether to reschedule again after firing (default false). With wakeup_at, each subsequent firing keeps the same interval between targets."
            }
        },
        "required": ["reason", "prompt"],
        "additionalProperties": false
    })
}

pub fn session_info_update_tool_description() -> &'static str {
    "Update this session's metadata visible to the client -- currently its \
     title. Call this once you understand what the session/task is about \
     (e.g. after reading the user's first request), so the client can show \
     a meaningful session name instead of a generic placeholder. Safe to \
     call again later if the focus of the session changes significantly. \
     Omit a field to leave it unchanged."
}

pub fn session_info_update_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "title": {
                "type": "string",
                "description": "Short human-readable title summarizing this session, e.g. \"Fix login redirect bug\". Keep it concise (a few words to a short phrase)."
            }
        },
        "additionalProperties": false
    })
}

pub fn delegate_tool_description() -> &'static str {
    "Delegate a task to a new sub-agent session that runs in the background \\
     with its own full multi-turn tool-calling loop, so this turn is not \\
     blocked waiting for it. The sub-session is persisted (not deleted when \\
     it finishes) and inherits this session's own provider and effective \\
     permission mode unless a different one is named. Returns a delegation \\
     id immediately; use `/delegate <id>` to check on or attach to it, or \\
     `/delegate` (no arguments) to list every delegation this session has \\
     started."
}

pub fn delegate_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "prompt": {
                "type": "string",
                "description": "The task to hand off. Written as a complete, self-contained instruction -- the sub-session starts with no context beyond this prompt."
            },
            "provider": {
                "type": "string",
                "description": "Optional named provider from config.yaml's providers: map (resolved the same way as this server's own startup provider selection). Omit to inherit this session's own current provider."
            },
            "permission_mode": {
                "type": "string",
                "enum": ["enforce", "ask", "plan", "auto_approve", "bypass"],
                "description": "Optional permission mode override for the delegation's own sub-session (same values as /mode). Omit to inherit this session's own current effective mode -- e.g. a delegate call made from a bypass or auto_approve session runs its sub-session in that same mode by default, rather than always falling back to the server's own configured default. 'ask' is downgraded to 'auto_approve' automatically since a delegation has no live client to interactively prompt."
            }
        },
        "required": ["prompt"],
        "additionalProperties": false
    })
}

pub fn delegation_check_tool_description() -> &'static str {
    "Inspect a delegation started by the `delegate` tool: its status \
     (running/completed/failed/cancelled), its own summary/output so far, \
     and -- if `message` is given -- send it a follow-up message instead of \
     just reading its state. A completed delegation's own final result is \
     already appended to this conversation automatically when it finishes, \
     so this tool is for checking on one that is still running, or for \
     answering a question / redirecting one mid-task. Sending a message to \
     a delegation that has already finished reports that clearly rather \
     than silently doing nothing -- check `status` first if unsure."
}

pub fn delegation_check_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "id": {
                "type": "string",
                "description": "The delegation id returned by the `delegate` tool call that started it (e.g. \"1\")."
            },
            "message": {
                "type": "string",
                "description": "Optional follow-up message to send into the delegation's own conversation -- e.g. answering a question it raised, or redirecting its task. Omit to only read its current state without sending anything."
            }
        },
        "required": ["id"],
        "additionalProperties": false
    })
}

pub fn agent_peers_tool_description() -> &'static str {
    "List remembered outbound ACP peers. Each entry has agent_key, description, \
     address, port, tls, auth, last_used, and connected, attached_sessions, and negotiated capabilities when connected. Credentials are never \
     included. Takes no arguments."
}

pub fn agent_peers_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

pub fn agent_open_tool_description() -> &'static str {
    "Open an ACP connection to another drift at address and port. auth is \
     token, password, google, github, or gitlab. The user authenticates in \
     the client; do not ask for, accept, or repeat a secret. description is \
     a short label, never a credential. Initializes ACP and returns agent_key; never creates a session."
}

pub fn agent_open_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "address": {
                "type": "string",
                "description": "Hostname or IP. No scheme, userinfo, or path. Wrap IPv6 in brackets."
            },
            "port": {
                "type": "integer",
                "minimum": 1,
                "maximum": 65535
            },
            "auth": {
                "type": "string",
                "enum": ["token", "password", "google", "github", "gitlab"]
            },
            "tls": {
                "type": "boolean",
                "description": "Use wss. Defaults off for loopback and on otherwise."
            },
            "description": {
                "type": "string",
                "description": "Short label for this peer. Do not put a secret here."
            },
            "proxy": {
                "type": "string",
                "description": "Optional HTTP CONNECT proxy URL (e.g. http://127.0.0.1:1080). Omit to use environment proxy settings. Do not put credentials here."
            }
        },
        "required": ["address", "port", "auth"],
        "additionalProperties": false
    })
}

pub fn task_stop_tool_description() -> &'static str {
    "Stop a background task of this session, by the task_id it was started with: a command, a \
     script, an emitter, a crawl or a scheduled wakeup. What it has not sent yet is dropped."
}
pub fn task_stop_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": { "task_id": { "type": "string" } },
        "required": ["task_id"],
        "additionalProperties": false
    })
}
pub fn session_list_tool_description() -> &'static str {
    "List accessible active sessions in this Drift process, including session_id, title, cwd, running and queue_length. Use prompt to communicate locally."
}
pub fn session_list_tool_schema() -> serde_json::Value {
    serde_json::json!({"type":"object","properties":{},"additionalProperties":false})
}
pub fn prompt_tool_description() -> &'static str {
    "Send a literal prompt to another accessible active session in this process. It is queued without interrupting the target. mode is \"async\" by default: the call returns at once and the reply is added to this conversation when the other session finishes. \"sync\" waits for the reply in the call (cyclic waits are rejected); \"notify\" sends and asks for no reply. A turn started by another agent can only use \"notify\". Use session_list to discover targets. Do not target the current session; use schedule_wakeup instead."
}
pub fn prompt_tool_schema() -> serde_json::Value {
    serde_json::json!({"type":"object","properties":{
        "session_id":{"type":"string"},
        "prompt":{"type":"string"},
        "mode":{"type":"string","enum":["async","sync","notify"]}
    },"required":["session_id","prompt"],"additionalProperties":false})
}
pub fn agent_session_tool_description() -> &'static str {
    "Manage remote ACP sessions using agent_key from agent_open. List sessions (Drift reports active, running, queueLength and connectionCount), create with a remote cwd, attach/detach a live session without restoring or replaying it (Drift ACP extensions _cc.leafai/session/attach and _cc.leafai/session/detach), resume/load by session_id, abort the running turn without clearing pending prompts, close or permanently delete. Explicit attach requires an already active session. Detach leaves the session running. Use agent_prompt to send messages and agent_close to disconnect. Never pass credentials."
}

pub fn agent_session_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type":"object",
        "properties":{
            "agent_key":{"type":"string"},
            "action":{"type":"string","enum":["list","new","attach","detach","resume","load","abort","close","delete"],"description":"attach/detach do not restore, replay, close or abort the session. resume restores if needed; load replays history. abort affects only the executing turn."},
            "session_id":{"type":"string","description":"Required for attach, detach, resume, load, abort, close and delete. Use sessionId from list or session_id from new."},
            "cwd":{"type":"string","description":"Remote absolute working directory; required for new, optional exact filter for list."},
            "cursor":{"type":"string","description":"Optional pagination cursor for list."},
            "state":{"type":"string","enum":["all","active","running"],"description":"Optional list filter; active includes idle in-memory sessions. Runtime metadata requires Drift."}
        },
        "required":["agent_key","action"],
        "additionalProperties":false
    })
}

pub fn agent_prompt_tool_description() -> &'static str {
    "Send a literal prompt to a remote ACP session using agent_key from agent_open and session_id from agent_session. Automatically attaches an active session or resumes a persisted session; never creates one. On queue-capable Drift peers the prompt is queued without interrupting the target. mode is \"async\" by default: the call returns at once and the reply is added to this conversation when the peer finishes. \"sync\" waits for the reply in the call; \"notify\" sends and asks for no reply, and needs a queue-capable peer. A turn started by another agent can only use \"notify\". Use prompt for local sessions. Never pass credentials."
}

pub fn agent_prompt_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type":"object",
        "properties":{
            "agent_key":{"type":"string"},
            "session_id":{"type":"string"},
            "prompt":{"type":"string"},
            "mode":{"type":"string","enum":["async","sync","notify"],"description":"async (default): the reply arrives later. sync: wait for it. notify: no reply."}
        },
        "required":["agent_key","session_id","prompt"],
        "additionalProperties":false
    })
}

pub fn agent_close_tool_description() -> &'static str {
    "Close the live connection for agent_key and drop any in-memory credential. \
     The remembered peer, OAuth refresh token and remote sessions are kept."
}

pub fn agent_close_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "agent_key": { "type": "string" }
        },
        "required": ["agent_key"],
        "additionalProperties": false
    })
}

/// Returns the canonicalized form of an `FsRead`/`FsWrite` permission when the
/// path exists and resolves to a *different* location (i.e. a symlink is
/// involved). Returns `None` for non-fs permissions, non-existent paths, or
/// paths that already equal their canonical form — in those cases there is
/// nothing extra to re-check.
fn canonicalize_fs_permission(perm: &Permission) -> Option<Permission> {
    let (path, is_read) = match perm {
        Permission::FsRead(p) => (p, true),
        Permission::FsWrite(p) => (p, false),
        _ => return None,
    };
    let canonical = std::fs::canonicalize(path).ok()?;
    let canonical_str = canonical.to_string_lossy().into_owned();
    if canonical_str == *path {
        return None;
    }
    Some(if is_read {
        Permission::FsRead(canonical_str)
    } else {
        Permission::FsWrite(canonical_str)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fs_perm_normalizes_traversal() {
        let input = serde_json::json!({"path": "/allowed/../etc/passwd"});
        let perms = fs_read_perm(&input, "path", &SessionContext::test());
        assert_eq!(perms, vec![Permission::FsRead("/etc/passwd".to_string())]);

        // An allow rule scoped to /allowed must NOT be defeated by the
        // traversal: the normalized target is /etc/passwd, which the rule does
        // not grant.
        let set = PermissionSet::from_allowed_patterns(["fs:read:/allowed/*"]);
        assert!(set.check(&perms[0]).is_err());
    }

    #[test]
    fn test_fs_perm_normalizes_dot_segments() {
        let input = serde_json::json!({"dest": "/data/./sub/./file.txt"});
        let perms = fs_write_perm(&input, "dest", &SessionContext::test());
        assert_eq!(perms, vec![Permission::FsWrite("/data/sub/file.txt".to_string())]);
    }

    struct NoTimeoutTool;
    impl Tool for NoTimeoutTool {
        fn name(&self) -> &str {
            "no_timeout_tool"
        }
        fn description(&self) -> &str {
            "a tool with no timeout_secs of its own"
        }
        fn parameters_schema(&self) -> schemars::Schema {
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
                "additionalProperties": false
            }))
            .unwrap()
        }
        fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            Ok(serde_json::json!({}))
        }
    }

    #[test]
    fn schema_with_timeout_injects_timeout_secs_for_a_tool_without_its_own() {
        let schema = NoTimeoutTool.schema_with_timeout();
        let props = schema.as_object().unwrap().get("properties").unwrap().as_object().unwrap();
        assert!(props.contains_key("path"), "existing properties must survive: {schema:?}");
        assert!(props.contains_key("timeout_secs"), "timeout_secs must be injected: {schema:?}");
        assert_eq!(props["timeout_secs"]["type"], "integer");
        // Not required: adding it must not force every call to specify it.
        let required = schema.as_object().unwrap().get("required").unwrap().as_array().unwrap();
        assert!(!required.iter().any(|v| v == "timeout_secs"));
    }

    #[test]
    fn schema_with_timeout_leaves_a_tool_s_own_timeout_secs_untouched() {
        // shell_exec already declares timeout_secs with its own,
        // tool-specific description; injection must not clobber it.
        let schema = crate::tools::shell::ShellExecTool.schema_with_timeout();
        let props = schema.as_object().unwrap().get("properties").unwrap().as_object().unwrap();
        let desc = props["timeout_secs"]["description"].as_str().unwrap();
        assert!(
            desc.contains("120"),
            "shell_exec's own timeout_secs description must survive, got: {desc}"
        );
    }

    #[test]
    fn inject_generic_timeout_secs_handles_a_schema_with_no_properties_object() {
        // A schema with no `properties` at all (e.g. the trait's own
        // default `{"type": "object", "additionalProperties": true}`) must
        // not panic and must still gain a usable timeout_secs property.
        let schema: schemars::Schema =
            serde_json::from_value(serde_json::json!({ "type": "object" })).unwrap();
        let result = inject_generic_timeout_secs(schema);
        let props = result.as_object().unwrap().get("properties").unwrap().as_object().unwrap();
        assert!(props.contains_key("timeout_secs"));
    }

    #[test]
    fn test_tool_registry_register_and_get() {
        let mut registry = ToolRegistry::new();

        struct MockTool;
        impl Tool for MockTool {
            fn name(&self) -> &str {
                "mock"
            }
            fn description(&self) -> &str {
                "A mock tool"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("result"))
            }
        }

        registry.register("mock_tool", MockTool);
        assert!(registry.get("mock_tool").is_some());
    }

    #[test]
    fn test_tool_registry_get_nonexistent() {
        let registry = ToolRegistry::new();
        assert!(registry.get("nonexistent").is_none());
    }

    #[test]
    fn test_tool_registry_list() {
        let mut registry = ToolRegistry::new();

        struct MockTool1;
        impl Tool for MockTool1 {
            fn name(&self) -> &str {
                "mock1"
            }
            fn description(&self) -> &str {
                "Mock 1"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("result"))
            }
        }

        struct MockTool2;
        impl Tool for MockTool2 {
            fn name(&self) -> &str {
                "mock2"
            }
            fn description(&self) -> &str {
                "Mock 2"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("result"))
            }
        }

        registry.register("tool1", MockTool1);
        registry.register("tool2", MockTool2);

        let tools = registry.list();
        assert_eq!(tools.len(), 2);
        assert!(tools.contains(&"tool1".to_string()));
        assert!(tools.contains(&"tool2".to_string()));
    }

    #[test]
    fn test_tool_registry_default() {
        let registry = ToolRegistry::default();
        assert!(registry.list().is_empty());
    }

    #[test]
    fn test_tool_registry_get_returns_dyn_tool_ref() {
        let mut registry = ToolRegistry::new();

        struct MockTool;
        impl Tool for MockTool {
            fn name(&self) -> &str {
                "mock"
            }
            fn description(&self) -> &str {
                "A mock tool"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("result"))
            }
        }

        registry.register("mock_tool", MockTool);
        let tool = registry.get("mock_tool").expect("Tool should exist");
        assert_eq!(tool.name(), "mock");
        let result = tool.execute(&serde_json::json!({}), &SessionContext::test()).unwrap();
        assert_eq!(result, serde_json::json!("result"));
    }

    #[test]
    fn test_tool_input_serialization() {
        let input = ToolInput {
            name: "test_tool".to_string(),
            parameters: serde_json::json!({"key": "value"}),
        };

        let json = serde_json::to_string(&input).unwrap();
        let deserialized: ToolInput = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.name, "test_tool");
        assert_eq!(deserialized.parameters["key"], "value");
    }

    #[test]
    fn test_tool_without_required_permissions_passes() {
        let mut registry = ToolRegistry::new();

        struct NoPermTool;
        impl Tool for NoPermTool {
            fn name(&self) -> &str {
                "no_perm"
            }
            fn description(&self) -> &str {
                "No permissions needed"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        registry.register("no_perm_tool", NoPermTool);
        let result = registry.check_tool_permissions(
            "no_perm_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_tool_with_permissions_no_configured_permissions_allows() {
        // Enforcement is opt-in: with no PermissionSet configured the registry
        // is permissive (allow-all), the documented backward-compatible default.
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::FsRead("/tmp/test".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        registry.register("fs_read_tool", FsReadTool);
        let result = registry.check_tool_permissions(
            "fs_read_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_ok(), "absent PermissionSet must allow-all: {:?}", result);
    }

    #[test]
    fn test_tool_with_permissions_allowed_passes() {
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::FsRead("/tmp/test".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        registry.set_permissions(perms);

        registry.register("fs_read_tool", FsReadTool);
        let result = registry.check_tool_permissions(
            "fs_read_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn test_canonicalize_paths_rechecks_symlink_target() {
        use tempfile::tempdir;

        // Canonicalize the base so allowed-path declarations are already in
        // their resolved form (avoids /var -> /private noise on macOS).
        let tmp = tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let allowed = base.join("allowed");
        let secret = base.join("secret");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        let target = secret.join("target.txt");
        std::fs::write(&target, "secret\n").unwrap();

        // A symlink that sits on the allowed path but resolves outside it.
        let escaping = allowed.join("link");
        std::os::unix::fs::symlink(&target, &escaping).unwrap();
        // A symlink that resolves to a sibling still inside the allowed tree.
        let inside_target = allowed.join("real.txt");
        std::fs::write(&inside_target, "ok\n").unwrap();
        let inside_link = allowed.join("inside_link");
        std::os::unix::fs::symlink(&inside_target, &inside_link).unwrap();

        struct PathTool;
        impl Tool for PathTool {
            fn name(&self) -> &str {
                "path_tool"
            }
            fn description(&self) -> &str {
                "reads the path field"
            }
            fn required_permissions(
                &self,
                input: &serde_json::Value,
                ctx: &SessionContext,
            ) -> Vec<Permission> {
                fs_read_perm(input, "path", ctx)
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let make_registry = |canonicalize: bool| {
            let mut registry = ToolRegistry::new();
            registry.register("path_tool", PathTool);
            let mut perms = PermissionSet::new();
            perms.allow(format!("fs:read:{}*", allowed.to_string_lossy()));
            registry.set_permissions(perms);
            registry.set_canonicalize_paths(canonicalize);
            registry
        };

        let escaping_input = serde_json::json!({"path": escaping.to_string_lossy()});
        let inside_input = serde_json::json!({"path": inside_link.to_string_lossy()});

        // Default (lexical) mode: the escaping symlink passes because its
        // declared path is under the allowed prefix.
        assert!(
            make_registry(false)
                .check_tool_permissions("path_tool", &escaping_input, &SessionContext::test())
                .is_ok(),
            "lexical default must keep backward-compatible behavior"
        );

        // Canonicalize mode: the escaping symlink is rejected (resolves outside
        // the allowed tree), while a symlink resolving inside the tree passes.
        let registry = make_registry(true);
        assert!(
            registry
                .check_tool_permissions("path_tool", &escaping_input, &SessionContext::test())
                .is_err(),
            "canonicalize mode must reject a symlink resolving outside the allowed set"
        );
        assert!(
            registry
                .check_tool_permissions("path_tool", &inside_input, &SessionContext::test())
                .is_ok(),
            "canonicalize mode must still allow a symlink resolving inside the allowed set"
        );
    }

    #[test]
    fn test_tool_with_permissions_denied_fails() {
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::FsRead("/etc/passwd".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        perms.deny("fs:read:/etc/*");
        registry.set_permissions(perms);

        registry.register("fs_read_tool", FsReadTool);
        let result = registry.check_tool_permissions(
            "fs_read_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_tool_with_multiple_permissions_all_allowed() {
        let mut registry = ToolRegistry::new();

        struct MultiPermTool;
        impl Tool for MultiPermTool {
            fn name(&self) -> &str {
                "multi_perm"
            }
            fn description(&self) -> &str {
                "Multiple permissions"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![
                    Permission::FsRead("/tmp/file".to_string()),
                    Permission::HttpFetch("https://api.example.com".to_string()),
                ]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        perms.allow("http:fetch:*");
        registry.set_permissions(perms);

        registry.register("multi_perm_tool", MultiPermTool);
        let result = registry.check_tool_permissions(
            "multi_perm_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_tool_with_multiple_permissions_one_denied() {
        let mut registry = ToolRegistry::new();

        struct MultiPermTool;
        impl Tool for MultiPermTool {
            fn name(&self) -> &str {
                "multi_perm"
            }
            fn description(&self) -> &str {
                "Multiple permissions"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![
                    Permission::FsRead("/tmp/file".to_string()),
                    Permission::HttpFetch("https://api.example.com".to_string()),
                ]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        perms.allow("http:fetch:https://trusted.com");
        registry.set_permissions(perms);

        registry.register("multi_perm_tool", MultiPermTool);
        let result = registry.check_tool_permissions(
            "multi_perm_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_tool_permissions_with_wildcard_patterns() {
        let mut registry = ToolRegistry::new();

        struct ShellTool;
        impl Tool for ShellTool {
            fn name(&self) -> &str {
                "shell"
            }
            fn description(&self) -> &str {
                "Shell commands"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::ShellExec("git status".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("shell:exec:git*");
        registry.set_permissions(perms);

        registry.register("shell_tool", ShellTool);
        let result = registry.check_tool_permissions(
            "shell_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_tool_permissions_empty_permission_set_denies_all() {
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::FsRead("/tmp/test".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let perms = PermissionSet::new();
        registry.set_permissions(perms);

        registry.register("fs_read_tool", FsReadTool);
        let result = registry.check_tool_permissions(
            "fs_read_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_check_nonexistent_tool_permissions() {
        let registry = ToolRegistry::new();
        let result = registry.check_tool_permissions(
            "nonexistent",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_llm_chat_permission() {
        let mut registry = ToolRegistry::new();

        struct LlmChatTool;
        impl Tool for LlmChatTool {
            fn name(&self) -> &str {
                "llm_chat"
            }
            fn description(&self) -> &str {
                "LLM Chat"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::LlmChat]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("llm:chat");
        registry.set_permissions(perms);

        registry.register("llm_tool", LlmChatTool);
        let result = registry.check_tool_permissions(
            "llm_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_acp_create_permission() {
        let mut registry = ToolRegistry::new();

        struct AcpCreateTool;
        impl Tool for AcpCreateTool {
            fn name(&self) -> &str {
                "acp_create"
            }
            fn description(&self) -> &str {
                "ACP Create"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::AcpCreate]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("acp:create");
        registry.set_permissions(perms);

        registry.register("acp_tool", AcpCreateTool);
        let result = registry.check_tool_permissions(
            "acp_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_mcp_connect_permission() {
        let mut registry = ToolRegistry::new();

        struct McpConnectTool;
        impl Tool for McpConnectTool {
            fn name(&self) -> &str {
                "mcp_connect"
            }
            fn description(&self) -> &str {
                "MCP Connect"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::McpConnect("trusted-server".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("mcp:connect:trusted-*");
        registry.set_permissions(perms);

        registry.register("mcp_tool", McpConnectTool);
        let result = registry.check_tool_permissions(
            "mcp_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_execute_checked_runs_when_allowed() {
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::FsRead("/tmp/test".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        registry.set_permissions(perms);
        registry.register("fs_read", FsReadTool);

        let result =
            registry.execute_checked("fs_read", &serde_json::json!({}), &SessionContext::test());
        assert_eq!(result.unwrap(), serde_json::json!("ok"));
    }

    #[test]
    fn test_execute_checked_blocks_when_denied() {
        let mut registry = ToolRegistry::new();

        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::FsRead("/etc/passwd".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                panic!("execute must not be reached when permission is denied");
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("fs:read:*");
        perms.deny("fs:read:/etc/*");
        registry.set_permissions(perms);
        registry.register("fs_read", FsReadTool);

        let result =
            registry.execute_checked("fs_read", &serde_json::json!({}), &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_execute_checked_no_perms_no_config_runs() {
        let mut registry = ToolRegistry::new();

        struct NoPermTool;
        impl Tool for NoPermTool {
            fn name(&self) -> &str {
                "no_perm"
            }
            fn description(&self) -> &str {
                "No permissions"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ran"))
            }
        }

        registry.register("no_perm", NoPermTool);
        let result =
            registry.execute_checked("no_perm", &serde_json::json!({}), &SessionContext::test());
        assert_eq!(result.unwrap(), serde_json::json!("ran"));
    }

    #[test]
    fn test_execute_checked_tool_not_found() {
        let registry = ToolRegistry::new();
        let result =
            registry.execute_checked("missing", &serde_json::json!({}), &SessionContext::test());
        assert!(result.unwrap_err().to_string().contains("not found"));
    }

    #[test]
    fn test_required_permissions_accessor() {
        let mut registry = ToolRegistry::new();
        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(
                &self,
                input: &serde_json::Value,
                ctx: &SessionContext,
            ) -> Vec<Permission> {
                fs_read_perm(input, "path", ctx)
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }
        registry.register("fs_read", FsReadTool);
        let ctx = SessionContext::test();
        let perms =
            registry.required_permissions("fs_read", &serde_json::json!({"path": "/tmp/a"}), &ctx);
        assert_eq!(perms, vec![Permission::FsRead("/tmp/a".to_string())]);
        // Unknown tool -> empty (drives "no perms" authorization upstream).
        assert!(registry.required_permissions("missing", &serde_json::json!({}), &ctx).is_empty());
    }

    #[test]
    fn test_execute_checked_with_supplied_set_overrides_registry() {
        let mut registry = ToolRegistry::new();
        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::FsRead("/project/a.rs".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ran"))
            }
        }
        // Registry policy is empty (would deny /project/a.rs under check()).
        registry.set_permissions(PermissionSet::new());
        registry.register("fs_read", FsReadTool);

        // No supplied set -> uses registry policy -> denied.
        assert!(
            registry
                .execute_checked_with(
                    "fs_read",
                    &serde_json::json!({}),
                    None,
                    &SessionContext::test()
                )
                .is_err()
        );

        // Supplied set that allows the exact perm -> runs.
        let mut eff = PermissionSet::new();
        eff.allow("fs:read:/project/a.rs");
        let out = registry.execute_checked_with(
            "fs_read",
            &serde_json::json!({}),
            Some(&eff),
            &SessionContext::test(),
        );
        assert_eq!(out.unwrap(), serde_json::json!("ran"));
    }

    #[test]
    fn test_execute_checked_delegates_unchanged() {
        // execute_checked must still allow when no policy is configured (opt-in bypass).
        let mut registry = ToolRegistry::new();
        struct FsReadTool;
        impl Tool for FsReadTool {
            fn name(&self) -> &str {
                "fs_read"
            }
            fn description(&self) -> &str {
                "Reads files"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::FsRead("/tmp/x".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }
        registry.register("fs_read", FsReadTool);
        assert_eq!(
            registry
                .execute_checked("fs_read", &serde_json::json!({}), &SessionContext::test())
                .unwrap(),
            serde_json::json!("ok")
        );
    }

    #[test]
    fn test_deny_takes_priority_over_allow() {
        let mut registry = ToolRegistry::new();

        struct ShellTool;
        impl Tool for ShellTool {
            fn name(&self) -> &str {
                "shell"
            }
            fn description(&self) -> &str {
                "Shell commands"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::ShellExec("rm -rf /".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!("ok"))
            }
        }

        let mut perms = PermissionSet::new();
        perms.allow("shell:exec:*");
        perms.deny("shell:exec:rm*");
        registry.set_permissions(perms);

        registry.register("shell_tool", ShellTool);
        let result = registry.check_tool_permissions(
            "shell_tool",
            &serde_json::json!({}),
            &SessionContext::test(),
        );
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod path_hint_tests {
    use super::*;

    /// Every execution path goes through the registry, so the hint is tested there.
    #[test]
    fn a_failed_read_says_where_the_file_is_but_never_names_an_unreadable_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("open")).unwrap();
        std::fs::create_dir_all(dir.path().join("closed")).unwrap();
        std::fs::write(dir.path().join("open/a.rs"), "x").unwrap();
        std::fs::write(dir.path().join("closed/a.rs"), "x").unwrap();
        let mut registry = ToolRegistry::new();
        registry.register("file_read", FileReadTool);
        let mut ctx = SessionContext::test();
        ctx.cwd = dir.path().to_path_buf();
        let mut policy = PermissionSet::new();
        policy.allow("fs:read:*");
        let closed = normalize_path_lexically(&dir.path().join("closed").to_string_lossy());
        policy.deny(format!("fs:read:{closed}*"));
        let read = |path: &str| {
            let input = serde_json::json!({"path": path, "start_line": 1, "end_line": 1});
            registry
                .execute_checked_with("file_read", &input, Some(&policy), &ctx)
                .unwrap_err()
                .to_string()
        };

        let guessed = read(dir.path().join("a.rs").to_str().unwrap());
        assert!(guessed.contains("file not found") && guessed.contains("open/a.rs"), "{guessed}");
        assert!(!guessed.contains("closed/a.rs"), "{guessed}");
        assert!(read("open").contains("directory_list"));
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    #[test]
    fn ask_user_schema_requires_question_and_options() {
        let s = ask_user_tool_schema();
        let required = s["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "question"));
        assert!(required.iter().any(|v| v == "options"));
        assert_eq!(s["properties"]["options"]["type"], "array");
    }

    #[test]
    fn plan_schema_enumerates_ops() {
        let s = plan_tool_schema();
        let ops = s["properties"]["op"]["enum"].as_array().unwrap();
        for op in ["add", "update", "close", "list"] {
            assert!(ops.iter().any(|v| v == op), "missing op {op}");
        }
        assert!(s["required"].as_array().unwrap().iter().any(|v| v == "op"));
    }

    #[test]
    fn is_special_tool_matches_both() {
        assert!(is_special_tool("ask_user"));
        assert!(is_special_tool("plan"));
        assert!(is_special_tool("web_crawl"));
        assert!(is_special_tool("delegate"));
        assert!(is_special_tool("delegation_check"));
        assert!(is_special_tool("agent_peers"));
        assert!(is_special_tool("agent_open"));
        assert!(is_special_tool("agent_session"));
        assert!(is_special_tool("agent_prompt"));
        assert!(!is_special_tool("agent_talk"));
        assert!(is_special_tool("agent_close"));
        assert!(!is_special_tool("file_read"));
    }

    #[test]
    fn delegate_schema_requires_prompt_but_not_provider() {
        let s = delegate_tool_schema();
        let required = s["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "prompt"));
        assert!(!required.iter().any(|v| v == "provider"));
        assert_eq!(s["properties"]["prompt"]["type"], "string");
        assert_eq!(s["properties"]["provider"]["type"], "string");
    }

    #[test]
    fn delegate_schema_has_an_optional_permission_mode_enum() {
        let s = delegate_tool_schema();
        let required = s["required"].as_array().unwrap();
        assert!(!required.iter().any(|v| v == "permission_mode"));
        let enum_values: Vec<&str> = s["properties"]["permission_mode"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(enum_values, vec!["enforce", "ask", "plan", "auto_approve", "bypass"]);
    }

    #[test]
    fn delegate_tool_name_constant_matches_schema_use() {
        assert_eq!(DELEGATE_TOOL_NAME, "delegate");
    }

    #[test]
    fn agent_session_advertises_session_attachment_extension() {
        let schema = agent_session_tool_schema();
        let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
        assert!(actions.iter().any(|value| value == "attach"));
        assert!(actions.iter().any(|value| value == "detach"));
        assert_eq!(
            schema["properties"]["state"]["enum"],
            serde_json::json!(["all", "active", "running"])
        );
        assert!(agent_session_tool_description().contains("_cc.leafai/session/attach"));
        assert!(agent_session_tool_description().contains("_cc.leafai/session/detach"));
    }

    #[test]
    fn remote_prompt_and_management_schemas_are_disjoint() {
        let session = agent_session_tool_schema();
        let prompt = agent_prompt_tool_schema();
        assert_eq!(session["required"], serde_json::json!(["agent_key", "action"]));
        assert_eq!(
            session["properties"]["action"]["enum"],
            serde_json::json!([
                "list", "new", "attach", "detach", "resume", "load", "abort", "close", "delete"
            ])
        );
        assert!(session["properties"].get("prompt").is_none());
        assert!(session["properties"].get("mode").is_none());
        assert!(prompt["properties"].get("action").is_none());
        assert_eq!(prompt["required"], serde_json::json!(["agent_key", "session_id", "prompt"]));
        assert_eq!(
            prompt["properties"]["mode"]["enum"],
            prompt_tool_schema()["properties"]["mode"]["enum"]
        );
        assert_eq!(prompt["additionalProperties"], false);
    }

    #[test]
    fn agent_tool_schemas_do_not_accept_credentials() {
        let banned = ["token", "password", "secret", "refresh_token", "cookie", "authorization"];
        for schema in [
            agent_open_tool_schema(),
            agent_session_tool_schema(),
            agent_prompt_tool_schema(),
            agent_close_tool_schema(),
            agent_peers_tool_schema(),
        ] {
            let props = schema["properties"].as_object().cloned().unwrap_or_default();
            for name in banned {
                assert!(!props.contains_key(name), "{name} in {schema}");
            }
        }
        let schema = agent_open_tool_schema();
        let required = schema["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "address"));
        assert!(required.iter().any(|v| v == "port"));
        assert!(required.iter().any(|v| v == "auth"));
        assert_eq!(agent_peers_tool_schema()["additionalProperties"], false);
    }

    #[test]
    fn delegation_check_schema_requires_id_but_not_message() {
        let s = delegation_check_tool_schema();
        let required = s["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "id"));
        assert!(!required.iter().any(|v| v == "message"));
        assert_eq!(s["properties"]["id"]["type"], "string");
        assert_eq!(s["properties"]["message"]["type"], "string");
    }

    #[test]
    fn delegation_check_tool_name_constant_matches_schema_use() {
        assert_eq!(DELEGATION_CHECK_TOOL_NAME, "delegation_check");
    }
}
