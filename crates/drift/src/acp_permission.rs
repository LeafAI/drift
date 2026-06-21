//! ACP-backed permission prompter and per-session permission runtime.
//!
//! Bridges the ACP-agnostic [`PermissionPrompter`] seam from `drift-tools` to a
//! live `session/request_permission` round-trip with the connected client, and
//! holds the per-session in-memory overlay of `*Always` decisions.

use crate::acp_server::{acp_tool_call_id, map_tool_kind};
use crate::config::PermissionMode;
use agent_client_protocol::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    SessionId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol::{Client, ConnectionTo};
use drift_core::permissions::{Permission, PermissionSet};
use drift_tools::{PermissionPrompter, PromptDecision, PromptedCall, SessionPermissionOverlay};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Stable option ids exchanged with the client.
const ALLOW_ONCE: &str = "allow-once";
const ALLOW_ALWAYS: &str = "allow-always";
const REJECT_ONCE: &str = "reject-once";
const REJECT_ALWAYS: &str = "reject-always";

/// The four permission options offered for every prompt.
pub(crate) fn permission_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption::new(ALLOW_ONCE, "Allow once", PermissionOptionKind::AllowOnce),
        PermissionOption::new(ALLOW_ALWAYS, "Allow always", PermissionOptionKind::AllowAlways),
        PermissionOption::new(REJECT_ONCE, "Reject once", PermissionOptionKind::RejectOnce),
        PermissionOption::new(REJECT_ALWAYS, "Reject always", PermissionOptionKind::RejectAlways),
    ]
}

/// Maps an ACP permission outcome to a [`PromptDecision`]. An unrecognized
/// option id is treated as a single reject (fail safe).
pub(crate) fn decision_from_outcome(outcome: &RequestPermissionOutcome) -> PromptDecision {
    match outcome {
        RequestPermissionOutcome::Cancelled => PromptDecision::Cancelled,
        RequestPermissionOutcome::Selected(sel) => match sel.option_id.0.as_ref() {
            ALLOW_ONCE => PromptDecision::AllowOnce,
            ALLOW_ALWAYS => PromptDecision::AllowAlways,
            REJECT_ONCE => PromptDecision::RejectOnce,
            REJECT_ALWAYS => PromptDecision::RejectAlways,
            _ => PromptDecision::RejectOnce,
        },
        // Non-exhaustive enum: treat any future variants as a cancel (fail safe).
        _ => PromptDecision::Cancelled,
    }
}

/// A [`PermissionPrompter`] that asks the connected ACP client via
/// `session/request_permission`.
pub struct AcpPermissionPrompter {
    session_id: String,
    connection: ConnectionTo<Client>,
}

impl AcpPermissionPrompter {
    pub fn new(session_id: String, connection: ConnectionTo<Client>) -> Self {
        Self { session_id, connection }
    }
}

#[async_trait::async_trait]
impl PermissionPrompter for AcpPermissionPrompter {
    async fn ask(&self, call: &PromptedCall, perm: &Permission) -> PromptDecision {
        let fields = ToolCallUpdateFields::new()
            .kind(map_tool_kind(&call.name))
            .status(ToolCallStatus::Pending)
            .title(format!("{} requires permission: {}", call.name, perm.to_pattern_string()))
            .raw_input(call.input.clone());
        let tool_call = ToolCallUpdate::new(acp_tool_call_id(&call.id, &call.name), fields);

        let request = RequestPermissionRequest::new(
            SessionId::new(self.session_id.clone()),
            tool_call,
            permission_options(),
        );

        // Any transport/capability failure denies once (fail safe).
        match self.connection.send_request(request).block_task().await {
            Ok(response) => decision_from_outcome(&response.outcome),
            Err(e) => {
                tracing::warn!("request_permission failed, denying: {}", e);
                PromptDecision::RejectOnce
            }
        }
    }
}

/// Handle to one session's `*Always` overlay.
pub type SessionOverlay = Arc<Mutex<SessionPermissionOverlay>>;
/// Map of session id -> overlay handle.
pub type SessionOverlays = Arc<Mutex<HashMap<String, SessionOverlay>>>;

/// Per-server permission runtime: the enforcement mode, the gap-classification
/// base policy, and the per-session overlays.
#[derive(Clone)]
pub struct PermissionRuntime {
    pub mode: PermissionMode,
    pub base: PermissionSet,
    pub overlays: SessionOverlays,
}

impl Default for PermissionRuntime {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Enforce,
            base: PermissionSet::new(),
            overlays: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl PermissionRuntime {
    pub fn new(mode: PermissionMode, base: PermissionSet) -> Self {
        Self { mode, base, overlays: Arc::new(Mutex::new(HashMap::new())) }
    }

    /// Returns the overlay for `session_id`, creating an empty one on first use.
    pub async fn overlay_for(&self, session_id: &str) -> SessionOverlay {
        let mut map = self.overlays.lock().await;
        map.entry(session_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(SessionPermissionOverlay::default())))
            .clone()
    }

    /// Drops a session's overlay (called on session close).
    pub async fn remove(&self, session_id: &str) {
        self.overlays.lock().await.remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::SelectedPermissionOutcome;

    #[test]
    fn options_cover_all_four_kinds() {
        let opts = permission_options();
        assert_eq!(opts.len(), 4);
        assert_eq!(opts[0].option_id.0.as_ref(), "allow-once");
        assert_eq!(opts[1].option_id.0.as_ref(), "allow-always");
        assert_eq!(opts[2].option_id.0.as_ref(), "reject-once");
        assert_eq!(opts[3].option_id.0.as_ref(), "reject-always");
    }

    #[test]
    fn outcome_mapping_is_total() {
        assert_eq!(
            decision_from_outcome(&RequestPermissionOutcome::Cancelled),
            PromptDecision::Cancelled
        );
        let sel = |id: &str| {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id.to_string()))
        };
        assert_eq!(decision_from_outcome(&sel("allow-once")), PromptDecision::AllowOnce);
        assert_eq!(decision_from_outcome(&sel("allow-always")), PromptDecision::AllowAlways);
        assert_eq!(decision_from_outcome(&sel("reject-once")), PromptDecision::RejectOnce);
        assert_eq!(decision_from_outcome(&sel("reject-always")), PromptDecision::RejectAlways);
        // Unknown id -> reject once (fail safe).
        assert_eq!(decision_from_outcome(&sel("bogus")), PromptDecision::RejectOnce);
    }

    #[tokio::test]
    async fn overlay_is_lazily_created_and_removed() {
        let rt = PermissionRuntime::default();
        let a = rt.overlay_for("s1").await;
        a.lock().await.granted.insert("fs:read:/x".into());
        // Same session returns the same overlay (state preserved).
        let a2 = rt.overlay_for("s1").await;
        assert!(a2.lock().await.granted.contains("fs:read:/x"));
        rt.remove("s1").await;
        // After removal a fresh overlay has no state.
        let a3 = rt.overlay_for("s1").await;
        assert!(a3.lock().await.granted.is_empty());
    }
}
