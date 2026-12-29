//! Session persistence layer for the Drift AI agent framework.
//!
//! Stores session metadata and trajectory events under `~/.drift/sessions/`
//! following a pattern similar to Claude Code's project session management.

use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
use aisdk::core::tools::{ToolCallInfo, ToolDetails, ToolResultInfo};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::info;

use crate::CoreError;

/// Metadata for a single session, stored as `metadata.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub model: Option<String>,
    pub status: SessionStatus,
    pub project_name: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub config: HashMap<String, String>,
    /// The working directory this session's tool calls operate relative to,
    /// as it was when the session was first created via ACP `session/new`.
    /// Set exactly once, at creation, and never overwritten afterward --
    /// see `Session.cwd`'s doc comment (drift-core `session.rs`) for why
    /// `session/load`/`session/resume` must never change it: this session's
    /// on-disk storage path is derived from the *creation-time* project
    /// directory, so relocating `cwd` later would silently orphan it from
    /// its own history. `None` for a session persisted before this field
    /// existed.
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    /// The web user whose session this is, who alone may see and use it. Set when it is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// A persisted session's metadata plus derived, non-persisted fields
/// [`SessionManager::list_persisted_session_entries`] computes on the fly
/// from the session's other on-disk files (never itself persisted, so
/// there is exactly one source of truth for each -- see
/// [`SessionStore::last_activity_at`]'s doc for why `last_activity_at`
/// specifically is derived rather than tracked as its own persisted field).
#[derive(Debug, Clone)]
pub struct SessionListEntry {
    pub metadata: SessionMetadata,
    /// The session's genuine last-activity timestamp (the mtime of its
    /// `messages.json`), or `None` if unreadable.
    pub last_activity_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Total message count in the session's persisted history.
    pub message_count: usize,
    /// Timestamp of the most recent `Message::User` entry specifically (not
    /// just the last message of any kind) -- kept field-for-field
    /// consistent with `AcpServer::build_session_metadata_meta`'s
    /// `lastUserMessageAt` (used by `session/load`/`session/resume`'s
    /// `_meta`) so a client sees the same value here as it would after
    /// actually loading the session. `None` for a session with no user
    /// message yet.
    pub last_user_message_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The lifecycle status of a session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum SessionStatus {
    Active,
    Completed,
    Failed,
}

/// Output format for trajectory export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Jsonl,
    Markdown,
}

impl std::fmt::Display for ExportFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportFormat::Jsonl => write!(f, "jsonl"),
            ExportFormat::Markdown => write!(f, "md"),
        }
    }
}

/// A single event in the session trajectory, written as one JSON line in `trajectory.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TrajectoryEvent {
    #[serde(rename = "user")]
    User { timestamp: String, content: String },
    #[serde(rename = "assistant")]
    Assistant {
        timestamp: String,
        content: String,
        /// Reasoning content from thinking models (DeepSeek R1, OpenAI o1).
        /// Echoed back in subsequent requests.
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        timestamp: String,
        tool_name: String,
        arguments: serde_json::Value,
        tool_call_id: Option<String>,
        /// The `code_exec` call whose script made this call. Absent for a call the model made
        /// itself, and then not written at all, so existing trajectories read and look the same.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        timestamp: String,
        tool_name: String,
        content: serde_json::Value,
        is_error: bool,
        tool_call_id: Option<String>,
        /// See [`TrajectoryEvent::ToolUse::parent_tool_call_id`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
    },
    #[serde(rename = "error")]
    Error { timestamp: String, message: String },
    /// Emitted when reactive context compaction folds older messages into a
    /// single summary. Lets tooling detect that history was rewritten and how
    /// many messages were summarized away.
    #[serde(rename = "compaction")]
    Compaction { timestamp: String, summarized_count: usize },
}

/// A single provider I/O event, written as one JSON line in `io.jsonl`. Captures
/// what was sent to / received from the LLM provider with a timestamp, so a
/// session that produced no visible response can be diagnosed after the fact.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "direction")]
pub enum ProviderIoEvent {
    #[serde(rename = "request")]
    Request {
        timestamp: String,
        /// Total messages in this request: `base_count + messages.len()`.
        message_count: usize,
        /// Number of leading messages identical to the previously-logged
        /// request. Each turn re-sends the whole growing conversation, so only
        /// the tail past this point is logged. The full request is
        /// reconstructed as `previous_request[0..base_count] ++ messages`.
        /// A compaction that rewrites earlier history lowers `base_count` to
        /// the surviving common prefix, so the rewritten portion is re-logged.
        #[serde(default)]
        base_count: usize,
        /// The request messages from `base_count` onward (the new/changed tail),
        /// as a JSON array.
        messages: serde_json::Value,
    },
    #[serde(rename = "response")]
    Response {
        timestamp: String,
        /// The provider's full response, serialized verbatim: text, tool calls
        /// with their arguments and ids, tool results, reasoning, and usage.
        /// Logged first-hand rather than extracted so `io.jsonl` reproduces
        /// exactly what the provider returned.
        response: serde_json::Value,
    },
    #[serde(rename = "error")]
    Error { timestamp: String, message: String },
    /// An individual chunk received during a streaming provider response.
    /// Logged in real-time as the provider emits deltas, so missing or dropped
    /// chunks can be identified by comparing these records with the final
    /// assembled result.
    #[serde(rename = "stream_chunk")]
    StreamChunk {
        timestamp: String,
        /// Monotonically increasing per-turn chunk index, starting from 1.
        seq: u64,
        /// One of: `"text_delta"`, `"reasoning_delta"`, `"tool_call_available"`,
        /// `"tool_call_end"`, `"failed"`.
        delta_type: String,
        /// The chunk content. For text/reasoning deltas this is the raw token
        /// text; for tool call chunks this is a JSON string with the tool name
        /// and arguments/result; for failed chunks this is the error message.
        content: String,
    },
    /// Emitted at turn-end with the final assembled text and reasoning. Placed
    /// after the last `stream_chunk` so a reader can compare the stream chunks
    /// with what the provider actually assembled.
    #[serde(rename = "stream_final")]
    StreamFinal {
        timestamp: String,
        /// Final assembled text from all text deltas in the stream.
        text: String,
        /// Final assembled reasoning from all reasoning deltas in the stream.
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
    },
}

/// A single tool call within a persisted assistant turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredToolCall {
    pub tool_name: String,
    pub tool_call_id: String,
    pub input: serde_json::Value,
}

/// Serializable message for session persistence.
///
/// Mirrors `aisdk::core::messages::Message` but with serde derives for JSON I/O.
///
/// User attachments are persisted with the user message so a restored
/// session retains the original input. Tool-result media remain transient.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role")]
pub enum StoredMessage {
    #[serde(rename = "system")]
    System { content: String },
    #[serde(rename = "user")]
    User {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        media: Vec<StoredUserMedia>,
    },
    #[serde(rename = "assistant")]
    Assistant {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
    },
    /// An assistant turn that issues a tool call. Persisted as a distinct
    /// variant so the originating `tool_use` block (and its id) survives a
    /// save/load round-trip — without it, a resumed session would carry the
    /// following `tool` results with no matching `tool_use`, which strict
    /// providers (Anthropic/OpenAI) reject with HTTP 400.
    #[serde(rename = "tool_call")]
    ToolCall { tool_name: String, tool_call_id: String, input: serde_json::Value },
    /// A thinking-model turn that carries reasoning/text *and* tool calls in one
    /// message (`ReasonedResponse`). The tool calls must survive the round-trip
    /// for the same reason as [`StoredMessage::ToolCall`] — otherwise a resumed
    /// reasoning-model session orphans the following `tool` results (HTTP 400).
    #[serde(rename = "reasoned_tool_call")]
    ReasonedToolCall {
        text: String,
        reasoning: String,
        tool_calls: Vec<StoredToolCall>,
        /// Opaque provider reasoning state for this turn. Absent in sessions written before
        /// replay existed, which load unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<crate::ProviderReplay>,
    },
    #[serde(rename = "tool")]
    Tool {
        tool_name: String,
        tool_call_id: String,
        output: serde_json::Value,
        /// Present when the tool call *failed*. aisdk models a tool result as
        /// `Result<Value>`; collapsing an `Err` into a `null` `output` would
        /// make a resumed session see a failed call as a successful one
        /// returning null. We persist the error message here and rebuild an
        /// `Err` on load. `#[serde(default)]` keeps older session files (which
        /// have no `error` field) loading as successful results.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredUserMedia {
    pub data: String,
    pub mime_type: String,
}

fn default_true() -> bool {
    true
}

fn default_now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

/// On-disk wrapper adding per-message metadata (`compactable`, `ts`) alongside
/// the flattened `StoredMessage` fields. `#[serde(flatten)]` keeps the JSON
/// shape backward-compatible: a legacy entry (`{"role":..,"content":..}`) still
/// deserializes, with `compactable` defaulting to `true` and `ts` to load time.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMessageEnvelope {
    #[serde(flatten)]
    message: StoredMessage,
    #[serde(default = "default_true")]
    compactable: bool,
    #[serde(default = "default_now")]
    ts: chrono::DateTime<chrono::Utc>,
}

impl From<&Message> for StoredMessage {
    fn from(msg: &Message) -> Self {
        match msg {
            Message::System(s) => StoredMessage::System { content: s.content.clone() },
            Message::User(u) => StoredMessage::User {
                content: u.content.clone(),
                media: u
                    .media
                    .iter()
                    .map(|m| StoredUserMedia {
                        data: m.data.clone(),
                        mime_type: m.mime_type.clone(),
                    })
                    .collect(),
            },
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ToolCall(info) => StoredMessage::ToolCall {
                    tool_name: info.tool.name.clone(),
                    tool_call_id: info.tool.id.clone(),
                    input: info.input.clone(),
                },
                LanguageModelResponseContentType::Text(t) => {
                    StoredMessage::Assistant { content: t.clone(), reasoning: None }
                }
                LanguageModelResponseContentType::ReasonedResponse {
                    text,
                    reasoning,
                    tool_calls,
                    extensions,
                } => {
                    if tool_calls.is_empty() {
                        StoredMessage::Assistant {
                            content: text.clone(),
                            reasoning: Some(reasoning.clone()),
                        }
                    } else {
                        StoredMessage::ReasonedToolCall {
                            text: text.clone(),
                            reasoning: reasoning.clone(),
                            tool_calls: tool_calls
                                .iter()
                                .map(|c| StoredToolCall {
                                    tool_name: c.tool.name.clone(),
                                    tool_call_id: c.tool.id.clone(),
                                    input: c.input.clone(),
                                })
                                .collect(),
                            replay: Some(extensions.get::<crate::ProviderReplay>().clone())
                                .filter(|r| !r.is_empty()),
                        }
                    }
                }
                LanguageModelResponseContentType::Reasoning { content, .. } => {
                    StoredMessage::Assistant {
                        content: String::new(),
                        reasoning: Some(content.clone()),
                    }
                }
                _ => StoredMessage::Assistant { content: String::new(), reasoning: None },
            },
            Message::Tool(t) => match &t.output {
                Ok(value) => StoredMessage::Tool {
                    tool_name: t.tool.name.clone(),
                    tool_call_id: t.tool.id.clone(),
                    output: value.clone(),
                    error: None,
                },
                Err(e) => StoredMessage::Tool {
                    tool_name: t.tool.name.clone(),
                    tool_call_id: t.tool.id.clone(),
                    output: serde_json::Value::Null,
                    error: Some(e.to_string()),
                },
            },
            Message::Developer(s) => StoredMessage::System { content: s.clone() },
        }
    }
}

impl StoredMessage {
    /// Converts back to an aisdk `Message`.
    pub fn to_aisdk_message(&self) -> Message {
        match self {
            StoredMessage::System { content } => {
                Message::System(SystemMessage::new(content.clone()))
            }
            StoredMessage::User { content, media } => Message::User(UserMessage::with_media(
                content.clone(),
                media
                    .iter()
                    .map(|m| {
                        aisdk::core::messages::MediaContent::new(
                            m.data.clone(),
                            m.mime_type.clone(),
                        )
                    })
                    .collect(),
            )),
            StoredMessage::Assistant { content, reasoning } => {
                if let Some(reasoning) = reasoning {
                    Message::Assistant(AssistantMessage::new(
                        LanguageModelResponseContentType::ReasonedResponse {
                            reasoning: reasoning.clone(),
                            text: content.clone(),
                            tool_calls: Vec::new(),
                            extensions: Default::default(),
                        },
                        None,
                    ))
                } else {
                    Message::Assistant(AssistantMessage::new(
                        LanguageModelResponseContentType::Text(content.clone()),
                        None,
                    ))
                }
            }
            StoredMessage::ToolCall { tool_name, tool_call_id, input } => {
                let mut info = ToolCallInfo::new(tool_name.clone());
                info.id(tool_call_id.clone());
                info.input(input.clone());
                Message::Assistant(AssistantMessage::new(
                    LanguageModelResponseContentType::ToolCall(info),
                    None,
                ))
            }
            StoredMessage::ReasonedToolCall { text, reasoning, tool_calls, replay } => {
                let extensions = aisdk::extensions::Extensions::default();
                if let Some(replay) = replay {
                    extensions.insert(replay.clone());
                }
                let calls = tool_calls
                    .iter()
                    .map(|c| {
                        let mut info = ToolCallInfo::new(c.tool_name.clone());
                        info.id(c.tool_call_id.clone());
                        info.input(c.input.clone());
                        info
                    })
                    .collect();
                Message::Assistant(AssistantMessage::new(
                    LanguageModelResponseContentType::ReasonedResponse {
                        reasoning: reasoning.clone(),
                        text: text.clone(),
                        tool_calls: calls,
                        extensions,
                    },
                    None,
                ))
            }
            StoredMessage::Tool { tool_name, tool_call_id, output, error } => {
                Message::Tool(ToolResultInfo {
                    tool: ToolDetails { name: tool_name.clone(), id: tool_call_id.clone() },
                    output: match error {
                        Some(msg) => Err(aisdk::error::Error::ToolCallError(msg.clone())),
                        None => Ok(output.clone()),
                    },
                    // Media is never persisted (see the module doc on
                    // `StoredMessage`) -- a restored tool result's media is
                    // always empty, even if the original call attached an
                    // image.
                    media: Vec::new(),
                })
            }
        }
    }
}

/// Derives the on-disk project-folder name for an arbitrary working
/// directory, using the same slash-replacement scheme `drift`'s CLI
/// (`derive_project_name` in `main.rs`) has always used for the *process's
/// own* launch directory: every `/` becomes `-`. Exposed here so a session's
/// OWN cwd (from ACP `session/new`, not the serving process's launch
/// directory) can be turned into the project folder that session's storage
/// actually belongs under -- see `SessionManager::create_session_for_cwd`'s
/// doc for why that distinction matters.
///
/// Kept in exact lockstep with `derive_project_name`'s encoding: any drift
/// or leaf-agents tooling that parses `~/.drift/sessions/<encoded-cwd>/`
/// directory names back into a path depends on this exact scheme.
pub fn project_name_for_cwd(cwd: &Path) -> String {
    cwd.to_string_lossy().replace('/', "-")
}

/// Manages on-disk persistence for a single session under `~/.drift/sessions/<project>/<session>/`.
#[derive(Debug, Clone)]
pub struct SessionStore {
    session_dir: PathBuf,
    trajectory_path: PathBuf,
    metadata_path: PathBuf,
    messages_path: PathBuf,
    plan_path: PathBuf,
    io_log_path: PathBuf,
    changes_path: PathBuf,
}

impl SessionStore {
    /// Builds the path layout for a session under
    /// `base_dir/sessions/project_name/session_id/` without touching the
    /// filesystem at all -- no directory creation, no existence check.
    ///
    /// Shared by [`Self::new`] (which additionally `create_dir_all`s the
    /// directory, for a caller that is actually about to write into it) and
    /// [`Self::open`] (which does not, for a caller that is only reading --
    /// see that method's doc for why the distinction matters).
    fn paths(base_dir: &Path, project_name: &str, session_id: &str) -> Self {
        Self::from_session_dir(base_dir.join("sessions").join(project_name).join(session_id))
    }

    /// Builds the path layout for a session from its already-computed
    /// directory, without touching the filesystem. Shared tail of
    /// [`Self::paths`] (the flat `base_dir/sessions/project_name/session_id/`
    /// layout every top-level session uses) and [`Self::new_nested_under`]
    /// (a delegation sub-session's own directory nested one level under its
    /// parent's).
    fn from_session_dir(session_dir: PathBuf) -> Self {
        let trajectory_path = session_dir.join("trajectory.jsonl");
        let metadata_path = session_dir.join("metadata.json");
        let messages_path = session_dir.join("messages.json");
        let plan_path = session_dir.join("plan.jsonl");
        let io_log_path = session_dir.join("io.jsonl");
        let changes_path = session_dir.join("changes.jsonl");
        Self {
            session_dir,
            trajectory_path,
            metadata_path,
            messages_path,
            plan_path,
            io_log_path,
            changes_path,
        }
    }

    /// Opens the path layout for a session WITHOUT creating its directory --
    /// a pure, side-effect-free lookup.
    ///
    /// Use this for any read-only access: checking whether a session
    /// exists/can be restored, listing sessions, exporting a trajectory.
    /// [`Self::new`] (which does `create_dir_all`) must be reserved for a
    /// caller that is actually about to persist a brand-new session --
    /// otherwise probing a session id under the wrong project (e.g. a
    /// `drift acp --session <id>` launched from a different directory than
    /// the one the session was created under) silently fabricates a
    /// permanent empty directory as a side effect of a failed lookup,
    /// rather than just reporting "not found".
    pub fn open(base_dir: &Path, project_name: &str, session_id: &str) -> Self {
        Self::paths(base_dir, project_name, session_id)
    }

    /// Creates (or opens) the directory for a session and writes initial metadata.
    pub fn new(base_dir: &Path, project_name: &str, session_id: &str) -> Result<Self, CoreError> {
        Self::create_at(base_dir.join("sessions").join(project_name).join(session_id))
    }

    /// Like [`Self::new`], but nests the new session's directory under an
    /// arbitrary PARENT session's own directory instead of directly under
    /// `base_dir/sessions/project_name/`. Used for a `delegate` tool call's
    /// sub-session, which conceptually belongs to (and should be found,
    /// deleted, and cleaned up alongside) the specific session that spawned
    /// it -- not scattered as a sibling of every other top-level session in
    /// the same project. Yields
    /// `<parent_session_dir>/delegations/<sub_session_id>/`.
    pub fn new_nested_under(
        parent_session_dir: &Path,
        sub_session_id: &str,
    ) -> Result<Self, CoreError> {
        Self::create_at(parent_session_dir.join("delegations").join(sub_session_id))
    }

    /// Shared tail of [`Self::new`]/[`Self::new_nested_under`]: builds the
    /// path layout for `session_dir` and creates the directory.
    fn create_at(session_dir: PathBuf) -> Result<Self, CoreError> {
        let store = Self::from_session_dir(session_dir);
        fs::create_dir_all(&store.session_dir).map_err(|e| {
            CoreError::MemoryError(format!(
                "Failed to create session dir {:?}: {}",
                store.session_dir, e
            ))
        })?;

        info!("Session directory: {:?}", store.session_dir);

        Ok(store)
    }

    /// Initializes the session by writing metadata. Idempotent — overwrites existing.
    pub fn init_metadata(&self, metadata: &SessionMetadata) -> Result<(), CoreError> {
        self.write_metadata(metadata)
    }

    /// Writes (overwrites) `metadata.json` atomically.
    pub fn write_metadata(&self, metadata: &SessionMetadata) -> Result<(), CoreError> {
        let json = serde_json::to_string_pretty(metadata)
            .map_err(|e| CoreError::MemoryError(format!("Failed to serialize metadata: {}", e)))?;
        atomic_write(&self.metadata_path, json.as_bytes())
            .map_err(|e| CoreError::MemoryError(format!("Failed to write metadata: {}", e)))?;
        Ok(())
    }

    /// Reads `metadata.json`.
    pub fn load_metadata(&self) -> Result<SessionMetadata, CoreError> {
        let content = fs::read_to_string(&self.metadata_path)
            .map_err(|e| CoreError::MemoryError(format!("Failed to read metadata: {}", e)))?;
        serde_json::from_str(&content)
            .map_err(|e| CoreError::MemoryError(format!("Failed to deserialize metadata: {}", e)))
    }

    /// Appends a single trajectory event as a JSON line to `trajectory.jsonl`.
    pub fn append_event(&self, event: &TrajectoryEvent) -> Result<(), CoreError> {
        let line = serde_json::to_string(event)
            .map_err(|e| CoreError::MemoryError(format!("Failed to serialize event: {}", e)))?;
        let mut file =
            fs::OpenOptions::new().create(true).append(true).open(&self.trajectory_path).map_err(
                |e| {
                    CoreError::MemoryError(format!(
                        "Failed to open trajectory file {:?}: {}",
                        self.trajectory_path, e
                    ))
                },
            )?;
        writeln!(file, "{}", line).map_err(|e| {
            CoreError::MemoryError(format!("Failed to write trajectory event: {}", e))
        })?;
        Ok(())
    }

    /// Appends a single provider I/O event as a JSON line to `io.jsonl`.
    pub fn append_io_event(&self, event: &ProviderIoEvent) -> Result<(), CoreError> {
        let line = serde_json::to_string(event)
            .map_err(|e| CoreError::MemoryError(format!("Failed to serialize io event: {}", e)))?;
        let mut file =
            fs::OpenOptions::new().create(true).append(true).open(&self.io_log_path).map_err(
                |e| {
                    CoreError::MemoryError(format!(
                        "Failed to open io log file {:?}: {}",
                        self.io_log_path, e
                    ))
                },
            )?;
        writeln!(file, "{}", line)
            .map_err(|e| CoreError::MemoryError(format!("Failed to write io event: {}", e)))?;
        Ok(())
    }

    /// Appends one file-change record as a JSON line to `changes.jsonl`.
    ///
    /// A separate file from `trajectory.jsonl` on purpose: a change carries up
    /// to ~512 KB of file text, and the trajectory is read back in full on
    /// every resume, so mixing them would make every reload pay for every diff
    /// ever shown. Created owner-only (`0600`) because it holds file contents.
    pub fn append_change(&self, record: &serde_json::Value) -> Result<(), CoreError> {
        use std::io::Write as _;
        let line = serde_json::to_string(record)
            .map_err(|e| CoreError::MemoryError(format!("Failed to serialize change: {}", e)))?;
        let mut opts = fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.changes_path).map_err(|e| {
            CoreError::MemoryError(format!(
                "Failed to open changes file {:?}: {}",
                self.changes_path, e
            ))
        })?;
        writeln!(file, "{}", line)
            .map_err(|e| CoreError::MemoryError(format!("Failed to write change: {}", e)))?;
        Ok(())
    }

    /// Reads every record from `changes.jsonl`, oldest first. A missing file is
    /// an empty list, and a line that does not parse is skipped rather than
    /// failing the whole read: a half-written last line (a crash mid-append)
    /// must not stop an old session from reloading.
    pub fn load_changes(&self) -> Vec<serde_json::Value> {
        let Ok(content) = fs::read_to_string(&self.changes_path) else {
            return Vec::new();
        };
        content
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Reads all events from `trajectory.jsonl`. Returns an empty Vec if the file does not exist.
    pub fn load_trajectory(&self) -> Result<Vec<TrajectoryEvent>, CoreError> {
        if !self.trajectory_path.exists() {
            return Ok(Vec::new());
        }
        let content = fs::read_to_string(&self.trajectory_path)
            .map_err(|e| CoreError::MemoryError(format!("Failed to read trajectory: {}", e)))?;
        let mut events = Vec::new();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let event: TrajectoryEvent = serde_json::from_str(line).map_err(|e| {
                CoreError::MemoryError(format!("Failed to deserialize trajectory event: {}", e))
            })?;
            events.push(event);
        }
        Ok(events)
    }

    /// The trajectory events for calls a `code_exec` script made (the ones with a
    /// `parent_tool_call_id`), oldest first.
    ///
    /// A trajectory grows to hundreds of megabytes and almost none of it is nested calls, so
    /// this reads it line by line and parses only the lines that name a parent. A line that
    /// cannot be read is skipped: this feeds the replay of a session, which must not fail
    /// because of one bad record.
    pub fn load_nested_trajectory(&self) -> Vec<TrajectoryEvent> {
        use std::io::BufRead;
        let Ok(file) = fs::File::open(&self.trajectory_path) else {
            return Vec::new();
        };
        std::io::BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter(|line| line.contains("\"parent_tool_call_id\""))
            .filter_map(|line| serde_json::from_str::<TrajectoryEvent>(&line).ok())
            .filter(|event| {
                matches!(
                    event,
                    TrajectoryEvent::ToolUse { parent_tool_call_id: Some(_), .. }
                        | TrajectoryEvent::ToolResult { parent_tool_call_id: Some(_), .. }
                )
            })
            .collect()
    }

    /// Saves the full message history as `messages.json`.
    ///
    /// This file is used for session resume — on reconnect, the
    /// conversation history is restored so the agent can continue.
    /// Saves the message history plus per-message `compactable` flags and
    /// timestamps. The three slices must be the same length (built lockstep on
    /// `Session`).
    pub fn save_messages(
        &self,
        messages: &[Message],
        compactable: &[bool],
        times: &[chrono::DateTime<chrono::Utc>],
    ) -> Result<(), CoreError> {
        let stored: Vec<StoredMessageEnvelope> = messages
            .iter()
            .enumerate()
            .map(|(i, m)| StoredMessageEnvelope {
                message: StoredMessage::from(m),
                compactable: compactable.get(i).copied().unwrap_or(true),
                ts: times.get(i).copied().unwrap_or_else(chrono::Utc::now),
            })
            .collect();
        let json = serde_json::to_string_pretty(&stored)
            .map_err(|e| CoreError::MemoryError(format!("Failed to serialize messages: {}", e)))?;
        atomic_write(&self.messages_path, json.as_bytes())
            .map_err(|e| CoreError::MemoryError(format!("Failed to write messages: {}", e)))?;
        Ok(())
    }

    /// Loads the message history from `messages.json` along with per-message
    /// `compactable` flags and timestamps (defaulted for legacy files).
    ///
    /// Returns empty vectors if the file does not exist.
    #[allow(clippy::type_complexity)]
    pub fn load_messages(
        &self,
    ) -> Result<(Vec<Message>, Vec<bool>, Vec<chrono::DateTime<chrono::Utc>>), CoreError> {
        if !self.messages_path.exists() {
            return Ok((Vec::new(), Vec::new(), Vec::new()));
        }
        let json = fs::read_to_string(&self.messages_path)
            .map_err(|e| CoreError::MemoryError(format!("Failed to read messages: {}", e)))?;
        let stored: Vec<StoredMessageEnvelope> = serde_json::from_str(&json).map_err(|e| {
            CoreError::MemoryError(format!("Failed to deserialize messages: {}", e))
        })?;
        let mut messages = Vec::with_capacity(stored.len());
        let mut compactable = Vec::with_capacity(stored.len());
        let mut times = Vec::with_capacity(stored.len());
        for env in &stored {
            messages.push(env.message.to_aisdk_message());
            compactable.push(env.compactable);
            times.push(env.ts);
        }
        Ok((messages, compactable, times))
    }

    /// Writes the plan as JSON Lines (one `PlanItem` per line) to `plan.jsonl`.
    pub fn save_plan(&self, plan: &[crate::plan::PlanItem]) -> Result<(), CoreError> {
        let mut buf = String::new();
        for item in plan {
            let line = serde_json::to_string(item).map_err(|e| {
                CoreError::MemoryError(format!("Failed to serialize plan item: {}", e))
            })?;
            buf.push_str(&line);
            buf.push('\n');
        }
        atomic_write(&self.plan_path, buf.as_bytes())
            .map_err(|e| CoreError::MemoryError(format!("Failed to write plan: {}", e)))?;
        Ok(())
    }

    /// Loads the plan from `plan.jsonl`. Returns an empty Vec when the file is
    /// absent. Blank lines are skipped.
    pub fn load_plan(&self) -> Result<Vec<crate::plan::PlanItem>, CoreError> {
        if !self.plan_path.exists() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(&self.plan_path)
            .map_err(|e| CoreError::MemoryError(format!("Failed to read plan: {}", e)))?;
        let mut items = Vec::new();
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let item: crate::plan::PlanItem = serde_json::from_str(line).map_err(|e| {
                CoreError::MemoryError(format!("Failed to deserialize plan item: {}", e))
            })?;
            items.push(item);
        }
        Ok(items)
    }

    /// Lists all session IDs for a given project directory.
    pub fn list_sessions(base_dir: &Path, project_name: &str) -> Result<Vec<String>, CoreError> {
        let project_dir = base_dir.join("sessions").join(project_name);
        if !project_dir.exists() {
            return Ok(Vec::new());
        }
        let mut sessions = Vec::new();
        let entries = fs::read_dir(&project_dir).map_err(|e| {
            CoreError::MemoryError(format!("Failed to read project dir {:?}: {}", project_dir, e))
        })?;
        for entry in entries {
            let entry = entry
                .map_err(|e| CoreError::MemoryError(format!("Failed to read dir entry: {}", e)))?;
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && let Some(name) = entry.file_name().to_str()
            {
                sessions.push(name.to_string());
            }
        }
        Ok(sessions)
    }

    /// Lists every project name with at least one persisted session under
    /// `base_dir/sessions/` -- one entry per subdirectory of `sessions/`,
    /// each of which is itself a project's session collection (see
    /// [`Self::list_sessions`]). Used for a `session/list` that must
    /// enumerate sessions across every project, not just one. Returns an
    /// empty Vec when `base_dir/sessions/` does not exist yet (nothing has
    /// ever been persisted).
    pub fn list_projects(base_dir: &Path) -> Result<Vec<String>, CoreError> {
        let sessions_dir = base_dir.join("sessions");
        if !sessions_dir.exists() {
            return Ok(Vec::new());
        }
        let mut projects = Vec::new();
        let entries = fs::read_dir(&sessions_dir).map_err(|e| {
            CoreError::MemoryError(format!("Failed to read sessions dir {:?}: {}", sessions_dir, e))
        })?;
        for entry in entries {
            let entry = entry
                .map_err(|e| CoreError::MemoryError(format!("Failed to read dir entry: {}", e)))?;
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && let Some(name) = entry.file_name().to_str()
            {
                projects.push(name.to_string());
            }
        }
        Ok(projects)
    }

    /// Returns the session directory path.
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// Returns the session's genuine last-activity timestamp: the mtime of
    /// `messages.json`, which `save_messages` rewrites atomically on every
    /// `add_message`/`add_messages` call (see that method's doc comment --
    /// persisted immediately, not just at end-of-turn). This is a more
    /// reliable "last activity" signal than tracking a separate persisted
    /// field that could itself drift out of sync with the messages file --
    /// there is exactly one write path to keep consistent with, the one
    /// that already exists.
    ///
    /// Falls back to `metadata.json`'s own mtime for a session that has
    /// metadata but no messages yet (freshly created, no turn run), and to
    /// `None` if neither file's mtime is readable (e.g. a filesystem that
    /// doesn't report mtimes, or a permissions issue) -- callers treat that
    /// as "unknown", not as an error that should fail the whole request.
    pub fn last_activity_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let mtime = |p: &Path| fs::metadata(p).ok()?.modified().ok();
        mtime(&self.messages_path)
            .or_else(|| mtime(&self.metadata_path))
            .map(chrono::DateTime::<chrono::Utc>::from)
    }

    /// Exports the trajectory in the specified format.
    pub fn export_trajectory(&self, format: ExportFormat) -> Result<String, CoreError> {
        let metadata = self.load_metadata()?;
        let events = self.load_trajectory()?;

        match format {
            ExportFormat::Jsonl => self.export_jsonl(&events),
            ExportFormat::Markdown => self.export_markdown(&metadata, &events),
        }
    }

    /// Exports trajectory as raw JSONL (one JSON object per line).
    fn export_jsonl(&self, events: &[TrajectoryEvent]) -> Result<String, CoreError> {
        let mut output = String::new();
        for event in events {
            let line = serde_json::to_string(event)
                .map_err(|e| CoreError::MemoryError(format!("Failed to serialize event: {}", e)))?;
            output.push_str(&line);
            output.push('\n');
        }
        Ok(output)
    }

    /// Exports trajectory as human-readable Markdown with metadata header.
    fn export_markdown(
        &self,
        metadata: &SessionMetadata,
        events: &[TrajectoryEvent],
    ) -> Result<String, CoreError> {
        let mut output = String::new();

        output.push_str("# Session Trajectory\n\n");

        output.push_str("## Metadata\n\n");
        output.push_str(&format!("- **Name:** {}\n", metadata.name));
        output.push_str(&format!("- **ID:** {}\n", metadata.id));
        output
            .push_str(&format!("- **Model:** {}\n", metadata.model.as_deref().unwrap_or("(none)")));
        output.push_str(&format!("- **Status:** {:?}\n", metadata.status));
        output.push_str(&format!("- **Created:** {}\n", metadata.created_at));
        output.push_str(&format!("- **Project:** {}\n\n", metadata.project_name));

        output.push_str("## Conversation\n\n");

        for event in events {
            match event {
                TrajectoryEvent::User { timestamp, content } => {
                    output.push_str(&format!("### User ({})\n\n", timestamp));
                    output.push_str(content);
                    output.push_str("\n\n");
                }
                TrajectoryEvent::Assistant { timestamp, content, .. } => {
                    output.push_str(&format!("### Assistant ({})\n\n", timestamp));
                    output.push_str(content);
                    output.push_str("\n\n");
                }
                TrajectoryEvent::ToolUse {
                    timestamp,
                    tool_name,
                    arguments,
                    tool_call_id,
                    parent_tool_call_id,
                } => {
                    output.push_str(&format!("### Tool Use: {} ({})\n\n", tool_name, timestamp));
                    if let Some(id) = tool_call_id {
                        output.push_str(&format!("**Call ID:** {}\n\n", id));
                    }
                    if let Some(parent) = parent_tool_call_id {
                        output.push_str(&format!("**Made by script call:** {}\n\n", parent));
                    }
                    output.push_str("**Arguments:**\n\n```json\n");
                    output.push_str(&serde_json::to_string_pretty(arguments).map_err(|e| {
                        CoreError::MemoryError(format!("Failed to serialize arguments: {}", e))
                    })?);
                    output.push_str("\n```\n\n");
                }
                TrajectoryEvent::ToolResult {
                    timestamp,
                    tool_name,
                    content,
                    is_error,
                    tool_call_id,
                    parent_tool_call_id,
                } => {
                    let status = if *is_error { "Error" } else { "Result" };
                    output.push_str(&format!(
                        "### Tool {}: {} ({})\n\n",
                        status, tool_name, timestamp
                    ));
                    if let Some(id) = tool_call_id {
                        output.push_str(&format!("**Call ID:** {}\n\n", id));
                    }
                    if let Some(parent) = parent_tool_call_id {
                        output.push_str(&format!("**Made by script call:** {}\n\n", parent));
                    }
                    output.push_str("**Content:**\n\n```\n");
                    let content_str = match content {
                        serde_json::Value::String(s) => s.clone(),
                        _ => serde_json::to_string_pretty(content).map_err(|e| {
                            CoreError::MemoryError(format!("Failed to serialize content: {}", e))
                        })?,
                    };
                    output.push_str(&content_str);
                    output.push_str("\n```\n\n");
                }
                TrajectoryEvent::Error { timestamp, message } => {
                    output.push_str(&format!("### Error ({})\n\n", timestamp));
                    output.push_str("```\n");
                    output.push_str(message);
                    output.push_str("\n```\n\n");
                }
                TrajectoryEvent::Compaction { timestamp, summarized_count } => {
                    output.push_str(&format!("### Compaction ({})\n\n", timestamp));
                    output.push_str(&format!(
                        "Summarized {} earlier message(s) into a single summary.\n\n",
                        summarized_count
                    ));
                }
            }
        }

        Ok(output)
    }
}

/// Writes `contents` to `path` atomically by writing to a sibling `*.tmp`
/// file, flushing it, then renaming over the target. `rename` is atomic on the
/// same filesystem, so a crash mid-write leaves the original file intact rather
/// than a truncated one.
pub(crate) fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let tmp_path = match path.extension() {
        Some(ext) => path.with_extension(format!("{}.tmp", ext.to_string_lossy())),
        None => path.with_extension("tmp"),
    };

    {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
    }

    match fs::rename(&tmp_path, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    // ---- changes.jsonl ----------------------------------------------------

    fn store_in(dir: &Path) -> SessionStore {
        SessionStore::new(dir, "proj", "sess-changes").unwrap()
    }

    #[test]
    fn changes_round_trip_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        for n in 0..3 {
            store
                .append_change(&serde_json::json!({"toolCallId": format!("c{n}"), "n": n}))
                .unwrap();
        }
        let loaded = store.load_changes();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0]["toolCallId"], "c0");
        assert_eq!(loaded[2]["n"], 2);
    }

    #[test]
    fn a_session_with_no_changes_loads_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        assert!(store_in(dir.path()).load_changes().is_empty());
    }

    #[test]
    fn a_torn_last_line_does_not_stop_the_rest_loading() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        store.append_change(&serde_json::json!({"toolCallId": "ok"})).unwrap();
        // A crash mid-append leaves a partial line.
        let mut f = std::fs::OpenOptions::new().append(true).open(&store.changes_path).unwrap();
        std::io::Write::write_all(&mut f, b"{\"toolCallId\": \"half").unwrap();
        let loaded = store.load_changes();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0]["toolCallId"], "ok");
    }

    #[cfg(unix)]
    #[test]
    fn the_changes_file_holds_file_contents_so_it_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        store.append_change(&serde_json::json!({"x": 1})).unwrap();
        let mode = std::fs::metadata(&store.changes_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "group/other must have no access, got {mode:o}");
    }

    #[test]
    fn changes_are_kept_out_of_the_trajectory() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        store.append_change(&serde_json::json!({"big": "x".repeat(10_000)})).unwrap();
        assert!(store.load_trajectory().unwrap().is_empty());
        assert!(
            !store.trajectory_path.exists()
                || std::fs::metadata(&store.trajectory_path).unwrap().len() == 0
        );
    }

    use super::*;
    use tempfile::tempdir;

    fn make_store(dir: &Path) -> SessionStore {
        SessionStore::new(dir, "test-project", "session-1").unwrap()
    }

    fn make_metadata() -> SessionMetadata {
        SessionMetadata {
            id: "session-1".to_string(),
            name: "Test Session".to_string(),
            created_at: "2026-05-23T10:00:00Z".to_string(),
            model: Some("gpt-4o".to_string()),
            status: SessionStatus::Active,
            project_name: "test-project".to_string(),
            mode: None,
            config: HashMap::new(),
            cwd: None,
            project_id: None,
            owner: None,
        }
    }

    #[test]
    fn test_session_store_creates_directory_structure() {
        let dir = tempdir().unwrap();
        let store = SessionStore::new(dir.path(), "test-project", "session-1").unwrap();
        store.init_metadata(&make_metadata()).unwrap();
        store
            .append_event(&TrajectoryEvent::User {
                timestamp: "2026-05-23T10:00:00Z".to_string(),
                content: "test".to_string(),
            })
            .unwrap();
        assert!(store.session_dir().exists());
        assert!(store.session_dir().join("metadata.json").is_file());
        assert!(store.session_dir().join("trajectory.jsonl").is_file());
    }

    #[test]
    fn test_write_and_load_metadata() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        let metadata = make_metadata();

        store.write_metadata(&metadata).unwrap();
        let loaded = store.load_metadata().unwrap();

        assert_eq!(loaded.id, "session-1");
        assert_eq!(loaded.name, "Test Session");
        assert_eq!(loaded.status, SessionStatus::Active);
        assert_eq!(loaded.model, Some("gpt-4o".to_string()));
    }

    #[test]
    fn test_init_metadata_idempotent() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        let m1 = make_metadata();
        store.init_metadata(&m1).unwrap();

        let m2 = SessionMetadata {
            name: "Updated".to_string(),
            status: SessionStatus::Completed,
            ..m1.clone()
        };
        store.init_metadata(&m2).unwrap();

        let loaded = store.load_metadata().unwrap();
        assert_eq!(loaded.name, "Updated");
        assert_eq!(loaded.status, SessionStatus::Completed);
    }

    #[test]
    fn test_append_and_load_trajectory() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        store
            .append_event(&TrajectoryEvent::User {
                timestamp: "2026-05-23T10:00:00Z".to_string(),
                content: "Hello".to_string(),
            })
            .unwrap();
        store
            .append_event(&TrajectoryEvent::Assistant {
                timestamp: "2026-05-23T10:00:01Z".to_string(),
                content: "Hi there!".to_string(),
                reasoning_content: None,
            })
            .unwrap();

        let events = store.load_trajectory().unwrap();
        assert_eq!(events.len(), 2);

        match &events[0] {
            TrajectoryEvent::User { content, .. } => assert_eq!(content, "Hello"),
            _ => panic!("Expected User event"),
        }
        match &events[1] {
            TrajectoryEvent::Assistant { content, .. } => assert_eq!(content, "Hi there!"),
            _ => panic!("Expected Assistant event"),
        }
    }

    #[test]
    fn test_append_tool_use_and_result() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        store
            .append_event(&TrajectoryEvent::ToolUse {
                timestamp: "2026-05-23T10:00:02Z".to_string(),
                tool_name: "file_read".to_string(),
                arguments: serde_json::json!({ "path": "/tmp/test.txt" }),
                tool_call_id: Some("call-1".to_string()),
                parent_tool_call_id: None,
            })
            .unwrap();
        store
            .append_event(&TrajectoryEvent::ToolResult {
                timestamp: "2026-05-23T10:00:03Z".to_string(),
                tool_name: "file_read".to_string(),
                content: serde_json::json!({ "content": "file contents" }),
                is_error: false,
                tool_call_id: Some("call-1".to_string()),
                parent_tool_call_id: None,
            })
            .unwrap();

        let events = store.load_trajectory().unwrap();
        assert_eq!(events.len(), 2);

        match &events[0] {
            TrajectoryEvent::ToolUse { tool_name, tool_call_id, .. } => {
                assert_eq!(tool_name, "file_read");
                assert_eq!(tool_call_id.as_deref(), Some("call-1"));
            }
            _ => panic!("Expected ToolUse event"),
        }
        match &events[1] {
            TrajectoryEvent::ToolResult { is_error, .. } => {
                assert!(!is_error);
            }
            _ => panic!("Expected ToolResult event"),
        }
    }

    #[test]
    fn a_call_the_model_made_serialises_exactly_as_before_and_an_old_line_still_loads() {
        let use_event = TrajectoryEvent::ToolUse {
            timestamp: "t".into(),
            tool_name: "file_read".into(),
            arguments: serde_json::json!({ "path": "/p" }),
            tool_call_id: Some("c1".into()),
            parent_tool_call_id: None,
        };
        assert_eq!(
            serde_json::to_string(&use_event).unwrap(),
            r#"{"type":"tool_use","timestamp":"t","tool_name":"file_read","arguments":{"path":"/p"},"tool_call_id":"c1"}"#,
            "no parent key is written for a call the model made itself"
        );
        let old_line = r#"{"type":"tool_result","timestamp":"t","tool_name":"x","content":{},"is_error":false,"tool_call_id":"c1"}"#;
        let loaded: TrajectoryEvent = serde_json::from_str(old_line).unwrap();
        assert!(matches!(loaded, TrajectoryEvent::ToolResult { parent_tool_call_id: None, .. }));
    }

    #[test]
    fn a_script_calls_parent_is_written_and_read_back() {
        let event = TrajectoryEvent::ToolResult {
            timestamp: "t".into(),
            tool_name: "file_write".into(),
            content: serde_json::json!({}),
            is_error: false,
            tool_call_id: Some("s.1".into()),
            parent_tool_call_id: Some("s".into()),
        };
        let line = serde_json::to_string(&event).unwrap();
        assert!(line.contains(r#""parent_tool_call_id":"s""#), "{line}");
        let back: TrajectoryEvent = serde_json::from_str(&line).unwrap();
        assert!(
            matches!(back, TrajectoryEvent::ToolResult { parent_tool_call_id: Some(ref p), .. } if p == "s")
        );
    }

    #[test]
    fn nested_trajectory_keeps_only_script_calls_and_survives_a_bad_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = make_store(dir.path());
        let own = |id: &str| TrajectoryEvent::ToolUse {
            timestamp: "t".into(),
            tool_name: "shell_exec".into(),
            // A model-made call whose arguments merely mention the field name.
            arguments: serde_json::json!({ "command": "grep parent_tool_call_id" }),
            tool_call_id: Some(id.into()),
            parent_tool_call_id: None,
        };
        let nested_use = TrajectoryEvent::ToolUse {
            timestamp: "t".into(),
            tool_name: "file_read".into(),
            arguments: serde_json::json!({}),
            tool_call_id: Some("s.0".into()),
            parent_tool_call_id: Some("s".into()),
        };
        let nested_result = TrajectoryEvent::ToolResult {
            timestamp: "t".into(),
            tool_name: "file_read".into(),
            content: serde_json::json!("body"),
            is_error: false,
            tool_call_id: Some("s.0".into()),
            parent_tool_call_id: Some("s".into()),
        };
        store.append_event(&own("a")).unwrap();
        store.append_event(&nested_use).unwrap();
        // A torn line that names the field must not stop the rest loading.
        let mut file = fs::OpenOptions::new().append(true).open(&store.trajectory_path).unwrap();
        writeln!(file, "{{\"type\":\"tool_use\",\"parent_tool_call_id\":\"s\"").unwrap();
        store.append_event(&nested_result).unwrap();
        store.append_event(&own("b")).unwrap();

        let nested = store.load_nested_trajectory();
        assert_eq!(nested.len(), 2);
        assert!(
            matches!(&nested[0], TrajectoryEvent::ToolUse { tool_call_id: Some(id), .. } if id == "s.0")
        );
        assert!(
            matches!(&nested[1], TrajectoryEvent::ToolResult { tool_call_id: Some(id), .. } if id == "s.0")
        );
        assert_eq!(
            store.load_trajectory().map(|all| all.len()).ok(),
            None,
            "the full load rejects the torn line"
        );
    }

    #[test]
    fn nested_trajectory_of_a_session_without_one_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(make_store(dir.path()).load_nested_trajectory().is_empty());
    }

    #[test]
    fn test_load_trajectory_nonexistent_file() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        // Don't write anything — file doesn't exist
        let events = store.load_trajectory().unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn test_load_trajectory_empty_file() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        // Create empty file
        fs::write(store.trajectory_path.as_path(), "").unwrap();
        let events = store.load_trajectory().unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn test_list_sessions_empty() {
        let dir = tempdir().unwrap();
        let sessions = SessionStore::list_sessions(dir.path(), "empty-project").unwrap();
        assert!(sessions.is_empty());
    }

    #[test]
    fn test_list_sessions_with_sessions() {
        let dir = tempdir().unwrap();
        SessionStore::new(dir.path(), "multi-project", "session-a").unwrap();
        SessionStore::new(dir.path(), "multi-project", "session-b").unwrap();

        let mut sessions = SessionStore::list_sessions(dir.path(), "multi-project").unwrap();
        sessions.sort();
        assert_eq!(sessions, vec!["session-a", "session-b"]);
    }

    #[test]
    fn test_list_projects_empty_when_sessions_dir_does_not_exist() {
        let dir = tempdir().unwrap();
        let projects = SessionStore::list_projects(dir.path()).unwrap();
        assert!(projects.is_empty());
    }

    #[test]
    fn test_list_projects_lists_every_project_directory() {
        let dir = tempdir().unwrap();
        SessionStore::new(dir.path(), "project-a", "s1").unwrap();
        SessionStore::new(dir.path(), "project-b", "s2").unwrap();

        let mut projects = SessionStore::list_projects(dir.path()).unwrap();
        projects.sort();
        assert_eq!(projects, vec!["project-a", "project-b"]);
    }

    #[test]
    fn test_load_metadata_not_found() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        // load_metadata() on store without metadata should fail
        let result = store.load_metadata();
        assert!(result.is_err());
    }

    #[test]
    fn test_trajectory_event_serialization_roundtrip() {
        let event = TrajectoryEvent::User {
            timestamp: "2026-05-23T10:00:00Z".to_string(),
            content: "Hello\nWorld".to_string(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: TrajectoryEvent = serde_json::from_str(&json).unwrap();
        match parsed {
            TrajectoryEvent::User { content, .. } => assert_eq!(content, "Hello\nWorld"),
            _ => panic!("Expected User event"),
        }
    }

    #[test]
    fn test_session_store_create() {
        let dir = tempdir().unwrap();
        let store = SessionStore::new(dir.path(), "test-project", "session-create").unwrap();
        store.init_metadata(&make_metadata()).unwrap();
        store
            .append_event(&TrajectoryEvent::User {
                timestamp: "2026-05-23T10:00:00Z".to_string(),
                content: "test".to_string(),
            })
            .unwrap();

        assert!(store.session_dir().exists());
        assert!(store.session_dir().join("metadata.json").exists());
        assert!(store.session_dir().join("metadata.json").is_file());
        assert!(store.session_dir().join("trajectory.jsonl").exists());
        assert!(store.session_dir().join("trajectory.jsonl").is_file());
    }

    #[test]
    fn test_metadata_round_trip() {
        let dir = tempdir().unwrap();
        let store = SessionStore::new(dir.path(), "test-project", "session-roundtrip").unwrap();

        let metadata = SessionMetadata {
            id: "session-roundtrip".to_string(),
            name: "Round Trip Test".to_string(),
            created_at: "2026-05-24T12:00:00Z".to_string(),
            model: Some("claude-3-opus".to_string()),
            status: SessionStatus::Active,
            project_name: "test-project".to_string(),
            mode: None,
            config: HashMap::new(),
            cwd: None,
            project_id: None,
            owner: None,
        };

        store.write_metadata(&metadata).unwrap();
        let loaded = store.load_metadata().unwrap();

        assert_eq!(loaded.id, metadata.id);
        assert_eq!(loaded.name, metadata.name);
        assert_eq!(loaded.created_at, metadata.created_at);
        assert_eq!(loaded.model, metadata.model);
        assert_eq!(loaded.status, metadata.status);
        assert_eq!(loaded.project_name, metadata.project_name);
    }

    #[test]
    fn test_trajectory_append_and_read() {
        let dir = tempdir().unwrap();
        let store = SessionStore::new(dir.path(), "test-project", "session-trajectory").unwrap();

        let event1 = TrajectoryEvent::User {
            timestamp: "2026-05-24T10:00:00Z".to_string(),
            content: "First message".to_string(),
        };
        let event2 = TrajectoryEvent::Assistant {
            timestamp: "2026-05-24T10:00:01Z".to_string(),
            content: "First response".to_string(),
            reasoning_content: None,
        };
        let event3 = TrajectoryEvent::ToolUse {
            timestamp: "2026-05-24T10:00:02Z".to_string(),
            tool_name: "file_read".to_string(),
            arguments: serde_json::json!({ "path": "/test.txt" }),
            tool_call_id: Some("call-1".to_string()),
            parent_tool_call_id: None,
        };

        store.append_event(&event1).unwrap();
        store.append_event(&event2).unwrap();
        store.append_event(&event3).unwrap();

        let events = store.load_trajectory().unwrap();
        assert_eq!(events.len(), 3);

        match &events[0] {
            TrajectoryEvent::User { timestamp, content } => {
                assert_eq!(timestamp, "2026-05-24T10:00:00Z");
                assert_eq!(content, "First message");
            }
            _ => panic!("Expected User event"),
        }
        match &events[1] {
            TrajectoryEvent::Assistant { timestamp, content, .. } => {
                assert_eq!(timestamp, "2026-05-24T10:00:01Z");
                assert_eq!(content, "First response");
            }
            _ => panic!("Expected Assistant event"),
        }
        match &events[2] {
            TrajectoryEvent::ToolUse { timestamp, tool_name, tool_call_id, .. } => {
                assert_eq!(timestamp, "2026-05-24T10:00:02Z");
                assert_eq!(tool_name, "file_read");
                assert_eq!(tool_call_id.as_deref(), Some("call-1"));
            }
            _ => panic!("Expected ToolUse event"),
        }
    }

    #[test]
    fn test_list_sessions() {
        let dir = tempdir().unwrap();

        SessionStore::new(dir.path(), "list-project", "session-1").unwrap();
        SessionStore::new(dir.path(), "list-project", "session-2").unwrap();
        SessionStore::new(dir.path(), "list-project", "session-3").unwrap();

        let mut sessions = SessionStore::list_sessions(dir.path(), "list-project").unwrap();
        sessions.sort();

        assert_eq!(sessions.len(), 3);
        assert_eq!(sessions, vec!["session-1", "session-2", "session-3"]);
    }

    #[test]
    fn test_export_jsonl_format() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        store.init_metadata(&make_metadata()).unwrap();

        store
            .append_event(&TrajectoryEvent::User {
                timestamp: "2026-05-24T10:00:00Z".to_string(),
                content: "Hello".to_string(),
            })
            .unwrap();
        store
            .append_event(&TrajectoryEvent::Assistant {
                timestamp: "2026-05-24T10:00:01Z".to_string(),
                content: "Hi there!".to_string(),
                reasoning_content: None,
            })
            .unwrap();

        let jsonl = store.export_trajectory(ExportFormat::Jsonl).unwrap();
        let lines: Vec<&str> = jsonl.lines().collect();
        assert_eq!(lines.len(), 2);

        let event1: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(event1["type"], "user");
        assert_eq!(event1["content"], "Hello");

        let event2: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(event2["type"], "assistant");
        assert_eq!(event2["content"], "Hi there!");
    }

    #[test]
    fn test_export_markdown_metadata() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        store.init_metadata(&make_metadata()).unwrap();

        let md = store.export_trajectory(ExportFormat::Markdown).unwrap();

        assert!(md.contains("# Session Trajectory"));
        assert!(md.contains("## Metadata"));
        assert!(md.contains("**Name:** Test Session"));
        assert!(md.contains("**ID:** session-1"));
        assert!(md.contains("**Model:** gpt-4o"));
        assert!(md.contains("**Status:** Active"));
        assert!(md.contains("**Created:** 2026-05-23T10:00:00Z"));
        assert!(md.contains("**Project:** test-project"));
        assert!(md.contains("## Conversation"));
    }

    #[test]
    fn test_export_markdown_conversation() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        store.init_metadata(&make_metadata()).unwrap();

        store
            .append_event(&TrajectoryEvent::User {
                timestamp: "2026-05-24T10:00:00Z".to_string(),
                content: "Hello, AI!".to_string(),
            })
            .unwrap();
        store
            .append_event(&TrajectoryEvent::Assistant {
                timestamp: "2026-05-24T10:00:01Z".to_string(),
                content: "Hello human!".to_string(),
                reasoning_content: None,
            })
            .unwrap();

        let md = store.export_trajectory(ExportFormat::Markdown).unwrap();

        assert!(md.contains("### User (2026-05-24T10:00:00Z)"));
        assert!(md.contains("Hello, AI!"));
        assert!(md.contains("### Assistant (2026-05-24T10:00:01Z)"));
        assert!(md.contains("Hello human!"));
    }

    #[test]
    fn test_export_markdown_tool_events() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        store.init_metadata(&make_metadata()).unwrap();

        store
            .append_event(&TrajectoryEvent::ToolUse {
                timestamp: "2026-05-24T10:00:02Z".to_string(),
                tool_name: "file_read".to_string(),
                arguments: serde_json::json!({ "path": "/tmp/test.txt" }),
                tool_call_id: Some("call-1".to_string()),
                parent_tool_call_id: None,
            })
            .unwrap();
        store
            .append_event(&TrajectoryEvent::ToolResult {
                timestamp: "2026-05-24T10:00:03Z".to_string(),
                tool_name: "file_read".to_string(),
                content: serde_json::json!({ "content": "file contents" }),
                is_error: false,
                tool_call_id: Some("call-1".to_string()),
                parent_tool_call_id: None,
            })
            .unwrap();

        let md = store.export_trajectory(ExportFormat::Markdown).unwrap();

        assert!(md.contains("### Tool Use: file_read (2026-05-24T10:00:02Z)"));
        assert!(md.contains("**Call ID:** call-1"));
        assert!(md.contains("**Arguments:**"));
        assert!(md.contains("### Tool Result: file_read (2026-05-24T10:00:03Z)"));
        assert!(md.contains("file contents"));
    }

    #[test]
    fn test_export_markdown_tool_error() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        store.init_metadata(&make_metadata()).unwrap();

        store
            .append_event(&TrajectoryEvent::ToolResult {
                timestamp: "2026-05-24T10:00:04Z".to_string(),
                tool_name: "file_write".to_string(),
                content: serde_json::json!({ "error": "Permission denied" }),
                is_error: true,
                tool_call_id: Some("call-2".to_string()),
                parent_tool_call_id: None,
            })
            .unwrap();

        let md = store.export_trajectory(ExportFormat::Markdown).unwrap();

        assert!(md.contains("### Tool Error: file_write (2026-05-24T10:00:04Z)"));
    }

    #[test]
    fn test_error_event_roundtrip_and_export() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        store.init_metadata(&make_metadata()).unwrap();

        store
            .append_event(&TrajectoryEvent::Error {
                timestamp: "2026-06-22T15:20:34Z".to_string(),
                message: "provider call failed: connection reset".to_string(),
            })
            .unwrap();

        let events = store.load_trajectory().unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            TrajectoryEvent::Error { timestamp, message } => {
                assert_eq!(timestamp, "2026-06-22T15:20:34Z");
                assert_eq!(message, "provider call failed: connection reset");
            }
            other => panic!("expected Error event, got {:?}", other),
        }

        let md = store.export_trajectory(ExportFormat::Markdown).unwrap();
        assert!(md.contains("### Error (2026-06-22T15:20:34Z)"));
        assert!(md.contains("provider call failed: connection reset"));
    }

    #[test]
    fn test_append_io_events() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        store
            .append_io_event(&ProviderIoEvent::Request {
                timestamp: "2026-06-22T15:20:34Z".to_string(),
                message_count: 2,
                base_count: 0,
                messages: serde_json::json!([{ "role": "user", "content": "hi" }]),
            })
            .unwrap();
        let raw_response = serde_json::json!({
            "text": "hello",
            "tool_calls": [{ "name": "file_read", "arguments": { "path": "a.rs" }, "id": "call_1" }],
            "tool_results": [],
            "is_finished": false,
            "reasoning_content": "thinking",
            "usage": { "input_tokens": 8, "output_tokens": 3, "cache_read_tokens": 0, "cache_creation_tokens": 0 }
        });
        store
            .append_io_event(&ProviderIoEvent::Response {
                timestamp: "2026-06-22T15:20:35Z".to_string(),
                response: raw_response.clone(),
            })
            .unwrap();
        store
            .append_io_event(&ProviderIoEvent::Error {
                timestamp: "2026-06-22T15:20:36Z".to_string(),
                message: "deepseek: empty response".to_string(),
            })
            .unwrap();

        let io_path = store.session_dir().join("io.jsonl");
        assert!(io_path.is_file());
        let content = fs::read_to_string(&io_path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3);

        let first: ProviderIoEvent = serde_json::from_str(lines[0]).unwrap();
        assert!(matches!(first, ProviderIoEvent::Request { message_count: 2, .. }));
        let second: ProviderIoEvent = serde_json::from_str(lines[1]).unwrap();
        match second {
            ProviderIoEvent::Response { response, .. } => {
                assert_eq!(response, raw_response);
            }
            other => panic!("expected Response io event, got {:?}", other),
        }
        let third: ProviderIoEvent = serde_json::from_str(lines[2]).unwrap();
        match third {
            ProviderIoEvent::Error { message, .. } => {
                assert_eq!(message, "deepseek: empty response");
            }
            other => panic!("expected Error io event, got {:?}", other),
        }
    }

    #[test]
    fn test_append_io_stream_chunks_and_final() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        // Simulate a multi-chunk streaming response: reasoning first, then text.
        store
            .append_io_event(&ProviderIoEvent::StreamChunk {
                timestamp: "2026-07-17T10:00:00Z".to_string(),
                seq: 1,
                delta_type: "reasoning_delta".to_string(),
                content: "Let me think".to_string(),
            })
            .unwrap();
        store
            .append_io_event(&ProviderIoEvent::StreamChunk {
                timestamp: "2026-07-17T10:00:00Z".to_string(),
                seq: 2,
                delta_type: "reasoning_delta".to_string(),
                content: " about this...".to_string(),
            })
            .unwrap();
        store
            .append_io_event(&ProviderIoEvent::StreamChunk {
                timestamp: "2026-07-17T10:00:01Z".to_string(),
                seq: 3,
                delta_type: "text_delta".to_string(),
                content: "The".to_string(),
            })
            .unwrap();
        store
            .append_io_event(&ProviderIoEvent::StreamChunk {
                timestamp: "2026-07-17T10:00:01Z".to_string(),
                seq: 4,
                delta_type: "text_delta".to_string(),
                content: " answer is 42.".to_string(),
            })
            .unwrap();
        store
            .append_io_event(&ProviderIoEvent::StreamFinal {
                timestamp: "2026-07-17T10:00:02Z".to_string(),
                text: "The answer is 42.".to_string(),
                reasoning_content: Some("Let me think about this...".to_string()),
            })
            .unwrap();

        let io_path = store.session_dir().join("io.jsonl");
        assert!(io_path.is_file());
        let content = fs::read_to_string(&io_path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 5);

        // Deserialize and verify each line.
        let events: Vec<ProviderIoEvent> =
            lines.iter().map(|l| serde_json::from_str(l).unwrap()).collect();

        // Chunk 1: reasoning_delta
        match &events[0] {
            ProviderIoEvent::StreamChunk { seq, delta_type, content, .. } => {
                assert_eq!(*seq, 1);
                assert_eq!(delta_type, "reasoning_delta");
                assert_eq!(content, "Let me think");
            }
            other => panic!("expected StreamChunk at index 0, got {:?}", other),
        }
        // Chunk 2: reasoning_delta
        match &events[1] {
            ProviderIoEvent::StreamChunk { seq, delta_type, content, .. } => {
                assert_eq!(*seq, 2);
                assert_eq!(delta_type, "reasoning_delta");
                assert_eq!(content, " about this...");
            }
            other => panic!("expected StreamChunk at index 1, got {:?}", other),
        }
        // Chunk 3: text_delta
        match &events[2] {
            ProviderIoEvent::StreamChunk { seq, delta_type, content, .. } => {
                assert_eq!(*seq, 3);
                assert_eq!(delta_type, "text_delta");
                assert_eq!(content, "The");
            }
            other => panic!("expected StreamChunk at index 2, got {:?}", other),
        }
        // Chunk 4: text_delta
        match &events[3] {
            ProviderIoEvent::StreamChunk { seq, delta_type, content, .. } => {
                assert_eq!(*seq, 4);
                assert_eq!(delta_type, "text_delta");
                assert_eq!(content, " answer is 42.");
            }
            other => panic!("expected StreamChunk at index 3, got {:?}", other),
        }
        // StreamFinal
        match &events[4] {
            ProviderIoEvent::StreamFinal { text, reasoning_content, .. } => {
                assert_eq!(text, "The answer is 42.");
                assert_eq!(reasoning_content.as_deref(), Some("Let me think about this..."));
            }
            other => panic!("expected StreamFinal at index 4, got {:?}", other),
        }
    }

    #[test]
    fn test_stream_chunk_serialization_format() {
        let chunk = ProviderIoEvent::StreamChunk {
            timestamp: "2026-07-17T10:00:00Z".to_string(),
            seq: 1,
            delta_type: "text_delta".to_string(),
            content: "hello".to_string(),
        };
        let json = serde_json::to_string(&chunk).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["direction"], "stream_chunk");
        assert_eq!(parsed["seq"], 1);
        assert_eq!(parsed["delta_type"], "text_delta");
        assert_eq!(parsed["content"], "hello");

        // Round-trip through ProviderIoEvent enum.
        let roundtripped: ProviderIoEvent = serde_json::from_str(&json).unwrap();
        match roundtripped {
            ProviderIoEvent::StreamChunk { seq, delta_type, content, .. } => {
                assert_eq!(seq, 1);
                assert_eq!(delta_type, "text_delta");
                assert_eq!(content, "hello");
            }
            other => panic!("expected StreamChunk, got {:?}", other),
        }
    }

    #[test]
    fn test_stream_final_serialization_format() {
        // With reasoning.
        let final_event = ProviderIoEvent::StreamFinal {
            timestamp: "2026-07-17T10:00:02Z".to_string(),
            text: "answer".to_string(),
            reasoning_content: Some("thinking".to_string()),
        };
        let json = serde_json::to_string(&final_event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["direction"], "stream_final");
        assert_eq!(parsed["text"], "answer");
        assert_eq!(parsed["reasoning_content"], "thinking");

        // Without reasoning.
        let no_reasoning = ProviderIoEvent::StreamFinal {
            timestamp: "2026-07-17T10:00:03Z".to_string(),
            text: "plain".to_string(),
            reasoning_content: None,
        };
        let json2 = serde_json::to_string(&no_reasoning).unwrap();
        let parsed2: serde_json::Value = serde_json::from_str(&json2).unwrap();
        assert_eq!(parsed2["text"], "plain");
        assert!(parsed2.get("reasoning_content").is_none());
    }

    #[test]
    fn test_io_events_backward_compatible_with_new_variants() {
        // Existing request/response/error variants must still deserialize
        // correctly alongside the new stream_chunk/stream_final variants.
        let json = serde_json::json!([
            {"direction": "request", "timestamp": "t", "message_count": 1, "base_count": 0, "messages": []},
            {"direction": "stream_chunk", "timestamp": "t", "seq": 1, "delta_type": "text_delta", "content": "hi"},
            {"direction": "stream_final", "timestamp": "t", "text": "hi", "reasoning_content": null},
            {"direction": "response", "timestamp": "t", "response": {"text": "hi"}},
            {"direction": "error", "timestamp": "t", "message": "fail"},
        ]);

        for line in json.as_array().unwrap() {
            let s = serde_json::to_string(line).unwrap();
            let event: ProviderIoEvent = serde_json::from_str(&s).unwrap();
            match event {
                ProviderIoEvent::Request { .. }
                | ProviderIoEvent::StreamChunk { .. }
                | ProviderIoEvent::StreamFinal { .. }
                | ProviderIoEvent::Response { .. }
                | ProviderIoEvent::Error { .. } => {} // all variants parse ok
            }
        }
    }

    #[test]
    fn test_export_jsonl_empty_trajectory() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        store.init_metadata(&make_metadata()).unwrap();

        let jsonl = store.export_trajectory(ExportFormat::Jsonl).unwrap();

        assert!(jsonl.is_empty());
    }

    #[test]
    fn test_export_markdown_no_model() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        let mut metadata = make_metadata();
        metadata.model = None;
        store.init_metadata(&metadata).unwrap();

        let md = store.export_trajectory(ExportFormat::Markdown).unwrap();

        assert!(md.contains("**Model:** (none)"));
    }

    #[test]
    fn test_export_format_display() {
        assert_eq!(ExportFormat::Jsonl.to_string(), "jsonl");
        assert_eq!(ExportFormat::Markdown.to_string(), "md");
    }

    // ========================================================================
    // Plan persistence tests
    // ========================================================================

    #[test]
    fn save_and_load_plan_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path(), "proj", "sess").unwrap();
        let plan = vec![
            crate::plan::PlanItem {
                id: 1,
                order: 0,
                content: "a".into(),
                status: crate::plan::PlanItemStatus::Open,
            },
            crate::plan::PlanItem {
                id: 2,
                order: 1,
                content: "b".into(),
                status: crate::plan::PlanItemStatus::Closed,
            },
        ];
        store.save_plan(&plan).unwrap();
        let loaded = store.load_plan().unwrap();
        assert_eq!(loaded, plan);
    }

    #[test]
    fn load_plan_absent_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path(), "proj", "sess").unwrap();
        assert!(store.load_plan().unwrap().is_empty());
    }

    // ========================================================================
    // Message persistence tests
    // ========================================================================

    #[test]
    fn user_media_survives_session_store_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path(), "p", "id").unwrap();
        let msg = Message::User(UserMessage::with_media(
            "image".to_string(),
            vec![aisdk::core::messages::MediaContent::new("aGVsbG8=", "image/png")],
        ));
        store.save_messages(&[msg], &[true], &[chrono::Utc::now()]).unwrap();
        let (restored, _, _) = store.load_messages().unwrap();
        let Message::User(user) = &restored[0] else { panic!("expected user") };
        assert_eq!(user.media.len(), 1);
        assert_eq!(user.media[0].data, "aGVsbG8=");
        assert_eq!(user.media[0].mime_type, "image/png");
        let old: StoredMessage =
            serde_json::from_value(serde_json::json!({"role":"user","content":"old"})).unwrap();
        assert!(matches!(old,StoredMessage::User{media,..} if media.is_empty()));
    }

    #[test]
    fn compactable_and_ts_round_trip_and_default_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path(), "p", "id").unwrap();
        let msgs = vec![Message::User(UserMessage::new("a")), Message::User(UserMessage::new("b"))];
        let t0 = chrono::Utc::now();
        store.save_messages(&msgs, &[true, false], &[t0, t0]).unwrap();
        let (restored, flags, times) = store.load_messages().unwrap();
        assert_eq!(restored.len(), 2);
        assert_eq!(flags, vec![true, false]);
        assert_eq!(times.len(), 2);

        // A legacy file without the new fields defaults compactable=true and ts=now.
        let legacy = r#"[{"role":"user","content":"x"}]"#;
        std::fs::write(store.session_dir().join("messages.json"), legacy).unwrap();
        let (restored, flags, times) = store.load_messages().unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(flags, vec![true]);
        assert_eq!(times.len(), 1);
    }

    #[test]
    fn test_stored_message_system_roundtrip() {
        let msg = Message::System(SystemMessage::new("test content"));
        let stored = StoredMessage::from(&msg);
        let restored = stored.to_aisdk_message();
        match restored {
            Message::System(s) => assert_eq!(s.content, "test content"),
            _ => panic!("Expected System message"),
        }
    }

    #[test]
    fn test_stored_message_user_roundtrip() {
        let msg = Message::User(UserMessage::new("hello"));
        let stored = StoredMessage::from(&msg);
        let restored = stored.to_aisdk_message();
        match restored {
            Message::User(u) => assert_eq!(u.content, "hello"),
            _ => panic!("Expected User message"),
        }
    }

    #[test]
    fn test_stored_message_user_media_is_persisted() {
        let msg = Message::User(UserMessage::with_media(
            "what is this?",
            vec![aisdk::core::messages::MediaContent::new("aGVsbG8=", "image/png")],
        ));
        let yaml = serde_yaml::to_string(&StoredMessage::from(&msg)).unwrap();
        let stored: StoredMessage = serde_yaml::from_str(&yaml).unwrap();
        let Message::User(user) = stored.to_aisdk_message() else {
            panic!("Expected User message")
        };
        assert_eq!(user.content, "what is this?");
        assert_eq!(user.media.len(), 1);
        assert_eq!(user.media[0].data, "aGVsbG8=");
        assert_eq!(user.media[0].mime_type, "image/png");
    }

    #[test]
    fn test_stored_message_tool_media_is_never_persisted() {
        let mut result = ToolResultInfo::new("media_read");
        result.tool = ToolDetails { name: "media_read".to_string(), id: "call-1".to_string() };
        result.output = Ok(serde_json::json!({"path": "photo.png"}));
        result.media = vec![aisdk::core::messages::MediaContent::new("aW1hZ2U=", "image/jpeg")];
        let msg = Message::Tool(result);
        let stored = StoredMessage::from(&msg);

        let yaml = serde_yaml::to_string(&stored).unwrap();
        assert!(!yaml.contains("aW1hZ2U="), "media data leaked into persisted form: {yaml}");

        let restored = stored.to_aisdk_message();
        match restored {
            Message::Tool(t) => {
                assert!(t.media.is_empty(), "a restored tool result's media must always be empty");
            }
            _ => panic!("Expected Tool message"),
        }
    }

    #[test]
    fn test_stored_message_assistant_text_roundtrip() {
        let msg = Message::Assistant(AssistantMessage::new(
            LanguageModelResponseContentType::Text("response".to_string()),
            None,
        ));
        let stored = StoredMessage::from(&msg);
        let restored = stored.to_aisdk_message();
        match restored {
            Message::Assistant(a) => match a.content {
                LanguageModelResponseContentType::Text(t) => assert_eq!(t, "response"),
                _ => panic!("Expected Text content"),
            },
            _ => panic!("Expected Assistant message"),
        }
    }

    #[test]
    fn test_stored_message_assistant_reasoned_roundtrip() {
        let msg = Message::Assistant(AssistantMessage::new(
            LanguageModelResponseContentType::ReasonedResponse {
                reasoning: "thinking...".to_string(),
                text: "final answer".to_string(),
                tool_calls: Vec::new(),
                extensions: Default::default(),
            },
            None,
        ));
        let stored = StoredMessage::from(&msg);
        match &stored {
            StoredMessage::Assistant { content, reasoning } => {
                assert_eq!(content, "final answer");
                assert_eq!(reasoning.as_deref(), Some("thinking..."));
            }
            _ => panic!("Expected Assistant stored message"),
        }
        let restored = stored.to_aisdk_message();
        match restored {
            Message::Assistant(a) => match a.content {
                LanguageModelResponseContentType::ReasonedResponse { reasoning, text, .. } => {
                    assert_eq!(reasoning, "thinking...");
                    assert_eq!(text, "final answer");
                }
                _ => panic!("Expected ReasonedResponse content"),
            },
            _ => panic!("Expected Assistant message"),
        }
    }

    #[test]
    fn test_stored_message_tool_roundtrip() {
        let msg = Message::Tool(ToolResultInfo {
            tool: ToolDetails { name: "file_read".to_string(), id: "call-1".to_string() },
            output: Ok(serde_json::json!({"content": "file content"})),
            ..Default::default()
        });
        let stored = StoredMessage::from(&msg);
        let restored = stored.to_aisdk_message();
        match restored {
            Message::Tool(t) => {
                assert_eq!(t.tool.name, "file_read");
                assert_eq!(t.tool.id, "call-1");
            }
            _ => panic!("Expected Tool message"),
        }
    }

    #[test]
    fn test_stored_message_tool_error_roundtrip_preserves_err() {
        // A failed tool call must resume as a failure, not as a successful call
        // returning null — otherwise the model thinks the action succeeded.
        let msg = Message::Tool(ToolResultInfo {
            tool: ToolDetails { name: "file_write".to_string(), id: "call-9".to_string() },
            output: Err(aisdk::error::Error::ToolCallError("Permission denied".to_string())),
            ..Default::default()
        });
        let stored = StoredMessage::from(&msg);
        match &stored {
            StoredMessage::Tool { error, .. } => {
                let msg = error.as_deref().expect("error must be preserved");
                assert!(msg.contains("Permission denied"));
            }
            _ => panic!("Expected StoredMessage::Tool"),
        }
        match stored.to_aisdk_message() {
            Message::Tool(t) => {
                assert_eq!(t.tool.name, "file_write");
                assert_eq!(t.tool.id, "call-9");
                assert!(t.output.is_err(), "tool error must survive round-trip as Err");
            }
            _ => panic!("Expected Tool message"),
        }
    }

    #[test]
    fn test_stored_message_tool_call_roundtrip_preserves_id() {
        let mut info = ToolCallInfo::new("get_weather");
        info.id("call-abc");
        info.input(serde_json::json!({"city": "SF"}));
        let msg = Message::Assistant(AssistantMessage::new(
            LanguageModelResponseContentType::ToolCall(info),
            None,
        ));

        // Save → load must NOT collapse the tool_use to empty text; the id/name
        // must survive or the following tool result is orphaned (HTTP 400).
        let stored = StoredMessage::from(&msg);
        assert!(matches!(stored, StoredMessage::ToolCall { .. }));
        match stored.to_aisdk_message() {
            Message::Assistant(a) => match a.content {
                LanguageModelResponseContentType::ToolCall(info) => {
                    assert_eq!(info.tool.name, "get_weather");
                    assert_eq!(info.tool.id, "call-abc");
                    assert_eq!(info.input, serde_json::json!({"city": "SF"}));
                }
                other => panic!("expected ToolCall content, got {:?}", other),
            },
            _ => panic!("expected Assistant message"),
        }
    }

    #[test]
    fn test_save_and_load_tool_call_then_result_not_orphaned() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        let mut info = ToolCallInfo::new("get_weather");
        info.id("call-xyz");
        info.input(serde_json::json!({"city": "SF"}));

        let messages = vec![
            Message::User(UserMessage::new("weather?")),
            Message::Assistant(AssistantMessage::new(
                LanguageModelResponseContentType::ToolCall(info),
                None,
            )),
            Message::Tool(ToolResultInfo {
                tool: ToolDetails { name: "get_weather".to_string(), id: "call-xyz".to_string() },
                output: Ok(serde_json::json!({"temp": "72F"})),
                ..Default::default()
            }),
        ];

        store.save_messages(&messages, &[], &[]).unwrap();
        let (loaded, _, _) = store.load_messages().unwrap();
        assert_eq!(loaded.len(), 3);

        // The reloaded tool result must have a preceding assistant tool_use with
        // the same id — i.e. the round-trip did not orphan it.
        let tool_call_id = match &loaded[1] {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ToolCall(info) => info.tool.id.clone(),
                other => panic!("expected restored ToolCall, got {:?}", other),
            },
            _ => panic!("expected Assistant tool_call at index 1"),
        };
        match &loaded[2] {
            Message::Tool(t) => assert_eq!(t.tool.id, tool_call_id),
            _ => panic!("expected Tool result at index 2"),
        }
    }

    fn reasoned_turn_with(replay: Option<crate::ProviderReplay>) -> Message {
        let mut call = ToolCallInfo::new("f");
        call.id("call-1");
        call.input(serde_json::json!({}));
        let extensions = aisdk::extensions::Extensions::default();
        if let Some(r) = replay {
            extensions.insert(r);
        }
        Message::Assistant(AssistantMessage::new(
            LanguageModelResponseContentType::ReasonedResponse {
                reasoning: String::new(),
                text: String::new(),
                tool_calls: vec![call],
                extensions,
            },
            None,
        ))
    }

    fn replay_of(msg: &Message) -> Option<crate::ProviderReplay> {
        match msg {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ReasonedResponse { extensions, .. } => {
                    Some(extensions.get::<crate::ProviderReplay>().clone())
                        .filter(|r| !r.is_empty())
                }
                _ => None,
            },
            _ => None,
        }
    }

    #[test]
    fn provider_reasoning_replay_survives_save_and_load() {
        let replay = crate::ProviderReplay {
            provider: "openai-chatgpt".into(),
            model: "m".into(),
            items: vec![serde_json::json!({"type": "reasoning", "encrypted_content": "abc"})],
        };
        let stored = StoredMessage::from(&reasoned_turn_with(Some(replay.clone())));
        let json = serde_json::to_string(&stored).unwrap();
        let loaded: StoredMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(replay_of(&loaded.to_aisdk_message()), Some(replay));
    }

    #[test]
    fn sessions_written_before_replay_existed_still_load() {
        let old = r#"{"role":"reasoned_tool_call","text":"","reasoning":"r","tool_calls":[{"tool_name":"f","tool_call_id":"c","input":{}}]}"#;
        let loaded: StoredMessage = serde_json::from_str(old).unwrap();
        assert_eq!(replay_of(&loaded.to_aisdk_message()), None);
        let json = serde_json::to_string(&StoredMessage::from(&reasoned_turn_with(None))).unwrap();
        assert!(!json.contains("replay"), "no replay means no field on disk: {json}");
    }

    #[test]
    fn test_reasoned_response_tool_calls_survive_roundtrip() {
        // A thinking-model turn carries reasoning + tool calls in one message.
        // The tool calls must survive save/load or the following tool result is
        // orphaned on resume (HTTP 400 from strict providers).
        let mut call = ToolCallInfo::new("get_weather");
        call.id("call-r1");
        call.input(serde_json::json!({"city": "SF"}));
        let msg = Message::Assistant(AssistantMessage::new(
            LanguageModelResponseContentType::ReasonedResponse {
                reasoning: "thinking about weather".to_string(),
                text: "let me check".to_string(),
                tool_calls: vec![call],
                extensions: Default::default(),
            },
            None,
        ));

        let stored = StoredMessage::from(&msg);
        assert!(matches!(stored, StoredMessage::ReasonedToolCall { .. }));
        match stored.to_aisdk_message() {
            Message::Assistant(a) => match a.content {
                LanguageModelResponseContentType::ReasonedResponse {
                    reasoning,
                    text,
                    tool_calls,
                    ..
                } => {
                    assert_eq!(reasoning, "thinking about weather");
                    assert_eq!(text, "let me check");
                    assert_eq!(tool_calls.len(), 1);
                    assert_eq!(tool_calls[0].tool.name, "get_weather");
                    assert_eq!(tool_calls[0].tool.id, "call-r1");
                    assert_eq!(tool_calls[0].input, serde_json::json!({"city": "SF"}));
                }
                other => panic!("expected ReasonedResponse content, got {:?}", other),
            },
            _ => panic!("expected Assistant message"),
        }
    }

    #[test]
    fn test_reasoned_response_without_tool_calls_stays_assistant() {
        // Reasoning-only turns (no tool calls) keep the compact Assistant form,
        // preserving the existing on-disk format.
        let msg = Message::Assistant(AssistantMessage::new(
            LanguageModelResponseContentType::ReasonedResponse {
                reasoning: "just thinking".to_string(),
                text: "the answer".to_string(),
                tool_calls: Vec::new(),
                extensions: Default::default(),
            },
            None,
        ));
        let stored = StoredMessage::from(&msg);
        assert!(matches!(stored, StoredMessage::Assistant { .. }));
    }

    #[test]
    fn test_save_and_load_messages_roundtrip() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());

        let messages = vec![
            Message::System(SystemMessage::new("system prompt")),
            Message::User(UserMessage::new("user question")),
            Message::Assistant(AssistantMessage::new(
                LanguageModelResponseContentType::Text("assistant answer".to_string()),
                None,
            )),
        ];

        store.save_messages(&messages, &[], &[]).unwrap();
        let (loaded, _, _) = store.load_messages().unwrap();
        assert_eq!(loaded.len(), 3);

        match &loaded[0] {
            Message::System(s) => assert_eq!(s.content, "system prompt"),
            _ => panic!("Expected System"),
        }
        match &loaded[1] {
            Message::User(u) => assert_eq!(u.content, "user question"),
            _ => panic!("Expected User"),
        }
        match &loaded[2] {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::Text(t) => assert_eq!(t, "assistant answer"),
                _ => panic!("Expected Text"),
            },
            _ => panic!("Expected Assistant"),
        }
    }

    #[test]
    fn test_atomic_write_overwrites_and_leaves_no_tmp() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("metadata.json");

        atomic_write(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");

        atomic_write(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");

        // The sibling temp file must not linger after a successful write.
        assert!(!dir.path().join("metadata.json.tmp").exists());
    }

    #[test]
    fn test_write_metadata_is_atomic_and_reloads() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        store.write_metadata(&make_metadata()).unwrap();

        assert!(!store.session_dir().join("metadata.json.tmp").exists());
        let loaded = store.load_metadata().unwrap();
        assert_eq!(loaded.id, "session-1");
    }

    #[test]
    fn test_load_messages_empty_when_no_file() {
        let dir = tempdir().unwrap();
        let store = make_store(dir.path());
        let (messages, _, _) = store.load_messages().unwrap();
        assert!(messages.is_empty());
    }

    #[test]
    fn test_stored_message_serialization_format() {
        let stored = StoredMessage::Assistant {
            content: "text".to_string(),
            reasoning: Some("think".to_string()),
        };
        let json = serde_json::to_string(&stored).unwrap();
        assert!(json.contains("\"role\":\"assistant\""));
        assert!(json.contains("\"content\":\"text\""));
        assert!(json.contains("\"reasoning\":\"think\""));

        let parsed: StoredMessage = serde_json::from_str(&json).unwrap();
        match parsed {
            StoredMessage::Assistant { content, reasoning } => {
                assert_eq!(content, "text");
                assert_eq!(reasoning, Some("think".to_string()));
            }
            _ => panic!("Expected Assistant"),
        }
    }
}
