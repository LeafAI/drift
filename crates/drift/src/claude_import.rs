//! Migration of Claude Code session transcripts into drift sessions.
//!
//! Claude Code stores each session as a JSONL transcript under
//! `~/.claude/projects/<cwd-derived-name>/<uuid>.jsonl`, one envelope per
//! line. [`import_claude_session`] locates the transcript for a session
//! UUID, converts its conversation entries into drift's persisted message
//! shape ([`StoredMessage`]), and writes a brand-new drift session
//! (`metadata.json` + `messages.json`) under the *current* project's
//! session directory so `--session <new-id>` (or the `--claude` flag that
//! calls this) can resume it.
//!
//! Only conversational entries are migrated: `user` text, `assistant`
//! text/thinking/`tool_use`, and `user`-role `tool_result` blocks. Claude
//! Code bookkeeping entries (`queue-operation`, `attachment`, `last-prompt`,
//! `mode`, `file-history-snapshot`, sidechain messages, ...) are skipped.

use std::path::{Path, PathBuf};

use drift_core::persistence::{StoredMessage, StoredToolCall};

/// One converted message plus the source entry's timestamp (RFC 3339, as
/// recorded by Claude Code; `None` when the entry carried none).
#[derive(Debug)]
pub(crate) struct ImportedMessage {
    pub message: StoredMessage,
    pub timestamp: Option<chrono::DateTime<chrono::Utc>>,
}

/// Summary of a completed import, for user-facing reporting.
#[derive(Debug)]
pub(crate) struct ImportReport {
    /// The freshly created drift session id to resume.
    pub session_id: String,
    /// Messages written to the drift session.
    pub message_count: usize,
    /// Transcript lines skipped (bookkeeping entries, sidechains, parse skips).
    pub skipped_lines: usize,
    /// Messages dropped because a later `compact_boundary` invalidated them
    /// (their content lives on in the compaction summary that follows the
    /// boundary).
    pub invalidated_messages: usize,
    /// Claude Code project memories imported into drift's project scope
    /// (0 when the project has no `memory/` directory or every entry was
    /// already present).
    pub memories_imported: usize,
    /// The transcript file the session was migrated from.
    pub source: PathBuf,
}

/// Locates the transcript for `uuid` under `claude_root` (normally
/// `~/.claude`). Searches every `projects/<name>/` directory for
/// `<uuid>.jsonl`; scanning all projects (rather than deriving the folder
/// name from the cwd) lets `--claude` migrate a session regardless of which
/// directory it was recorded under.
pub(crate) fn find_transcript(claude_root: &Path, uuid: &str) -> Option<PathBuf> {
    let projects = claude_root.join("projects");
    let entries = std::fs::read_dir(&projects).ok()?;
    let file_name = format!("{uuid}.jsonl");
    for entry in entries.flatten() {
        let candidate = entry.path().join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Converts one transcript line (a Claude Code envelope) into zero or more
/// drift messages. Returns an empty vec for non-conversational entries.
///
/// A single assistant envelope can carry several content blocks (`thinking`
/// followed by `text` and/or `tool_use`), each of which maps to its own
/// drift message; thinking is attached to the *next* text/tool block as
/// `reasoning` when possible, mirroring how drift persists reasoned turns.
fn convert_line(entry: &serde_json::Value) -> Vec<ImportedMessage> {
    let entry_type = entry.get("type").and_then(|v| v.as_str()).unwrap_or_default();
    if entry.get("isSidechain").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Vec::new();
    }
    let timestamp = entry
        .get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));

    let message = match entry.get("message") {
        Some(m) => m,
        None => return Vec::new(),
    };

    match entry_type {
        "user" => convert_user(message, timestamp),
        "assistant" => convert_assistant(message, timestamp),
        _ => Vec::new(),
    }
}

/// Converts a `user` envelope: plain string content becomes a user message;
/// a block list yields a user message per `text` block and a tool message
/// per `tool_result` block.
fn convert_user(
    message: &serde_json::Value,
    timestamp: Option<chrono::DateTime<chrono::Utc>>,
) -> Vec<ImportedMessage> {
    match message.get("content") {
        Some(serde_json::Value::String(text)) => vec![ImportedMessage {
            message: StoredMessage::User { content: text.clone(), media: vec![] },
            timestamp,
        }],
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                match block.get("type").and_then(|v| v.as_str()) {
                    Some("text") => {
                        block.get("text").and_then(|v| v.as_str()).map(|text| ImportedMessage {
                            message: StoredMessage::User {
                                content: text.to_string(),
                                media: vec![],
                            },
                            timestamp,
                        })
                    }
                    Some("tool_result") => {
                        let id = block
                            .get("tool_use_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        // `content` is either a plain string or a block list;
                        // keep it as-is (drift's Tool output is a JSON value).
                        let output =
                            block.get("content").cloned().unwrap_or(serde_json::Value::Null);
                        let is_error =
                            block.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
                        Some(ImportedMessage {
                            message: StoredMessage::Tool {
                                // The originating tool name lives on the paired
                                // tool_use; the importer back-fills it in a
                                // second pass (see `import_messages`).
                                tool_name: String::new(),
                                tool_call_id: id,
                                output: if is_error { serde_json::Value::Null } else { output },
                                error: if is_error {
                                    Some(
                                        output_as_text(block.get("content"))
                                            .unwrap_or_else(|| "tool error".to_string()),
                                    )
                                } else {
                                    None
                                },
                            },
                            timestamp,
                        })
                    }
                    _ => None,
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Converts an `assistant` envelope: each content block maps to its own
/// message. A `thinking` block is buffered and attached as `reasoning` to
/// the following `text` or `tool_use` block from the same envelope (falling
/// back to a reasoning-only assistant message if nothing follows).
fn convert_assistant(
    message: &serde_json::Value,
    timestamp: Option<chrono::DateTime<chrono::Utc>>,
) -> Vec<ImportedMessage> {
    let blocks = match message.get("content") {
        Some(serde_json::Value::Array(blocks)) => blocks,
        _ => return Vec::new(),
    };

    let mut out = Vec::new();
    let mut pending_thinking: Option<String> = None;

    for block in blocks {
        match block.get("type").and_then(|v| v.as_str()) {
            Some("thinking") => {
                let text = block.get("thinking").and_then(|v| v.as_str()).unwrap_or_default();
                pending_thinking = Some(match pending_thinking.take() {
                    Some(prev) => format!("{prev}\n{text}"),
                    None => text.to_string(),
                });
            }
            Some("text") => {
                let text = block.get("text").and_then(|v| v.as_str()).unwrap_or_default();
                out.push(ImportedMessage {
                    message: StoredMessage::Assistant {
                        content: text.to_string(),
                        reasoning: pending_thinking.take(),
                    },
                    timestamp,
                });
            }
            Some("tool_use") => {
                let tool_name =
                    block.get("name").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                let tool_call_id =
                    block.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
                let input = block.get("input").cloned().unwrap_or(serde_json::Value::Null);
                let msg = match pending_thinking.take() {
                    Some(reasoning) => StoredMessage::ReasonedToolCall {
                        text: String::new(),
                        reasoning,
                        tool_calls: vec![StoredToolCall { tool_name, tool_call_id, input }],
                        replay: None,
                    },
                    None => StoredMessage::ToolCall { tool_name, tool_call_id, input },
                };
                out.push(ImportedMessage { message: msg, timestamp });
            }
            _ => {}
        }
    }

    // Thinking with no following text/tool block: keep it as a
    // reasoning-only assistant message rather than dropping it.
    if let Some(reasoning) = pending_thinking {
        out.push(ImportedMessage {
            message: StoredMessage::Assistant {
                content: String::new(),
                reasoning: Some(reasoning),
            },
            timestamp,
        });
    }

    out
}

/// Renders a tool_result `content` value (string or block list) as plain
/// text, for error messages.
fn output_as_text(content: Option<&serde_json::Value>) -> Option<String> {
    match content? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter_map(|b| {
                    if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                        b.get("text").and_then(|v| v.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            if texts.is_empty() { None } else { Some(texts.join("\n")) }
        }
        _ => None,
    }
}

/// True for a Claude Code compaction boundary line
/// (`{"type":"system","subtype":"compact_boundary", ...}`): the point where
/// Claude Code discarded all earlier history and replaced it with the
/// compaction summary that follows (a user message flagged
/// `isCompactSummary: true`).
fn is_compact_boundary(entry: &serde_json::Value) -> bool {
    entry.get("type").and_then(|v| v.as_str()) == Some("system")
        && entry.get("subtype").and_then(|v| v.as_str()) == Some("compact_boundary")
}

/// The result of parsing a Claude Code transcript.
pub(crate) struct ParsedTranscript {
    pub messages: Vec<ImportedMessage>,
    pub skipped_lines: usize,
    /// Messages converted but then dropped because a later
    /// `compact_boundary` invalidated them.
    pub invalidated_messages: usize,
}

/// Parses a whole transcript into drift messages. Post-processing enforces
/// the invariants strict providers require of a resumed history:
///
/// - a `compact_boundary` line invalidates everything converted before it
///   (Claude Code replaced that history with the `isCompactSummary` user
///   message that follows the boundary, which *is* migrated); only the
///   portion after the last boundary survives,
/// - tool results are back-filled with the tool name from their paired
///   `tool_use` (matched by `tool_call_id`),
/// - orphaned tool results (no preceding matching tool call) are dropped,
/// - dangling tool calls (no following result) get a synthetic
///   "(result not recorded)" result so the pairing stays intact.
pub(crate) fn parse_transcript(text: &str) -> ParsedTranscript {
    let mut converted: Vec<ImportedMessage> = Vec::new();
    let mut skipped = 0usize;
    // Index into `converted` of the first message still valid after the most
    // recent compact boundary. Later boundaries win: each one invalidates
    // everything before it, including any earlier boundary's summary.
    let mut live_from = 0usize;

    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(entry) => {
                if is_compact_boundary(&entry) {
                    live_from = converted.len();
                    skipped += 1; // the boundary line itself
                    continue;
                }
                let msgs = convert_line(&entry);
                if msgs.is_empty() {
                    skipped += 1;
                } else {
                    converted.extend(msgs);
                }
            }
            Err(_) => skipped += 1,
        }
    }

    let invalidated = live_from;
    let converted: Vec<ImportedMessage> = converted.drain(live_from..).collect();

    // Pass 2: reconcile tool call/result pairing.
    let mut call_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut answered: std::collections::HashSet<String> = std::collections::HashSet::new();
    for im in &converted {
        match &im.message {
            StoredMessage::ToolCall { tool_name, tool_call_id, .. } => {
                call_names.insert(tool_call_id.clone(), tool_name.clone());
            }
            StoredMessage::ReasonedToolCall { tool_calls, .. } => {
                for c in tool_calls {
                    call_names.insert(c.tool_call_id.clone(), c.tool_name.clone());
                }
            }
            StoredMessage::Tool { tool_call_id, .. } => {
                answered.insert(tool_call_id.clone());
            }
            _ => {}
        }
    }

    let mut result: Vec<ImportedMessage> = Vec::with_capacity(converted.len());
    for mut im in converted {
        match &mut im.message {
            StoredMessage::Tool { tool_name, tool_call_id, .. } => {
                match call_names.get(tool_call_id) {
                    Some(name) => {
                        *tool_name = name.clone();
                        result.push(im);
                    }
                    // Orphaned result (its tool_use was in a dropped or
                    // truncated portion): strict providers reject it.
                    None => skipped += 1,
                }
            }
            StoredMessage::ToolCall { tool_call_id, tool_name, .. } => {
                let id = tool_call_id.clone();
                let name = tool_name.clone();
                let ts = im.timestamp;
                result.push(im);
                if !answered.contains(&id) {
                    result.push(synthetic_result(name, id, ts));
                }
            }
            StoredMessage::ReasonedToolCall { tool_calls, .. } => {
                let pending: Vec<(String, String)> = tool_calls
                    .iter()
                    .filter(|c| !answered.contains(&c.tool_call_id))
                    .map(|c| (c.tool_name.clone(), c.tool_call_id.clone()))
                    .collect();
                let ts = im.timestamp;
                result.push(im);
                for (name, id) in pending {
                    result.push(synthetic_result(name, id, ts));
                }
            }
            _ => result.push(im),
        }
    }

    ParsedTranscript { messages: result, skipped_lines: skipped, invalidated_messages: invalidated }
}

/// Migrates the Claude Code project `memory/` directory (markdown notes,
/// one per file, indexed by `MEMORY.md`) into drift's project-scope memory
/// store (`~/.drift/sessions/<project>/memories.yaml`). Each `.md` file
/// except the `MEMORY.md` index becomes one memory entry carrying the file
/// body (YAML frontmatter stripped, source file name kept as a header).
/// Existing drift memories are preserved; `MemoryManager`'s content-hash
/// dedup makes re-imports idempotent. Returns the number of entries newly
/// added. A missing `memory/` directory is not an error (returns 0).
fn import_project_memories(
    claude_project_dir: &Path,
    drift_base: &Path,
    project_name: &str,
) -> Result<usize, String> {
    let memory_dir = claude_project_dir.join("memory");
    if !memory_dir.is_dir() {
        return Ok(0);
    }

    let target = drift_base.join("sessions").join(project_name).join("memories.yaml");
    let mut manager = drift_core::MemoryManager::with_storage(target);
    manager.load().map_err(|e| format!("failed to load drift project memories: {e}"))?;

    let mut entries = std::fs::read_dir(&memory_dir)
        .map_err(|e| format!("failed to read {}: {e}", memory_dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().and_then(|e| e.to_str()) == Some("md")
                && p.file_name().and_then(|n| n.to_str()) != Some("MEMORY.md")
        })
        .collect::<Vec<_>>();
    entries.sort();

    let mut imported = 0usize;
    for path in entries {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let body = strip_frontmatter(&text).trim();
        if body.is_empty() {
            continue;
        }
        let name = path.file_stem().and_then(|n| n.to_str()).unwrap_or("memory");
        let content = format!("[migrated from Claude Code memory: {name}]\n{body}");
        if manager.append_content(content) {
            imported += 1;
        }
    }

    if imported > 0 {
        manager.save().map_err(|e| format!("failed to save drift project memories: {e}"))?;
    }
    Ok(imported)
}

/// Strips a leading YAML frontmatter block (`---\n...\n---`) from a markdown
/// document, returning the body. Returns the input unchanged when no
/// frontmatter is present.
fn strip_frontmatter(text: &str) -> &str {
    let rest = match text.strip_prefix("---\n") {
        Some(r) => r,
        None => return text,
    };
    match rest.find("\n---") {
        Some(end) => {
            let after = &rest[end + 4..];
            after.strip_prefix('\n').unwrap_or(after)
        }
        None => text,
    }
}

/// Builds the synthetic result paired with a dangling tool call.
fn synthetic_result(
    tool_name: String,
    tool_call_id: String,
    timestamp: Option<chrono::DateTime<chrono::Utc>>,
) -> ImportedMessage {
    ImportedMessage {
        message: StoredMessage::Tool {
            tool_name,
            tool_call_id,
            output: serde_json::Value::String(
                "(result not recorded in the imported Claude Code transcript)".to_string(),
            ),
            error: None,
        },
        timestamp,
    }
}

/// Migrates Claude Code session `uuid` into a brand-new drift session under
/// `drift_base/sessions/<project_name>/`, returning the new session id and
/// import statistics. The caller resumes the returned id exactly as if the
/// user had passed `--session <id>`.
pub(crate) fn import_claude_session(
    claude_root: &Path,
    drift_base: &Path,
    project_name: &str,
    uuid: &str,
) -> Result<ImportReport, String> {
    let transcript = find_transcript(claude_root, uuid).ok_or_else(|| {
        format!("no Claude Code session '{uuid}' found under {}/projects/*/", claude_root.display())
    })?;

    let text = std::fs::read_to_string(&transcript)
        .map_err(|e| format!("failed to read {}: {e}", transcript.display()))?;

    let parsed = parse_transcript(&text);
    let imported = parsed.messages;
    if imported.is_empty() {
        return Err(format!(
            "transcript {} contains no convertible conversation messages",
            transcript.display()
        ));
    }

    // Suffix the id with `-claude` so it can never collide with the ids
    // `SessionManager` generates (bare `%Y%m%d%H%M%S`, optionally `-N`): a
    // `session/new` arriving within the same second as the import would
    // otherwise mint the *same* id, silently shadow the imported session in
    // memory, and overwrite its history on the first save. The existence
    // loop additionally guards against two imports in the same second.
    let base = chrono::Local::now().format("%Y%m%d%H%M%S").to_string();
    let mut session_id = format!("{base}-claude");
    let mut n = 0usize;
    while drift_base.join("sessions").join(project_name).join(&session_id).exists() {
        n += 1;
        session_id = format!("{base}-claude-{n}");
    }
    let store = drift_core::SessionStore::new(drift_base, project_name, &session_id)
        .map_err(|e| format!("failed to create drift session store: {e}"))?;

    let now = chrono::Utc::now();
    let messages: Vec<aisdk::core::messages::Message> =
        imported.iter().map(|im| im.message.to_aisdk_message()).collect();
    let compactable = vec![true; messages.len()];
    let times: Vec<chrono::DateTime<chrono::Utc>> =
        imported.iter().map(|im| im.timestamp.unwrap_or(now)).collect();

    store
        .init_metadata(&drift_core::SessionMetadata {
            id: session_id.clone(),
            name: format!("Migrated from Claude Code {uuid}"),
            created_at: now.to_rfc3339(),
            model: None,
            status: drift_core::SessionStatus::Active,
            project_name: project_name.to_string(),
            mode: None,
            config: std::collections::HashMap::new(),
            // This migration is itself the session's "creation" (there was
            // no ACP `session/new` request to carry an explicit cwd): the
            // process's current working directory at import time is the
            // closest equivalent, matching `derive_project_name()`'s own
            // use of the same directory to scope this migrated session's
            // storage path in the first place.
            cwd: std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()),
            project_id: None,
            owner: None,
        })
        .map_err(|e| format!("failed to write session metadata: {e}"))?;

    store
        .save_messages(&messages, &compactable, &times)
        .map_err(|e| format!("failed to write session messages: {e}"))?;

    // Also migrate the Claude Code project's memory notes (the transcript's
    // sibling `memory/` directory) into drift's project-scope memories, so
    // the resumed session keeps the accumulated project knowledge, not just
    // the conversation. Memory failures don't abort the (already written)
    // session import — they degrade to a warning in the report path.
    let memories_imported = match transcript.parent() {
        Some(project_dir) => import_project_memories(project_dir, drift_base, project_name)
            .unwrap_or_else(|e| {
                tracing::warn!("Claude memory migration failed (session still imported): {e}");
                0
            }),
        None => 0,
    };

    Ok(ImportReport {
        session_id,
        message_count: messages.len(),
        skipped_lines: parsed.skipped_lines,
        invalidated_messages: parsed.invalidated_messages,
        memories_imported,
        source: transcript,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_one(line: &str) -> Vec<ImportedMessage> {
        convert_line(&serde_json::from_str(line).unwrap())
    }

    #[test]
    fn user_string_content_becomes_user_message() {
        let msgs = parse_one(
            r#"{"type":"user","message":{"role":"user","content":"ping"},"timestamp":"2026-07-22T09:31:22.030Z"}"#,
        );
        assert_eq!(msgs.len(), 1);
        assert!(
            matches!(&msgs[0].message, StoredMessage::User { content, .. } if content == "ping")
        );
        assert!(msgs[0].timestamp.is_some());
    }

    #[test]
    fn assistant_text_block_becomes_assistant_message() {
        let msgs = parse_one(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"pong"}]}}"#,
        );
        assert_eq!(msgs.len(), 1);
        assert!(matches!(
            &msgs[0].message,
            StoredMessage::Assistant { content, reasoning: None } if content == "pong"
        ));
    }

    #[test]
    fn thinking_attaches_to_following_text_as_reasoning() {
        let msgs = parse_one(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"pong"}]}}"#,
        );
        assert_eq!(msgs.len(), 1);
        assert!(matches!(
            &msgs[0].message,
            StoredMessage::Assistant { content, reasoning: Some(r) } if content == "pong" && r == "hmm"
        ));
    }

    #[test]
    fn thinking_plus_tool_use_becomes_reasoned_tool_call() {
        let msgs = parse_one(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"let me read"},{"type":"tool_use","id":"tc1","name":"Read","input":{"file_path":"/x"}}]}}"#,
        );
        assert_eq!(msgs.len(), 1);
        match &msgs[0].message {
            StoredMessage::ReasonedToolCall { reasoning, tool_calls, .. } => {
                assert_eq!(reasoning, "let me read");
                assert_eq!(tool_calls.len(), 1);
                assert_eq!(tool_calls[0].tool_name, "Read");
                assert_eq!(tool_calls[0].tool_call_id, "tc1");
            }
            other => panic!("expected ReasonedToolCall, got {other:?}"),
        }
    }

    #[test]
    fn dangling_thinking_kept_as_reasoning_only_message() {
        let msgs = parse_one(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"unfinished"}]}}"#,
        );
        assert_eq!(msgs.len(), 1);
        assert!(matches!(
            &msgs[0].message,
            StoredMessage::Assistant { content, reasoning: Some(r) } if content.is_empty() && r == "unfinished"
        ));
    }

    #[test]
    fn tool_result_becomes_tool_message() {
        let msgs = parse_one(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tc1","content":"file text"}]}}"#,
        );
        assert_eq!(msgs.len(), 1);
        match &msgs[0].message {
            StoredMessage::Tool { tool_call_id, output, error: None, .. } => {
                assert_eq!(tool_call_id, "tc1");
                assert_eq!(output, &serde_json::Value::String("file text".to_string()));
            }
            other => panic!("expected Tool, got {other:?}"),
        }
    }

    #[test]
    fn error_tool_result_maps_to_error_field() {
        let msgs = parse_one(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tc1","content":"boom","is_error":true}]}}"#,
        );
        assert_eq!(msgs.len(), 1);
        assert!(matches!(
            &msgs[0].message,
            StoredMessage::Tool { error: Some(e), .. } if e == "boom"
        ));
    }

    #[test]
    fn bookkeeping_and_sidechain_lines_are_skipped() {
        for line in [
            r#"{"type":"queue-operation","operation":"enqueue"}"#,
            r#"{"type":"attachment","attachment":{}}"#,
            r#"{"type":"last-prompt"}"#,
            r#"{"type":"mode"}"#,
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"x"}}"#,
        ] {
            assert!(parse_one(line).is_empty(), "expected skip for: {line}");
        }
    }

    #[test]
    fn transcript_backfills_tool_names_and_drops_orphans() {
        let text = concat!(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tc1","name":"Read","input":{}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tc1","content":"ok"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"orphan","content":"lost"}]}}"#,
        );
        let parsed = parse_transcript(text);
        let msgs = &parsed.messages;
        assert_eq!(msgs.len(), 2);
        assert!(matches!(
            &msgs[1].message,
            StoredMessage::Tool { tool_name, .. } if tool_name == "Read"
        ));
        assert_eq!(parsed.skipped_lines, 1); // the orphaned result
    }

    #[test]
    fn transcript_synthesizes_results_for_dangling_tool_calls() {
        let text = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tc9","name":"Bash","input":{}}]}}"#;
        let parsed = parse_transcript(text);
        let msgs = &parsed.messages;
        assert_eq!(msgs.len(), 2);
        assert!(matches!(
            &msgs[1].message,
            StoredMessage::Tool { tool_call_id, tool_name, .. }
                if tool_call_id == "tc9" && tool_name == "Bash"
        ));
    }

    #[test]
    fn import_writes_a_loadable_drift_session() {
        let claude_root = tempfile::tempdir().unwrap();
        let drift_base = tempfile::tempdir().unwrap();
        let proj = claude_root.path().join("projects").join("-tmp-demo");
        std::fs::create_dir_all(&proj).unwrap();
        let uuid = "11111111-2222-3333-4444-555555555555";
        std::fs::write(
            proj.join(format!("{uuid}.jsonl")),
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"hello"},"timestamp":"2026-07-22T09:31:22.030Z"}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"hi there"}]}}"#,
            ),
        )
        .unwrap();

        let report =
            import_claude_session(claude_root.path(), drift_base.path(), "test-proj", uuid)
                .unwrap();
        assert_eq!(report.message_count, 2);

        // Round-trip: the new session loads through the normal store path.
        let store =
            drift_core::SessionStore::new(drift_base.path(), "test-proj", &report.session_id)
                .unwrap();
        let (messages, _, _) = store.load_messages().unwrap();
        assert_eq!(messages.len(), 2);
        let meta = store.load_metadata().unwrap();
        assert!(meta.name.contains(uuid));
    }

    #[test]
    fn compact_boundary_drops_earlier_messages_but_keeps_summary_and_tail() {
        let text = concat!(
            r#"{"type":"user","message":{"role":"user","content":"old request"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"old reply"}]}}"#,
            "\n",
            r#"{"type":"system","subtype":"compact_boundary","content":"Conversation compacted","compactMetadata":{"trigger":"auto","preTokens":170000,"postTokens":7000}}"#,
            "\n",
            r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued... summary here"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"continuing"}]}}"#,
        );
        let parsed = parse_transcript(text);
        assert_eq!(parsed.invalidated_messages, 2);
        assert_eq!(parsed.messages.len(), 2);
        assert!(matches!(
            &parsed.messages[0].message,
            StoredMessage::User { content, .. } if content.contains("summary here")
        ));
        assert!(matches!(
            &parsed.messages[1].message,
            StoredMessage::Assistant { content, .. } if content == "continuing"
        ));
    }

    #[test]
    fn later_compact_boundary_invalidates_earlier_summary_too() {
        let text = concat!(
            r#"{"type":"user","message":{"role":"user","content":"one"}}"#,
            "\n",
            r#"{"type":"system","subtype":"compact_boundary","content":"Conversation compacted"}"#,
            "\n",
            r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"summary A"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"two"}}"#,
            "\n",
            r#"{"type":"system","subtype":"compact_boundary","content":"Conversation compacted"}"#,
            "\n",
            r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"summary B"}}"#,
        );
        let parsed = parse_transcript(text);
        assert_eq!(parsed.messages.len(), 1);
        assert!(matches!(
            &parsed.messages[0].message,
            StoredMessage::User { content, .. } if content == "summary B"
        ));
        assert_eq!(parsed.invalidated_messages, 3); // one, summary A, two
    }

    #[test]
    fn tool_result_after_boundary_with_call_before_boundary_is_dropped_as_orphan() {
        // The tool_use was compacted away; keeping its result would produce
        // a history strict providers reject. It must be dropped.
        let text = concat!(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tc1","name":"Read","input":{}}]}}"#,
            "\n",
            r#"{"type":"system","subtype":"compact_boundary","content":"Conversation compacted"}"#,
            "\n",
            r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"summary"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tc1","content":"stale"}]}}"#,
        );
        let parsed = parse_transcript(text);
        assert_eq!(parsed.messages.len(), 1);
        assert!(matches!(&parsed.messages[0].message, StoredMessage::User { .. }));
    }

    #[test]
    fn strip_frontmatter_removes_yaml_block() {
        let text = "---\nname: x\ntype: memory\n---\n\nBody line.";
        assert_eq!(strip_frontmatter(text).trim(), "Body line.");
        assert_eq!(strip_frontmatter("no frontmatter"), "no frontmatter");
        // Unterminated frontmatter is left as-is rather than eaten.
        assert_eq!(strip_frontmatter("---\nname: x\nno end"), "---\nname: x\nno end");
    }

    #[test]
    fn project_memories_migrate_into_drift_project_scope() {
        let claude_root = tempfile::tempdir().unwrap();
        let drift_base = tempfile::tempdir().unwrap();
        let proj = claude_root.path().join("projects").join("-tmp-demo");
        let memory_dir = proj.join("memory");
        std::fs::create_dir_all(&memory_dir).unwrap();

        let uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        std::fs::write(
            proj.join(format!("{uuid}.jsonl")),
            r#"{"type":"user","message":{"role":"user","content":"hello"}}"#,
        )
        .unwrap();
        // MEMORY.md is an index and must be skipped; the note's frontmatter
        // must be stripped.
        std::fs::write(memory_dir.join("MEMORY.md"), "- [note](note.md) index line").unwrap();
        std::fs::write(
            memory_dir.join("note.md"),
            "---\nname: note\n---\n\nAlways run cargo clippy after changes.",
        )
        .unwrap();
        std::fs::write(memory_dir.join("empty.md"), "---\nname: empty\n---\n\n").unwrap();

        let report =
            import_claude_session(claude_root.path(), drift_base.path(), "test-proj", uuid)
                .unwrap();
        assert_eq!(report.memories_imported, 1);

        let saved = drift_base.path().join("sessions").join("test-proj").join("memories.yaml");
        let yaml = std::fs::read_to_string(&saved).unwrap();
        assert!(yaml.contains("Always run cargo clippy"), "got: {yaml}");
        assert!(yaml.contains("migrated from Claude Code memory: note"));
        assert!(!yaml.contains("index line"), "MEMORY.md index must not be imported");

        // Re-import is idempotent: content-hash dedup adds nothing new.
        let report2 =
            import_claude_session(claude_root.path(), drift_base.path(), "test-proj", uuid)
                .unwrap();
        assert_eq!(report2.memories_imported, 0);
    }

    #[test]
    fn missing_memory_dir_imports_zero_memories() {
        let claude_root = tempfile::tempdir().unwrap();
        let drift_base = tempfile::tempdir().unwrap();
        let proj = claude_root.path().join("projects").join("-tmp-x");
        std::fs::create_dir_all(&proj).unwrap();
        let uuid = "11111111-0000-0000-0000-000000000000";
        std::fs::write(
            proj.join(format!("{uuid}.jsonl")),
            r#"{"type":"user","message":{"role":"user","content":"hi"}}"#,
        )
        .unwrap();
        let report =
            import_claude_session(claude_root.path(), drift_base.path(), "p", uuid).unwrap();
        assert_eq!(report.memories_imported, 0);
    }

    #[test]
    fn missing_uuid_yields_clear_error() {
        let claude_root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(claude_root.path().join("projects")).unwrap();
        let drift_base = tempfile::tempdir().unwrap();
        let err =
            import_claude_session(claude_root.path(), drift_base.path(), "p", "nope").unwrap_err();
        assert!(err.contains("no Claude Code session"), "got: {err}");
    }

    #[test]
    fn empty_transcript_yields_clear_error() {
        let claude_root = tempfile::tempdir().unwrap();
        let drift_base = tempfile::tempdir().unwrap();
        let proj = claude_root.path().join("projects").join("-x");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("u1.jsonl"), r#"{"type":"queue-operation"}"#).unwrap();
        let err =
            import_claude_session(claude_root.path(), drift_base.path(), "p", "u1").unwrap_err();
        assert!(err.contains("no convertible conversation messages"), "got: {err}");
    }
}
