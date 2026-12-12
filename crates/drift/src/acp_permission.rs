//! ACP-backed permission prompter and per-session permission runtime.
//!
//! Bridges the ACP-agnostic [`PermissionPrompter`] seam from `drift-tools` to a
//! live `session/request_permission` round-trip with the connected client, and
//! holds the per-session in-memory overlay of `*Always` decisions.

use crate::acp_server::{acp_tool_call_id, map_tool_kind, tool_call_meta};
use crate::config::PermissionMode;
use agent_client_protocol::schema::v1::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SessionId, SessionInfoUpdate, SessionNotification, SessionUpdate,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use agent_client_protocol::{Client, ConnectionTo};
use drift_approval::{
    ApprovalBroker, ApprovalId, AskMode, Channel, Outcome as ApprovalOutcome, Withdrawal,
};
use drift_core::permissions::{Permission, PermissionSet};
use drift_tools::{
    PermissionPrompter, PromptDecision, PromptedCall, SessionPermissionOverlay, UserAnswer,
    UserPrompter,
};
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
/// option id is treated as a single reject (fail safe). `reason` is the user's
/// optional free-text comment (from the response `_meta`); it is attached to
/// reject decisions so the model can see why it was denied.
pub(crate) fn decision_from_outcome(
    outcome: &RequestPermissionOutcome,
    reason: Option<String>,
) -> PromptDecision {
    match outcome {
        RequestPermissionOutcome::Cancelled => PromptDecision::Cancelled,
        RequestPermissionOutcome::Selected(sel) => match sel.option_id.0.as_ref() {
            ALLOW_ONCE => PromptDecision::AllowOnce,
            ALLOW_ALWAYS => PromptDecision::AllowAlways,
            REJECT_ONCE => PromptDecision::RejectOnce(reason),
            REJECT_ALWAYS => PromptDecision::RejectAlways(reason),
            _ => PromptDecision::RejectOnce(reason),
        },
        // Non-exhaustive enum: treat any future variants as a cancel (fail safe).
        _ => PromptDecision::Cancelled,
    }
}

/// Extracts the user's free-text reason from a permission response `_meta`.
/// Clients may attach the typed comment as a `prompt` string; absent, empty, or
/// non-string values yield `None`.
fn reason_from_meta(meta: Option<&serde_json::Map<String, serde_json::Value>>) -> Option<String> {
    let reason = meta?.get("prompt")?.as_str()?.trim();
    (!reason.is_empty()).then(|| reason.to_string())
}

/// Runs a `session/request_permission` round-trip on a detached task so the
/// client's eventual answer is always consumed, even if the caller's future is
/// dropped (e.g. the turn is cancelled mid-prompt).
///
/// Awaiting `send_request(...)` directly ties the ACP response receiver to the
/// caller's future. When a `session/cancel` tears that future down while a
/// prompt is open, the receiver drops; the user's later click then arrives with
/// nowhere to go and the transport reports a spurious `-32603 Internal error`
/// back to the client. By owning the receiver in a task that outlives the
/// caller, the late response is delivered and quietly discarded instead.
///
/// Returns `None` if the request failed or the connection closed before a
/// response arrived.
async fn request_permission_detached(
    connection: &ConnectionTo<Client>,
    request: RequestPermissionRequest,
) -> Option<RequestPermissionResponse> {
    let connection = connection.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        // Drives the round-trip to completion even if `rx` is dropped, so the
        // ACP-level receiver stays alive to absorb the client's response.
        let _ = tx.send(connection.send_request(request).block_task().await);
    });
    match rx.await {
        Ok(Ok(response)) => Some(response),
        Ok(Err(e)) => {
            tracing::warn!("request_permission failed: {}", e);
            None
        }
        // Caller's future was dropped (turn cancelled) or the task ended without
        // a response; nothing left to decide.
        Err(_) => None,
    }
}

/// Routes approval prompts to every connection of a session's owner.
pub(crate) type ApprovalBrokerHandle =
    ApprovalBroker<RequestPermissionRequest, RequestPermissionResponse>;

/// Key under which a prompt carries its approval id in `_meta`, so a client
/// can match a later [`PERMISSION_RESOLVED_KEY`] notice to the dialog it
/// belongs to.
const APPROVAL_ID_KEY: &str = "approvalId";

/// `_meta` key on a `session/update` telling a client that a prompt it was
/// shown has been settled elsewhere (another connection answered, the turn was
/// cancelled, or nobody was left to answer) and its dialog should close.
///
/// ACP has no message for retracting a request, so this is a convention; a
/// client that does not know it simply keeps the dialog, and any answer it
/// then gives is discarded -- the call has already been decided.
pub(crate) const PERMISSION_RESOLVED_KEY: &str = "permissionResolved";

/// A copy of `request` whose `_meta` carries `approval` under
/// [`APPROVAL_ID_KEY`], keeping whatever `_meta` it already had.
pub(crate) fn request_with_approval_id(
    request: &RequestPermissionRequest,
    approval: &ApprovalId,
) -> RequestPermissionRequest {
    let mut meta = request.meta.clone().unwrap_or_default();
    meta.insert(APPROVAL_ID_KEY.into(), approval.as_str().into());
    request.clone().meta(Some(meta))
}

/// The `_meta` map of a withdrawal notice.
pub(crate) fn resolved_meta(
    approval: &ApprovalId,
    reason: &Withdrawal<RequestPermissionResponse>,
) -> serde_json::Map<String, serde_json::Value> {
    let (outcome, option_id) = match reason {
        Withdrawal::Answered(response) => match &response.outcome {
            RequestPermissionOutcome::Selected(sel) => {
                ("answered", Some(sel.option_id.0.to_string()))
            }
            _ => ("dismissed", None),
        },
        Withdrawal::Cancelled => ("cancelled", None),
        Withdrawal::NoChannel => ("expired", None),
    };
    let mut resolved = serde_json::Map::new();
    resolved.insert(APPROVAL_ID_KEY.into(), approval.as_str().into());
    resolved.insert("outcome".into(), outcome.into());
    if let Some(option_id) = option_id {
        resolved.insert("optionId".into(), option_id.into());
    }
    let mut meta = serde_json::Map::new();
    meta.insert(PERMISSION_RESOLVED_KEY.into(), serde_json::Value::Object(resolved));
    meta
}

/// One ACP connection as an approval channel.
pub(crate) struct AcpChannel {
    connection: ConnectionTo<Client>,
}

impl AcpChannel {
    pub(crate) fn new(connection: ConnectionTo<Client>) -> Self {
        Self { connection }
    }
}

#[async_trait::async_trait]
impl Channel<RequestPermissionRequest, RequestPermissionResponse> for AcpChannel {
    async fn ask(
        &self,
        _session: &str,
        approval: ApprovalId,
        request: RequestPermissionRequest,
    ) -> Option<RequestPermissionResponse> {
        request_permission_detached(&self.connection, request_with_approval_id(&request, &approval))
            .await
    }

    fn withdraw(
        &self,
        session: &str,
        approval: &ApprovalId,
        reason: &Withdrawal<RequestPermissionResponse>,
    ) {
        // Carried on a `session_info_update` with no fields set: it changes
        // nothing for a client that ignores `_meta`, and needs no new method.
        let notification = SessionNotification::new(
            SessionId::new(session.to_string()),
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new()),
        )
        .meta(Some(resolved_meta(approval, reason)));
        if let Err(e) = self.connection.send_notification(notification) {
            tracing::debug!("could not tell a client approval {approval} was settled: {e}");
        }
    }
}

/// A [`PermissionPrompter`] that asks every connection of the session's owner
/// via `session/request_permission`; the first answer decides.
pub struct AcpPermissionPrompter {
    session_id: String,
    approvals: ApprovalBrokerHandle,
    mode: AskMode,
}

impl AcpPermissionPrompter {
    /// `mode` is [`AskMode::Blocking`] when the call waits for the answer, or
    /// [`AskMode::Informational`] under `auto_approve`, where the call has
    /// already proceeded and the prompt is only a notice.
    pub(crate) fn new(session_id: String, approvals: ApprovalBrokerHandle, mode: AskMode) -> Self {
        Self { session_id, approvals, mode }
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
        let tool_call = ToolCallUpdate::new(acp_tool_call_id(&call.id, &call.name), fields)
            .meta(tool_call_meta(&call.name));

        let request = RequestPermissionRequest::new(
            SessionId::new(self.session_id.clone()),
            tool_call,
            permission_options(),
        );

        // No answer from anyone (every connection failed or closed and none
        // came back in time) denies once (fail safe).
        match self.approvals.ask(&self.session_id, request, self.mode).await {
            ApprovalOutcome::Answered(response) => {
                let reason = reason_from_meta(response.meta.as_ref());
                decision_from_outcome(&response.outcome, reason)
            }
            ApprovalOutcome::NoChannel => PromptDecision::RejectOnce(None),
        }
    }
}

/// Builds the list of [`PermissionOption`]s for an `ask_user` question.
/// Option `i` gets id `opt-{i}`, display name equal to the label, and
/// kind [`PermissionOptionKind::AllowOnce`] (the only mid-turn kind the
/// ACP schema exposes for non-permission prompts).
pub(crate) fn user_prompt_options(labels: &[String]) -> Vec<PermissionOption> {
    labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            PermissionOption::new(
                format!("opt-{i}"),
                label.clone(),
                PermissionOptionKind::AllowOnce,
            )
        })
        .collect()
}

/// Maps an ACP permission outcome back to the user-visible option label.
/// Returns `None` for `Cancelled`, unknown ids, or out-of-range indices.
pub(crate) fn label_from_outcome(
    outcome: &RequestPermissionOutcome,
    labels: &[String],
) -> Option<String> {
    match outcome {
        RequestPermissionOutcome::Selected(sel) => {
            let id = sel.option_id.0.as_ref();
            let index = id.strip_prefix("opt-")?.parse::<usize>().ok()?;
            labels.get(index).cloned()
        }
        _ => None,
    }
}

/// A [`UserPrompter`] that asks the session owner's connected ACP clients a
/// clarifying question via `session/request_permission`, reusing the only
/// mid-turn input channel stock ACP clients expose. Like a permission prompt,
/// it goes to every connection and the first answer wins.
pub struct AcpUserPrompter {
    session_id: String,
    approvals: ApprovalBrokerHandle,
}

impl AcpUserPrompter {
    pub(crate) fn new(session_id: String, approvals: ApprovalBrokerHandle) -> Self {
        Self { session_id, approvals }
    }
}

#[async_trait::async_trait]
impl UserPrompter for AcpUserPrompter {
    async fn ask_question(&self, question: &str, options: &[String]) -> Option<UserAnswer> {
        let fields = ToolCallUpdateFields::new()
            .kind(map_tool_kind("ask_user"))
            .status(ToolCallStatus::Pending)
            .title(question.to_string());
        let tool_call = ToolCallUpdate::new(acp_tool_call_id(&None, "ask_user"), fields)
            .meta(tool_call_meta("ask_user"));

        let request = RequestPermissionRequest::new(
            SessionId::new(self.session_id.clone()),
            tool_call,
            user_prompt_options(options),
        );

        let ApprovalOutcome::Answered(response) =
            self.approvals.ask(&self.session_id, request, AskMode::Blocking).await
        else {
            return None;
        };
        let label = label_from_outcome(&response.outcome, options)?;
        // Reuses the same `_meta.prompt` free-text convention a permission
        // prompt's `Reject*` decisions already carry (see `reason_from_meta`)
        // -- a client that already supports attaching a comment to a
        // permission response gets this for `ask_user` answers for free,
        // with no new protocol field.
        let extra = reason_from_meta(response.meta.as_ref());
        Some(UserAnswer { label, extra })
    }

    async fn ask_secret(&self, purpose: &str) -> Option<String> {
        let fields = ToolCallUpdateFields::new()
            .kind(map_tool_kind("agent_open"))
            .status(ToolCallStatus::Pending)
            .title(purpose.to_string());
        let tool_call = ToolCallUpdate::new(acp_tool_call_id(&None, "agent_open"), fields)
            .meta(tool_call_meta("agent_open"));
        let options = vec![
            PermissionOption::new("submit", "Submit", PermissionOptionKind::AllowOnce),
            PermissionOption::new("cancel", "Cancel", PermissionOptionKind::RejectOnce),
        ];
        let request = RequestPermissionRequest::new(
            SessionId::new(self.session_id.clone()),
            tool_call,
            options,
        );
        let ApprovalOutcome::Answered(response) =
            self.approvals.ask(&self.session_id, request, AskMode::Blocking).await
        else {
            return None;
        };
        let selected = match &response.outcome {
            RequestPermissionOutcome::Selected(sel) => sel.option_id.0.as_ref() == "submit",
            _ => false,
        };
        if !selected {
            return None;
        }
        // Prefer the dedicated key. Fall back to the comment field stock clients already send.
        // This string is returned to the caller and must not be logged here.
        let meta = response.meta.as_ref()?;
        let raw = meta
            .get("driftCredential")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                meta.get("prompt").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty())
            })?;
        Some(raw.trim().to_string())
    }
}

/// Handle to one session's `*Always` overlay.
pub type SessionOverlay = Arc<Mutex<SessionPermissionOverlay>>;
/// Map of session id -> overlay handle.
pub type SessionOverlays = Arc<Mutex<HashMap<String, SessionOverlay>>>;
/// Map of session id -> a `session/set_mode`-installed permission mode
/// override, taking priority over [`PermissionRuntime::mode`] for that
/// session only. In-memory only, mirroring [`SessionOverlays`] -- a session
/// resumed in a fresh process reverts to the configured default mode.
pub type SessionModeOverrides = Arc<Mutex<HashMap<String, PermissionMode>>>;

/// Per-server permission runtime: the default enforcement mode (from
/// `config.yaml`, applied to a session that never called `session/set_mode`),
/// the gap-classification base policy, the per-session overlays, and the
/// per-session mode overrides `session/set_mode` installs.
#[derive(Clone)]
pub struct PermissionRuntime {
    pub mode: PermissionMode,
    pub base: PermissionSet,
    pub overlays: SessionOverlays,
    pub mode_overrides: SessionModeOverrides,
}

impl Default for PermissionRuntime {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Enforce,
            base: PermissionSet::new(),
            overlays: Arc::new(Mutex::new(HashMap::new())),
            mode_overrides: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl PermissionRuntime {
    pub fn new(mode: PermissionMode, base: PermissionSet) -> Self {
        Self {
            mode,
            base,
            overlays: Arc::new(Mutex::new(HashMap::new())),
            mode_overrides: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Returns the overlay for `session_id`, creating an empty one on first use.
    pub async fn overlay_for(&self, session_id: &str) -> SessionOverlay {
        let mut map = self.overlays.lock().await;
        map.entry(session_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(SessionPermissionOverlay::default())))
            .clone()
    }

    /// The permission mode actually in effect for `session_id`: its
    /// `session/set_mode` override if one was installed, otherwise the
    /// server-wide configured default (`self.mode`). Every call site that
    /// used to read `state.permissions.mode` directly should read this
    /// instead, so `session/set_mode` genuinely changes enforcement rather
    /// than only updating a cosmetic label.
    pub async fn effective_mode(&self, session_id: &str) -> PermissionMode {
        self.mode_overrides.lock().await.get(session_id).copied().unwrap_or(self.mode)
    }

    /// Installs a `session/set_mode` override for `session_id`, taking
    /// priority over the configured default for the rest of the session (or
    /// until overridden again). In-memory only -- see [`SessionModeOverrides`].
    pub async fn set_mode_override(&self, session_id: &str, mode: PermissionMode) {
        self.mode_overrides.lock().await.insert(session_id.to_string(), mode);
    }

    /// Drops a session's overlay and mode override (called on session close).
    pub async fn remove(&self, session_id: &str) {
        self.overlays.lock().await.remove(session_id);
        self.mode_overrides.lock().await.remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::v1::SelectedPermissionOutcome;

    #[test]
    fn user_option_ids_are_index_based() {
        let labels = vec!["Yes".to_string(), "No".to_string(), "Maybe".to_string()];
        let opts = user_prompt_options(&labels);
        assert_eq!(opts.len(), 3);
        assert_eq!(opts[0].option_id.0.as_ref(), "opt-0");
        assert_eq!(opts[1].option_id.0.as_ref(), "opt-1");
        assert_eq!(opts[2].option_id.0.as_ref(), "opt-2");
        assert_eq!(opts[0].name, "Yes");
        assert_eq!(opts[1].name, "No");
        assert_eq!(opts[2].name, "Maybe");
    }

    #[test]
    fn label_from_outcome_maps_selected_index() {
        let labels = vec!["Alpha".to_string(), "Beta".to_string()];
        let sel = |id: &str| {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id.to_string()))
        };
        assert_eq!(label_from_outcome(&sel("opt-0"), &labels), Some("Alpha".to_string()));
        assert_eq!(label_from_outcome(&sel("opt-1"), &labels), Some("Beta".to_string()));
    }

    #[test]
    fn label_from_outcome_unknown_or_cancelled_is_none() {
        let labels = vec!["Alpha".to_string(), "Beta".to_string()];
        let sel = |id: &str| {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id.to_string()))
        };
        // Unknown id
        assert_eq!(label_from_outcome(&sel("opt-99"), &labels), None);
        // Bogus non-opt id
        assert_eq!(label_from_outcome(&sel("bogus"), &labels), None);
        // Cancelled
        assert_eq!(label_from_outcome(&RequestPermissionOutcome::Cancelled, &labels), None);
    }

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
            decision_from_outcome(&RequestPermissionOutcome::Cancelled, None),
            PromptDecision::Cancelled
        );
        let sel = |id: &str| {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id.to_string()))
        };
        assert_eq!(decision_from_outcome(&sel("allow-once"), None), PromptDecision::AllowOnce);
        assert_eq!(decision_from_outcome(&sel("allow-always"), None), PromptDecision::AllowAlways);
        assert_eq!(
            decision_from_outcome(&sel("reject-once"), None),
            PromptDecision::RejectOnce(None)
        );
        assert_eq!(
            decision_from_outcome(&sel("reject-always"), None),
            PromptDecision::RejectAlways(None)
        );
        // Unknown id -> reject once (fail safe).
        assert_eq!(decision_from_outcome(&sel("bogus"), None), PromptDecision::RejectOnce(None));
        // The user's reason rides along to the reject decision.
        assert_eq!(
            decision_from_outcome(&sel("reject-once"), Some("use the other file".into())),
            PromptDecision::RejectOnce(Some("use the other file".into()))
        );
    }

    #[test]
    fn reason_from_meta_reads_prompt_key() {
        let mut meta = serde_json::Map::new();
        meta.insert("prompt".into(), serde_json::json!("no, use jvm instead"));
        assert_eq!(reason_from_meta(Some(&meta)), Some("no, use jvm instead".to_string()));

        // Missing key, empty/whitespace, and non-string values yield None.
        assert_eq!(reason_from_meta(None), None);
        assert_eq!(reason_from_meta(Some(&serde_json::Map::new())), None);
        let mut blank = serde_json::Map::new();
        blank.insert("prompt".into(), serde_json::json!("   "));
        assert_eq!(reason_from_meta(Some(&blank)), None);
        let mut numeric = serde_json::Map::new();
        numeric.insert("prompt".into(), serde_json::json!(42));
        assert_eq!(reason_from_meta(Some(&numeric)), None);
    }

    // ---- approval broadcast wire shapes ----------------------------------

    fn sample_request() -> RequestPermissionRequest {
        let fields = ToolCallUpdateFields::new().title("t");
        RequestPermissionRequest::new(
            SessionId::new("s"),
            ToolCallUpdate::new("call-1", fields),
            permission_options(),
        )
    }

    fn approval(n: &str) -> ApprovalId {
        ApprovalId::from_str_for_tests(n)
    }

    #[test]
    fn the_approval_id_is_added_to_meta_without_disturbing_existing_meta() {
        let mut existing = serde_json::Map::new();
        existing.insert("client".into(), serde_json::json!("keep-me"));
        let request = sample_request().meta(Some(existing));
        let tagged = request_with_approval_id(&request, &approval("appr-9"));
        let meta = tagged.meta.expect("meta");
        assert_eq!(meta["approvalId"], "appr-9");
        assert_eq!(meta["client"], "keep-me", "pre-existing _meta must survive");
        // The original is untouched (the broker reuses it for replays).
        assert!(request.meta.unwrap().get("approvalId").is_none());
    }

    #[test]
    fn a_request_without_meta_still_gets_an_approval_id() {
        let tagged = request_with_approval_id(&sample_request(), &approval("appr-1"));
        assert_eq!(tagged.meta.unwrap()["approvalId"], "appr-1");
    }

    #[test]
    fn the_resolved_notice_names_the_approval_and_who_won() {
        let selected = RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new("allow-once".to_string()),
        ));
        let meta = resolved_meta(&approval("appr-3"), &Withdrawal::Answered(selected));
        let resolved = &meta[PERMISSION_RESOLVED_KEY];
        assert_eq!(resolved["approvalId"], "appr-3");
        assert_eq!(resolved["outcome"], "answered");
        assert_eq!(resolved["optionId"], "allow-once");
    }

    #[test]
    fn the_resolved_notice_distinguishes_cancelled_expired_and_dismissed() {
        let outcome = |w: Withdrawal<RequestPermissionResponse>| {
            resolved_meta(&approval("a"), &w)[PERMISSION_RESOLVED_KEY]["outcome"].clone()
        };
        assert_eq!(outcome(Withdrawal::Cancelled), "cancelled");
        assert_eq!(outcome(Withdrawal::NoChannel), "expired");
        assert_eq!(
            outcome(Withdrawal::Answered(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled
            ))),
            "dismissed"
        );
        // Only an answer names an option.
        let none = resolved_meta(&approval("a"), &Withdrawal::Cancelled);
        assert!(none[PERMISSION_RESOLVED_KEY].get("optionId").is_none());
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

    // ========================================================================
    // per-session permission-mode override tests
    // ========================================================================

    #[tokio::test]
    async fn effective_mode_falls_back_to_the_configured_default_with_no_override() {
        let rt = PermissionRuntime::new(PermissionMode::Enforce, PermissionSet::new());
        assert_eq!(rt.effective_mode("s1").await, PermissionMode::Enforce);
    }

    #[tokio::test]
    async fn set_mode_override_takes_priority_over_the_configured_default() {
        let rt = PermissionRuntime::new(PermissionMode::Enforce, PermissionSet::new());
        rt.set_mode_override("s1", PermissionMode::Plan).await;
        assert_eq!(rt.effective_mode("s1").await, PermissionMode::Plan);
        // A different, unrelated session is unaffected.
        assert_eq!(rt.effective_mode("s2").await, PermissionMode::Enforce);
    }

    #[tokio::test]
    async fn set_mode_override_can_be_changed_again() {
        let rt = PermissionRuntime::new(PermissionMode::Enforce, PermissionSet::new());
        rt.set_mode_override("s1", PermissionMode::Bypass).await;
        assert_eq!(rt.effective_mode("s1").await, PermissionMode::Bypass);
        rt.set_mode_override("s1", PermissionMode::Ask).await;
        assert_eq!(rt.effective_mode("s1").await, PermissionMode::Ask);
    }

    #[tokio::test]
    async fn remove_clears_the_mode_override_too() {
        let rt = PermissionRuntime::new(PermissionMode::Enforce, PermissionSet::new());
        rt.set_mode_override("s1", PermissionMode::Plan).await;
        rt.remove("s1").await;
        assert_eq!(
            rt.effective_mode("s1").await,
            PermissionMode::Enforce,
            "removing a session must revert it to the configured default mode"
        );
    }
}
