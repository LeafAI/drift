//! Who is asked for permission, if anyone.

use super::*;

/// A resolved permission/user prompter pair for one turn, built once per
/// `session/prompt` (or `schedule_wakeup` re-entry) and threaded through
/// `run_tool_calling_loop`. `None` in either slot means no interactive
/// channel is available for that concern.
pub(super) type TurnPrompters =
    (Option<Arc<dyn drift_tools::PermissionPrompter>>, Option<Arc<dyn drift_tools::UserPrompter>>);

impl AcpServer {
    /// True when a `schedule_wakeup` re-entry should build a live permission
    /// prompter for its turn (in addition to already having a connected
    /// client) — i.e. exactly the condition under which the foreground
    /// `session/prompt` path builds one (see the prompter construction in
    /// `handle_prompt_request`). Extracted as a pure, unit-testable function
    /// so the gating logic is covered without needing a live ACP connection.
    pub(super) fn wakeup_should_prompt(mode: crate::config::PermissionMode) -> bool {
        mode.wants_interactive_prompter()
    }

    /// The prompters for a turn nobody just started: a `schedule_wakeup`
    /// re-entry or a follow-up after a background task finishes.
    ///
    /// Such a turn used to bind to the oldest attached connection and ask it.
    /// Now it asks every connection of the session's owner, so the question is
    /// "is anyone who may answer attached?" rather than "is anyone attached?":
    /// a connection belonging to somebody else would only ever be refused.
    ///
    /// With nobody to ask there is no interactive prompter at all (not one
    /// that waits out the reconnect grace period for every permission gap), so
    /// an unattended turn behaves exactly as it did before: gaps deny at once.
    /// `plan` mode still gets a [`drift_tools::NullPermissionPrompter`] so its
    /// mutation block applies even with no client -- falling through to no
    /// prompter would route calls through the registry's static permission
    /// set, which has no concept of `plan_mode` and could let an explicitly
    /// allowed mutation through. It is never actually invoked in that mode
    /// (mutations deny outright, non-mutating gaps auto-allow).
    pub(super) fn background_turn_prompters(
        state: &ServerState,
        session_id: &str,
        mode: crate::config::PermissionMode,
    ) -> TurnPrompters {
        if state.connections.has_approver(session_id) {
            if Self::wakeup_should_prompt(mode) {
                let approvals = state.connections.approvals().clone();
                return (
                    Some(Self::build_permission_prompter(
                        mode,
                        session_id.to_string(),
                        approvals.clone(),
                    )),
                    Some(Arc::new(crate::acp_permission::AcpUserPrompter::new(
                        session_id.to_string(),
                        approvals,
                    ))),
                );
            }
            return (None, None);
        }
        if mode.blocks_mutations() {
            return (Some(Arc::new(drift_tools::NullPermissionPrompter) as Arc<_>), None);
        }
        (None, None)
    }

    /// Builds the live [`drift_tools::PermissionPrompter`] for `session_id`
    /// over `connection`, wrapped in [`drift_tools::AutoApprovingPrompter`]
    /// when `mode` is `AutoApprove` -- the real `session/request_permission`
    /// is still sent to the client either way (so it can show/log the
    /// request), but under `AutoApprove` the tool call never waits for the
    /// client's actual answer. Shared by every prompter construction site
    /// (`handle_prompt_request`, `schedule_wakeup` re-entry, chat mode) so
    /// they can't drift out of sync on how `AutoApprove` is applied.
    pub(super) fn build_permission_prompter(
        mode: crate::config::PermissionMode,
        session_id: String,
        approvals: crate::acp_permission::ApprovalBrokerHandle,
    ) -> Arc<dyn drift_tools::PermissionPrompter> {
        // Under `auto_approve` the call has already been allowed by the time
        // the prompt is shown, so it is only a notice: it must not be replayed
        // to a connection that attaches later (it would look like a pending
        // question about something that already ran) and must not keep the
        // turn waiting for a reader.
        let ask_mode = if mode.auto_approves() {
            drift_approval::AskMode::Informational
        } else {
            drift_approval::AskMode::Blocking
        };
        let base =
            crate::acp_permission::AcpPermissionPrompter::new(session_id, approvals, ask_mode);
        if mode.auto_approves() {
            Arc::new(drift_tools::AutoApprovingPrompter::new(Arc::new(base)))
        } else {
            Arc::new(base)
        }
    }

    /// Resolves the permissions a call needs, once, at launch, for a run that will go on without
    /// the user: asks in `ask` mode, allows everything in `bypass`, and otherwise leaves the
    /// decision to the registry's own policy when the task runs. `Err` carries the refusal the
    /// model is shown.
    pub(super) async fn launch_permissions(
        state: &ServerState,
        session_id: &DriftSessionId,
        ask: Option<&AskResolution<'_>>,
        tc: &ToolCall,
    ) -> Result<Option<PermissionSet>, String> {
        if let Some(ask) = ask {
            let ctx = Self::make_session_context(state, session_id).await;
            let required = state.tool_registry.required_permissions(&tc.name, &tc.arguments, &ctx);
            let mut granted = PermissionSet::new();
            for perm in &required {
                let call = PromptedCall {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    input: tc.arguments.clone(),
                };
                match drift_tools::resolve_permission_with_mode(
                    ask.base,
                    ask.overlay.as_ref(),
                    ask.prompter,
                    &call,
                    perm,
                    ask.plan_mode,
                )
                .await
                {
                    ResolvedPermission::Allow => granted.allow(perm.to_pattern_string()),
                    ResolvedPermission::Deny { reason, always } => {
                        return Err(permission_denied_message(&tc.name, reason.as_deref(), always));
                    }
                }
            }
            return Ok(Some(granted));
        }
        if state.permissions.effective_mode(&session_id.0).await.skips_permission_checks() {
            return Ok(Some(PermissionSet::from_allowed_patterns(["*"])));
        }
        Ok(None)
    }
}
