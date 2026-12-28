//! `use_tool`: the tools a session has but is not shown.
//!
//! With `tools.mode: compact` the model's tool list holds the tools most work needs, and one more,
//! `use_tool`, whose description names the others by group. The model asks it for a tool's
//! definition and then runs the tool through it. The list does not change during a session, so the
//! request prefix the provider caches does not either.
//!
//! A call through `use_tool` is replaced by the call it stands for before anything looks at it:
//! the worker policy, hooks, permissions, approvals and the client all see the real tool. Only the
//! conversation keeps what the model wrote.

use super::*;
use drift_core::ToolCatalog;
use drift_tools::USE_TOOL_NAME;
use std::collections::BTreeSet;

/// Shown in full. `tools.always` adds to these.
const ALWAYS: &[&str] = &[
    "shell_exec",
    "file_read",
    "file_edit",
    "file_write",
    "file_grep",
    "file_glob",
    "media_read",
    "web_fetch",
    "plan",
    "ask_user",
    "skill",
    "session_info_update",
];

/// A connected MCP server with more tools than this is listed by name only.
const MCP_SHOWN: usize = 10;

/// How many names of one group the description gives.
const NAMES_SHOWN: usize = 40;

const GROUPS: &[(&str, &str, &[&str])] = &[
    (
        "files",
        "more file and directory operations",
        &[
            "file_append",
            "file_copy",
            "file_move",
            "file_delete",
            "file_exists",
            "file_info",
            "file_search",
            "directory_list",
            "directory_create",
        ],
    ),
    ("web", "save a page or a whole site to disk", &["web_download", "web_crawl"]),
    (
        "scripts",
        "one script that makes many tool calls; Drift Script",
        &["code_exec", "script_exec"],
    ),
    ("agents", "hand work to a sub-agent and check on it", &["delegate", "delegation_check"]),
    ("schedule", "resume work at a later time, reminders", &["schedule_wakeup"]),
    (
        "memory",
        "facts kept across sessions",
        &["memory_add", "memory_list", "memory_delete", "memory_promote"],
    ),
    (
        "sessions",
        "other drift sessions, on this machine and on others",
        &[
            "session_list",
            "prompt",
            "agent_peers",
            "agent_open",
            "agent_session",
            "agent_prompt",
            "agent_close",
        ],
    ),
    (
        "windows",
        "see and control the windows of desktop apps",
        &[
            "window_list",
            "window_tree",
            "window_ocr",
            "window_capture",
            "window_color",
            "window_action",
            "window_press",
        ],
    ),
    (
        "session",
        "commands and agents of plugins, review findings, compaction",
        &["command", "agent", "report_findings", "compact"],
    ),
];

struct Definition {
    name: String,
    description: String,
    schema: serde_json::Value,
}

impl Definition {
    /// The parameters that must be given and are not.
    fn missing(&self, arguments: &serde_json::Value) -> Vec<&str> {
        self.schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str())
            .filter(|name| arguments.get(name).is_none())
            .collect()
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name, "description": self.description, "parameters": self.schema,
        })
    }
}

/// The group of a tool: a built-in one, or the MCP server the tool belongs to.
fn group_of(name: &str) -> &str {
    if let Some((group, ..)) = GROUPS.iter().find(|(_, _, tools)| tools.contains(&name)) {
        return group;
    }
    name.split_once("__").map_or("other", |(server, _)| server)
}

/// Whether a tool is in the model's list. `per_server` counts the tools of each MCP server.
fn is_shown(name: &str, always: &[String], per_server: &HashMap<String, usize>) -> bool {
    ALWAYS.contains(&name)
        || always.iter().any(|a| a == name)
        || name.starts_with('_') // the connected client asked for these to be offered
        || drift_tools::canonical_client_tool(name).is_some()
        || name
            .split_once("__")
            .is_some_and(|(server, _)| per_server.get(server).is_some_and(|n| *n <= MCP_SHOWN))
}

fn describe_groups(hidden: &BTreeSet<String>) -> String {
    let mut order: Vec<&str> = GROUPS.iter().map(|(group, ..)| *group).collect();
    for name in hidden {
        if !order.contains(&group_of(name)) {
            order.push(group_of(name));
        }
    }
    let mut lines = String::new();
    for group in order {
        let names: Vec<&str> =
            hidden.iter().map(String::as_str).filter(|n| group_of(n) == group).collect();
        if names.is_empty() {
            continue;
        }
        let about = GROUPS.iter().find(|(g, ..)| *g == group).map_or("", |(_, about, _)| about);
        lines.push_str(&format!("\n- {group}"));
        if !about.is_empty() {
            lines.push_str(&format!(" ({about})"));
        }
        lines.push_str(&format!(": {}", names[..names.len().min(NAMES_SHOWN)].join(", ")));
        if names.len() > NAMES_SHOWN {
            lines.push_str(&format!(" and {} more", names.len() - NAMES_SHOWN));
        }
    }
    lines
}

fn first_line(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default();
    let end = line.floor_char_boundary(160);
    if end < line.len() { format!("{}...", &line[..end]) } else { line.to_string() }
}

/// The tool a `use_tool` call names, and the arguments for it. Some models write the arguments as
/// JSON text.
pub(super) fn unwrap_call(
    arguments: &serde_json::Value,
) -> Option<(String, Option<serde_json::Value>)> {
    let name = arguments.get("name")?.as_str()?.trim();
    let inner = match arguments.get("arguments") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) => {
            Some(serde_json::from_str(text).unwrap_or_else(|_| text.as_str().into()))
        }
        Some(value) => Some(value.clone()),
    };
    (!name.is_empty() && name != USE_TOOL_NAME).then(|| (name.to_string(), inner))
}

impl AcpServer {
    /// The tool list for a turn of the session: everything, or the short list and `use_tool`.
    pub(super) async fn offered_tools(
        state: &ServerState,
        session_id: &DriftSessionId,
        ctx: SessionContext,
    ) -> aisdk::core::tools::ToolList {
        let mut list = Self::build_llm_tool_list(state, None, ctx).await;
        if !state.config.tools.is_compact() || Self::policy_refusal(state, USE_TOOL_NAME).is_some()
        {
            state.session_manager.set_tool_catalog(session_id, None);
            return list;
        }
        let names: BTreeSet<String> = list
            .tools
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|t| t.name.clone())
            .collect();
        let mut catalog = state.session_manager.tool_catalog(session_id).unwrap_or_else(|| {
            let mut per_server: HashMap<String, usize> = HashMap::new();
            for (server, _) in names.iter().filter_map(|n| n.split_once("__")) {
                *per_server.entry(server.to_string()).or_default() += 1;
            }
            let (shown, hidden): (BTreeSet<String>, BTreeSet<String>) = names
                .iter()
                .cloned()
                .partition(|n| is_shown(n, &state.config.tools.always, &per_server));
            let description = drift_tools::use_tool_description(&describe_groups(&hidden));
            ToolCatalog { shown, known: hidden, added: BTreeSet::new(), description }
        });
        // A server that connected later: the list stays, and the model is told with a tool result.
        let added: Vec<String> =
            names.iter().filter(|n| !catalog.shown.contains(*n)).cloned().collect();
        for name in added {
            if catalog.known.insert(name.clone()) {
                catalog.added.insert(name);
            }
        }
        list.tools
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|t| catalog.shown.contains(&t.name));
        let schema: schemars::Schema = serde_json::from_value(drift_tools::use_tool_schema())
            .expect("use_tool schema is valid");
        list.add_tool(drift_provider::create_aisdk_tool(
            USE_TOOL_NAME.to_string(),
            catalog.description.clone(),
            schema,
            |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
        ));
        state.session_manager.set_tool_catalog(session_id, Some(catalog));
        list
    }

    async fn definitions(state: &ServerState, session_id: &DriftSessionId) -> Vec<Definition> {
        let ctx = Self::make_session_context(state, session_id).await;
        let list = Self::build_llm_tool_list(state, None, ctx).await;
        let tools = list.tools.lock().unwrap_or_else(|p| p.into_inner());
        tools
            .iter()
            .map(|t| Definition {
                name: t.name.clone(),
                description: t.description.clone(),
                schema: serde_json::to_value(&t.input_schema).unwrap_or_default(),
            })
            .collect()
    }

    /// Replaces each `use_tool` call that can run by the call it stands for. What is left as
    /// `use_tool` is answered by [`Self::answer_use_tool`]: a question about a tool, or a call that
    /// lacks a required parameter. A direct call of a tool that is not in the list is treated alike,
    /// since the model has not seen its parameters.
    pub(super) async fn resolve_use_tool(
        state: &ServerState,
        session_id: &DriftSessionId,
        calls: &[ToolCall],
    ) -> Vec<ToolCall> {
        let catalog = state.session_manager.tool_catalog(session_id);
        let unseen = |name: &str| {
            catalog.as_ref().is_some_and(|c| c.known.contains(name) && !c.shown.contains(name))
        };
        if Self::policy_refusal(state, USE_TOOL_NAME).is_some()
            || !calls.iter().any(|c| c.name == USE_TOOL_NAME || unseen(&c.name))
        {
            return calls.to_vec();
        }
        let definitions = Self::definitions(state, session_id).await;
        calls
            .iter()
            .map(|call| {
                let (name, arguments) = if call.name == USE_TOOL_NAME {
                    match unwrap_call(&call.arguments) {
                        Some((name, Some(arguments))) => (name, arguments),
                        _ => return call.clone(),
                    }
                } else if unseen(&call.name) {
                    (call.name.clone(), call.arguments.clone())
                } else {
                    return call.clone();
                };
                let runs = Self::policy_refusal(state, &name).is_some()
                    || definitions.iter().any(|d| {
                        d.name == name && arguments.is_object() && d.missing(&arguments).is_empty()
                    });
                if runs {
                    ToolCall { name, arguments, id: call.id.clone() }
                } else {
                    ToolCall {
                        name: USE_TOOL_NAME.to_string(),
                        arguments: serde_json::json!({ "name": name, "arguments": arguments }),
                        id: call.id.clone(),
                    }
                }
            })
            .collect()
    }

    /// Answers a `use_tool` call that runs nothing. `Err` is what the model did wrong.
    pub(super) async fn answer_use_tool(
        state: &ServerState,
        session_id: &DriftSessionId,
        arguments: &serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        let definitions = Self::definitions(state, session_id).await;
        let shown = state.session_manager.tool_catalog(session_id).map(|c| c.shown);
        let hidden: BTreeSet<String> = definitions
            .iter()
            .map(|d| d.name.clone())
            .filter(|n| shown.as_ref().is_none_or(|s| !s.contains(n)))
            .collect();
        let listing = |names: &mut dyn Iterator<Item = &Definition>| -> serde_json::Value {
            names
                .map(|d| (d.name.clone(), first_line(&d.description).into()))
                .collect::<serde_json::Map<_, _>>()
                .into()
        };
        let Some((name, given)) = unwrap_call(arguments) else {
            return Ok(serde_json::json!({ "groups": describe_groups(&hidden).trim() }));
        };
        if let Some(refusal) = Self::policy_refusal(state, &name) {
            return Err(serde_json::json!({ "error": refusal }));
        }
        let in_group = |group: &str| {
            definitions
                .iter()
                .filter(|d| hidden.contains(&d.name) && group_of(&d.name) == group)
                .collect::<Vec<_>>()
        };
        let Some(tool) = definitions.iter().find(|d| d.name == name) else {
            let group = in_group(&name);
            if !group.is_empty() {
                return Ok(serde_json::json!({
                    "group": name, "tools": listing(&mut group.into_iter()),
                }));
            }
            return Err(serde_json::json!({
                "error": format!("there is no tool or group named {name}"),
                "groups": describe_groups(&hidden).trim(),
            }));
        };
        let Some(given) = given else {
            let related: Vec<&str> = in_group(group_of(&name))
                .iter()
                .map(|d| d.name.as_str())
                .filter(|n| *n != name)
                .take(NAMES_SHOWN)
                .collect();
            return Ok(serde_json::json!({ "tool": tool.to_json(), "related": related }));
        };
        let error = if given.is_object() {
            format!("{name} was not run: it needs {}", tool.missing(&given).join(", "))
        } else {
            format!("{name} was not run: `arguments` must be an object")
        };
        Err(serde_json::json!({ "error": error, "tool": tool.to_json() }))
    }

    /// What the model has not been told yet: tools that came with a server that connected after the
    /// session's tool list was made.
    pub(super) fn new_tools_notice(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> Option<String> {
        let added = state.session_manager.take_added_tools(session_id);
        (!added.is_empty()).then(|| {
            format!("New tools can be reached with {USE_TOOL_NAME}:{}", describe_groups(&added))
        })
    }
}
