//! The system prompt of a session.

use super::*;

/// Builds a compact project layout tree of `dir` for the system prompt, so
/// the LLM knows the file structure without probing.
///
/// `dir` must be the *session's* working directory, never the agent
/// process's `std::env::current_dir()`: one resident process serves
/// sessions opened on different projects, and a layout taken from the
/// process cwd would describe whichever directory the server happened to
/// start in. See [`session_project_layout`].
pub(crate) fn project_layout(dir: &std::path::Path) -> String {
    let mut lines =
        vec!["<project_layout>".to_string(), format!("Working directory: {}", dir.display())];
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut dirs: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        dirs.sort_by_key(|e| e.file_name());
        for entry in dirs {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "target" {
                continue;
            }
            let prefix = if entry.path().is_dir() { "📁 " } else { "📄 " };
            lines.push(format!("{prefix}{name}"));
        }
    }
    lines.push("</project_layout>".to_string());
    lines.join("\n")
}

/// [`project_layout`] for `session_id`'s own working directory, falling
/// back to the process cwd only when the session has none recorded (a
/// session restored from a pre-cwd `metadata.json`, or a unit-test
/// session created without one).
pub(crate) async fn session_project_layout(
    state: &ServerState,
    session_id: &DriftSessionId,
) -> String {
    let session_cwd = state.session_manager.get_session(session_id).await.ok().and_then(|s| s.cwd);
    let dir = session_cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    project_layout(&dir)
}

impl AcpServer {
    /// Injects the active agent's system prompt (with layered memory) into
    /// `session_id` if its in-memory message history has no `System` message.
    /// No-op when one is already present.
    ///
    /// Every provider builds its request straight from this history, so a
    /// session missing a system message sends every subsequent provider
    /// request with no system prompt at all — for Anthropic's OAuth-bearer
    /// path specifically, that also omits the identity string Sonnet-5's
    /// OAuth gate check requires on every request, which gets rejected with
    /// HTTP 429 rather than a more diagnosable 400/401.
    ///
    /// This can legitimately happen on session restore: a session whose most
    /// recent turn crashed (process killed, panic) before reaching the
    /// end-of-turn `save_messages` call restores with only whatever had been
    /// persisted before that — possibly no system message at all, if the
    /// crash happened within the session's first turn.
    ///
    /// Deliberately does NOT touch the provider's tool-documentation binding
    /// (previously did, via its own `provider.lock().await`): that binding
    /// is re-synced on every actual generation call instead (see
    /// `call_provider`'s doc), so doing it here too would only add a second,
    /// redundant contender for the same provider mutex an already-running
    /// turn holds locked for its entire LLM HTTP round-trip -- this function
    /// runs unconditionally on every `session/prompt`, including ones that
    /// turn out to be slash commands and never reach a provider call at all,
    /// so contending for that lock here made every such request visibly
    /// stall behind an unrelated in-flight generation.
    pub(super) async fn ensure_system_message(state: &ServerState, session_id: &DriftSessionId) {
        let has_system = state
            .session_manager
            .get_messages(session_id)
            .await
            .map(|msgs| msgs.iter().any(|m| matches!(m, Message::System(_))))
            .unwrap_or(false);

        if !has_system {
            tracing::warn!(
                "Session {} has no system message in its history (likely restored from a \
                 turn that never completed persistence); injecting the active agent's \
                 system prompt before the next request",
                session_id.0
            );
            let memory_text = state.memory.as_layered_prompt().await;
            let full_system_prompt = format!(
                "{}{}",
                state.base_system_prompt(),
                if memory_text.is_empty() { String::new() } else { format!("\n\n{memory_text}") },
            );
            state
                .session_manager
                .add_message(session_id, Message::System(full_system_prompt.as_str().into()))
                .await
                .ok();
        }
    }

    /// Replaces `session_id`'s active system prompt with `new_prompt`, for
    /// `/agent:<plugin>:<agent>` mid-session agent switching. Replaces every
    /// leading `Message::System` entry (there is normally exactly one) with
    /// a single new one; the rest of the history (and its compactable
    /// flags/timestamps) is left untouched, so the switch does not discard
    /// conversation context — only the instructions governing it change for
    /// subsequent turns.
    pub(crate) async fn switch_session_system_prompt(
        state: &ServerState,
        session_id: &DriftSessionId,
        new_prompt: &str,
    ) -> Result<(), drift_core::CoreError> {
        state.session_manager.switch_system_prompt(session_id, new_prompt).await
    }

    /// Builds the full default system prompt injected for a brand-new
    /// session: the active agent's base `system_prompt`, the project
    /// layout, and (when present) the layered memory prompt. This is the
    /// canonical "built-in" prompt an empty/blank
    /// `session/set_config_option` `system_prompt` value reverts to (see
    /// [`Self::SYSTEM_PROMPT_CONFIG_ID`]'s handling in
    /// [`Self::handle_set_config_option`]), so clearing a custom override
    /// restores exactly what a fresh `session/new` would have produced,
    /// not an empty string.
    ///
    /// The project layout is the *session's* working directory
    /// (see [`session_project_layout`]), so the session must already exist
    /// in the manager when this is called.
    pub(super) async fn build_default_system_prompt(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> String {
        let memory_text = state.memory.as_layered_prompt().await;
        let layout = session_project_layout(state, session_id).await;
        format!(
            "{}\n\n{layout}{}",
            state.base_system_prompt(),
            if memory_text.is_empty() { String::new() } else { format!("\n\n{memory_text}") },
        )
    }
}
