//! Client-side ACP tools: tools the model can call that execute on the
//! *connected ACP client* (the editor/IDE), not on the agent's own host.
//!
//! ACP defines a set of agent→client methods (`fs/read_text_file`,
//! `fs/write_text_file`, the `terminal/*` family) whose availability the
//! client advertises in its `initialize` request's `ClientCapabilities`.
//! This module is the single source of truth for how those methods are
//! surfaced to the model as tools:
//!
//! - [`CANONICAL_CLIENT_TOOLS`] maps each spec method to a model-facing
//!   tool name (the spec's own method name with `/` flattened to `_`,
//!   since LLM tool names can't contain `/`: `fs/read_text_file` →
//!   `fs_read_text_file`), a JSON schema mirroring the spec request's
//!   fields, and the capability that gates it.
//! - Arbitrary, client-defined tools are declared by the client in the
//!   `initialize` request's `clientCapabilities._meta.clientTools` array
//!   (per the reference `acp-go-sdk`'s actual placement; a top-level
//!   `_meta.clientTools` on the request itself is also accepted as a
//!   fallback -- see `parse_client_ext_tools`'s doc) and invoked via ACP's
//!   extension-method mechanism (`ExtRequest`). Their names MUST start with
//!   `_` -- this is not a drift-private convention but ACP's own rule for
//!   extension method names, which doubles as drift's conflict namespace:
//!   no built-in or MCP tool name starts with `_`.
//!
//! Conflict management is deterministic and three-layered: (1) built-in
//! `ToolRegistry` tools always win (a client tool is only consulted for a
//! registry miss, mirroring the MCP `server__tool` routing rule); (2) the
//! `_` namespace is reserved for client extension tools; (3) canonical
//! names are spec-derived and don't collide with built-ins today -- and if
//! one ever did, rule (1) still applies.
//!
//! Execution flows through the [`ClientToolInvoker`] seam (mirroring
//! `McpClientProvider`): `drift-tools` has no dependency on the ACP crate,
//! so the drift binary implements the trait over its live
//! `ConnectionTo<Client>` and passes it into the tool-calling loop per
//! turn. The client reports status purely via its JSON-RPC response --
//! a typed result on success, a standard JSON-RPC error on failure --
//! which the loop wraps into a `ToolResult` exactly like any other tool.

use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

/// One canonical (spec-defined) client-side tool: the model-facing name,
/// the ACP wire method it invokes, its parameter schema, and which
/// `ClientCapabilities` field gates it.
pub struct CanonicalClientTool {
    /// Model-facing tool name (spec method name, `/` flattened to `_`).
    pub tool_name: &'static str,
    /// ACP wire method name sent to the client.
    pub wire_method: &'static str,
    /// Which capability gates this tool -- see [`ClientCapabilityGate`].
    pub gate: ClientCapabilityGate,
    /// Human-oriented description surfaced to the model.
    pub description: &'static str,
}

/// The `ClientCapabilities` field that must be advertised for a canonical
/// client tool to be surfaced to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientCapabilityGate {
    /// `fs.readTextFile`
    FsReadTextFile,
    /// `fs.writeTextFile`
    FsWriteTextFile,
    /// `terminal` (gates the whole `terminal/*` family)
    Terminal,
}

/// The canonical client-side tool catalog: every agent→client method the
/// ACP spec defines for client-side execution, in a fixed order.
pub const CANONICAL_CLIENT_TOOLS: &[CanonicalClientTool] = &[
    CanonicalClientTool {
        tool_name: "fs_read_text_file",
        wire_method: "fs/read_text_file",
        gate: ClientCapabilityGate::FsReadTextFile,
        description: "Read a text file from the CONNECTED CLIENT's filesystem (the \
             editor/IDE side of this ACP connection), not the agent's own. The \
             client's view of the file is returned -- including unsaved editor \
             buffer edits, which the agent-side file_read cannot see. Use \
             file_read instead for files on the agent's own filesystem.",
    },
    CanonicalClientTool {
        tool_name: "fs_write_text_file",
        wire_method: "fs/write_text_file",
        gate: ClientCapabilityGate::FsWriteTextFile,
        description: "Write a text file on the CONNECTED CLIENT's filesystem (the \
             editor/IDE side of this ACP connection), not the agent's own. The \
             client applies the write itself -- e.g. into an open editor buffer, \
             honoring its own save/undo semantics. Creates the file if absent, \
             replaces its full content if present. Use file_write instead for \
             files on the agent's own filesystem.",
    },
    CanonicalClientTool {
        tool_name: "terminal_create",
        wire_method: "terminal/create",
        gate: ClientCapabilityGate::Terminal,
        description: "Start a command in a terminal on the CONNECTED CLIENT's side \
             (visible to the user in their editor/IDE). Returns a terminalId to \
             poll with terminal_output / terminal_wait_for_exit and clean up \
             with terminal_release. Use shell_exec instead to run commands on \
             the agent's own host.",
    },
    CanonicalClientTool {
        tool_name: "terminal_output",
        wire_method: "terminal/output",
        gate: ClientCapabilityGate::Terminal,
        description: "Fetch the current output (and exit status, once exited) of a \
             terminal previously started on the client with terminal_create.",
    },
    CanonicalClientTool {
        tool_name: "terminal_wait_for_exit",
        wire_method: "terminal/wait_for_exit",
        gate: ClientCapabilityGate::Terminal,
        description: "Wait until a terminal previously started on the client with \
             terminal_create exits, returning its exit status.",
    },
    CanonicalClientTool {
        tool_name: "terminal_kill",
        wire_method: "terminal/kill",
        gate: ClientCapabilityGate::Terminal,
        description: "Kill the command running in a terminal previously started on \
             the client with terminal_create (the terminal itself stays valid \
             for terminal_output until terminal_release).",
    },
    CanonicalClientTool {
        tool_name: "terminal_release",
        wire_method: "terminal/release",
        gate: ClientCapabilityGate::Terminal,
        description: "Release a terminal previously started on the client with \
             terminal_create, killing the command if still running and freeing \
             the terminalId.",
    },
];

/// Looks up a canonical client tool by its model-facing tool name.
pub fn canonical_client_tool(tool_name: &str) -> Option<&'static CanonicalClientTool> {
    CANONICAL_CLIENT_TOOLS.iter().find(|t| t.tool_name == tool_name)
}

/// JSON parameter schema for a canonical client tool, mirroring the spec
/// request's fields (minus `sessionId`, which drift injects itself).
pub fn canonical_client_tool_schema(tool_name: &str) -> Option<serde_json::Value> {
    let schema = match tool_name {
        "fs_read_text_file" => serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute path to the file on the client's filesystem."
                },
                "line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional 1-based line number to start reading from."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional maximum number of lines to read."
                }
            },
            "required": ["path"],
            "additionalProperties": false
        }),
        "fs_write_text_file" => serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute path to the file on the client's filesystem."
                },
                "content": {
                    "type": "string",
                    "description": "Full text content to write."
                }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        }),
        "terminal_create" => serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The command to run."
                },
                "args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Arguments to pass to the command."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional absolute working directory on the client."
                },
                "outputByteLimit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional cap on retained output bytes (the client \
                        truncates from the start when exceeded)."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }),
        "terminal_output" | "terminal_wait_for_exit" | "terminal_kill" | "terminal_release" => {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "terminalId": {
                        "type": "string",
                        "description": "The terminalId returned by terminal_create."
                    }
                },
                "required": ["terminalId"],
                "additionalProperties": false
            })
        }
        _ => return None,
    };
    Some(schema)
}

/// A client-declared extension tool from the `initialize` request's
/// `_meta.clientTools` array. Names MUST start with `_` (ACP's extension
/// method namespace); entries violating that are dropped at parse time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClientExtTool {
    /// Extension tool name; also the ACP extension wire method invoked.
    /// Always starts with `_`.
    pub name: String,
    /// Human-oriented description surfaced to the model.
    #[serde(default)]
    pub description: String,
    /// JSON schema for the tool's parameters (defaults to a permissive
    /// object schema when the client omits it).
    #[serde(default = "default_ext_tool_schema", rename = "inputSchema")]
    pub input_schema: serde_json::Value,
}

fn default_ext_tool_schema() -> serde_json::Value {
    serde_json::json!({ "type": "object", "additionalProperties": true })
}

/// Parses a `clientTools` array out of an `initialize` request's `_meta`
/// map, keeping only well-formed entries whose names start with `_` (ACP's
/// extension-method namespace -- also drift's conflict guarantee, since no
/// built-in or MCP tool name starts with `_`). Malformed entries are logged
/// and skipped rather than failing initialization.
///
/// Callers should pass `clientCapabilities._meta` (where the reference
/// `acp-go-sdk` actually places `clientTools`), falling back to the
/// request's own top-level `_meta` for a client following the alternate
/// placement -- see `handle_initialize`'s call site in `drift`'s
/// `acp_server.rs` for the exact fallback order.
pub fn parse_client_ext_tools(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Vec<ClientExtTool> {
    let Some(list) = meta.and_then(|m| m.get("clientTools")).and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|entry| {
            let tool: ClientExtTool = match serde_json::from_value(entry.clone()) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("ignoring malformed _meta.clientTools entry: {e}: {entry}");
                    return None;
                }
            };
            if !tool.name.starts_with('_') {
                tracing::warn!(
                    "ignoring _meta.clientTools entry '{}': extension tool names must \
                     start with '_' (ACP extension-method namespace)",
                    tool.name
                );
                return None;
            }
            Some(tool)
        })
        .collect()
}

/// Bridges the tool-calling loop to the live ACP connection for client-side
/// tool invocations, mirroring [`crate::McpClientProvider`]'s role for MCP
/// tools. `drift-tools` has no dependency on the ACP crate; the drift
/// binary implements this over its `ConnectionTo<Client>`.
///
/// `wire_method` is either a canonical spec method (`fs/read_text_file`,
/// `terminal/create`, ...) or a `_`-prefixed extension method. `params` is
/// the JSON object to send (the implementor injects `sessionId` and builds
/// the typed request / `ExtRequest`). The client reports status purely via
/// its JSON-RPC response: `Ok(result_json)` on success, `Err(message)` for
/// a JSON-RPC error response or transport failure.
pub trait ClientToolInvoker: Send + Sync {
    fn invoke(
        &self,
        wire_method: &str,
        params: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, String>> + Send + '_>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_catalog_names_flatten_wire_methods() {
        for tool in CANONICAL_CLIENT_TOOLS {
            assert_eq!(
                tool.tool_name,
                tool.wire_method.replace('/', "_"),
                "tool name must be the wire method with '/' flattened to '_'"
            );
        }
    }

    #[test]
    fn canonical_catalog_every_entry_has_a_schema() {
        for tool in CANONICAL_CLIENT_TOOLS {
            let schema = canonical_client_tool_schema(tool.tool_name)
                .unwrap_or_else(|| panic!("{} must have a schema", tool.tool_name));
            assert_eq!(schema["type"], "object");
        }
    }

    #[test]
    fn canonical_lookup_finds_known_and_rejects_unknown() {
        assert!(canonical_client_tool("fs_read_text_file").is_some());
        assert!(canonical_client_tool("terminal_create").is_some());
        assert!(canonical_client_tool("file_read").is_none());
        assert!(canonical_client_tool("_custom").is_none());
    }

    #[test]
    fn no_canonical_name_collides_with_the_ext_namespace() {
        for tool in CANONICAL_CLIENT_TOOLS {
            assert!(
                !tool.tool_name.starts_with('_'),
                "canonical names must not use the '_' extension namespace"
            );
        }
    }

    #[test]
    fn parse_ext_tools_accepts_valid_and_drops_invalid() {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "clientTools".to_string(),
            serde_json::json!([
                { "name": "_screenshot", "description": "Take a screenshot",
                  "inputSchema": { "type": "object", "properties": {} } },
                { "name": "no_underscore", "description": "invalid name" },
                { "not_even_a_tool": true },
                { "name": "_minimal" }
            ]),
        );
        let tools = parse_client_ext_tools(Some(&meta));
        assert_eq!(tools.len(), 2, "only the two valid '_' entries survive: {tools:?}");
        assert_eq!(tools[0].name, "_screenshot");
        assert_eq!(tools[1].name, "_minimal");
        assert_eq!(tools[1].input_schema["type"], "object", "schema defaults when omitted");
    }

    #[test]
    fn parse_ext_tools_empty_for_absent_meta() {
        assert!(parse_client_ext_tools(None).is_empty());
        let empty = serde_json::Map::new();
        assert!(parse_client_ext_tools(Some(&empty)).is_empty());
    }
}
