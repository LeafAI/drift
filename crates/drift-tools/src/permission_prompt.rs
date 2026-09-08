//! ACP-agnostic permission-prompt seam for the ask-permission flow.
//!
//! `drift-tools` defines the prompter trait and the pure resolution logic so it
//! is unit-testable with a mock and carries no ACP dependency. The concrete
//! ACP-backed prompter lives in the `drift` binary crate.

use crate::Permission;
use drift_core::permissions::{Decision, PermissionSet};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::Mutex;

/// A tool call presented to the user when asking for permission.
#[derive(Debug, Clone)]
pub struct PromptedCall {
    pub id: Option<String>,
    pub name: String,
    pub input: serde_json::Value,
}

/// The user's response to a single permission prompt. Reject variants carry an
/// optional free-text reason the user supplied (e.g. via the permission
/// response `_meta`), so it can be surfaced to the model in the denied result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptDecision {
    AllowOnce,
    AllowAlways,
    RejectOnce(Option<String>),
    RejectAlways(Option<String>),
    Cancelled,
}

/// Asks an interactive client to approve a permission. Implemented by the ACP
/// layer; mocked in tests.
#[async_trait::async_trait]
pub trait PermissionPrompter: Send + Sync {
    async fn ask(&self, call: &PromptedCall, perm: &Permission) -> PromptDecision;
}

/// A [`PermissionPrompter`] with no live client to ask: every gap denies
/// once (fail safe), matching the historical behavior of routing a call
/// with no prompter through the plain enforce-mode registry check.
///
/// Exists so `plan` permission mode can always route calls through
/// [`resolve_permission_with_mode`]'s `plan_mode` pre-check -- and therefore
/// always deny mutations -- even when there is no interactive connection to
/// prompt on (e.g. a `schedule_wakeup` re-entry firing after the client
/// disconnected). Without this, such a call would fall back to the tool
/// registry's static permission set, which has no concept of `plan_mode`
/// and could allow a mutation an explicit `allow` pattern covers, defeating
/// `plan` mode's guarantee. In practice `plan` mode never actually invokes
/// this prompter (mutations deny outright, non-mutating gaps auto-allow),
/// but it still has to be a real, well-behaved prompter to satisfy the
/// `AskResolution` plumbing.
pub struct NullPermissionPrompter;

#[async_trait::async_trait]
impl PermissionPrompter for NullPermissionPrompter {
    async fn ask(&self, _call: &PromptedCall, _perm: &Permission) -> PromptDecision {
        PromptDecision::RejectOnce(None)
    }
}

/// A [`PermissionPrompter`] with no live client to ask, for a caller in
/// `auto_approve`-equivalent standing that must still route every gap
/// through [`resolve_permission_with_mode`] (so `plan_mode`'s own
/// mutation-blocking pre-check still applies first) but has nothing to
/// actually notify: every gap allows once immediately.
///
/// Exists for the `delegate` tool's sub-sessions specifically: a
/// delegation never has a live ACP connection to prompt on (it runs fully
/// in the background), so an inherited or explicitly requested `ask` mode
/// is downgraded to `auto_approve` at the call site -- but even
/// `auto_approve` normally still sends a real (if non-blocking)
/// notification via [`AutoApprovingPrompter`]; a delegation has no
/// underlying prompter to wrap for that notification, so it uses this
/// prompter instead, which just allows without attempting to notify
/// anyone. Unlike [`NullPermissionPrompter`], which exists specifically to
/// preserve `plan` mode's deny-by-default guarantee with no client, this
/// preserves `auto_approve`'s allow-by-default guarantee with no client.
pub struct AutoApprovingNullPrompter;

#[async_trait::async_trait]
impl PermissionPrompter for AutoApprovingNullPrompter {
    async fn ask(&self, _call: &PromptedCall, _perm: &Permission) -> PromptDecision {
        PromptDecision::AllowOnce
    }
}

/// Implements `auto_approve` permission mode: wraps a real prompter so the
/// underlying request is still actually sent (the client can show/log it,
/// exactly as under `ask` mode), but the tool call does not wait for the
/// client's answer -- `ask()` returns [`PromptDecision::AllowOnce`]
/// immediately while the real request keeps running in the background.
///
/// This is what distinguishes `auto_approve` from `bypass`: `bypass` skips
/// permission classification entirely (the client is never told anything
/// happened), while `auto_approve` still classifies and still notifies the
/// client -- it just never blocks the model on that notification's answer.
/// The eventual real answer (once it arrives) is intentionally discarded;
/// there is nothing left to apply it to.
pub struct AutoApprovingPrompter<P> {
    inner: Arc<P>,
}

impl<P: PermissionPrompter + 'static> AutoApprovingPrompter<P> {
    pub fn new(inner: Arc<P>) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl<P: PermissionPrompter + 'static> PermissionPrompter for AutoApprovingPrompter<P> {
    async fn ask(&self, call: &PromptedCall, perm: &Permission) -> PromptDecision {
        let inner = Arc::clone(&self.inner);
        let call = call.clone();
        let perm = perm.clone();
        // Fire-and-forget: the real prompter's request/response round-trip
        // runs to completion on its own task, so a slow or non-responding
        // client never blocks this call, and the request is still genuinely
        // delivered (visible to the client) rather than silently skipped.
        tokio::spawn(async move {
            let _ = inner.ask(&call, &perm).await;
        });
        PromptDecision::AllowOnce
    }
}

/// Per-session, in-memory record of `*Always` decisions. Holds exact resolved
/// permission strings only; never persisted.
#[derive(Debug, Default)]
pub struct SessionPermissionOverlay {
    pub granted: HashSet<String>,
    pub denied: HashSet<String>,
}

/// Final per-permission resolution after consulting the overlay, the base
/// policy, and (for gaps) the prompter. `Deny` carries the user's optional
/// free-text reason (when one was supplied interactively) and whether the
/// denial is permanent for the rest of the session (`RejectAlways` / a
/// cached `denied` entry / a static policy deny) versus a single-call
/// `RejectOnce` — callers use this to tell the model whether retrying later
/// in the session is worth attempting again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedPermission {
    Allow,
    Deny { reason: Option<String>, always: bool },
}

/// The reason attached to a `plan`-mode denial, surfaced to the model so it
/// understands the call was blocked by the active mode, not by policy.
pub const PLAN_MODE_DENY_REASON: &str =
    "blocked in plan mode: this session can only read/inspect, not make changes";

/// Resolves a single permission for one tool call.
///
/// Order: session `denied` -> Deny; session `granted` -> Allow; else
/// `base.classify`: `Allow`/`Deny` map directly; `Ask` prompts. A `*Always`
/// outcome records the exact permission string in the overlay. `Cancelled`,
/// `RejectOnce`, and `RejectAlways` all deny (fail safe).
pub async fn resolve_permission(
    base: &PermissionSet,
    overlay: &Mutex<SessionPermissionOverlay>,
    prompter: &dyn PermissionPrompter,
    call: &PromptedCall,
    perm: &Permission,
) -> ResolvedPermission {
    resolve_permission_with_mode(base, overlay, prompter, call, perm, false).await
}

/// Like [`resolve_permission`], but takes `plan_mode` explicitly (`true` for
/// `plan` permission mode) instead of always passing `false`.
///
/// `plan_mode` matches the "let the model investigate freely, never
/// interrupt for reads" expectation a plan/read-only mode is expected to
/// have (mirroring tools like Claude Code's Plan Mode), not "ask like `ask`
/// mode but block mutations":
/// - A [`Permission::is_mutating`] permission is denied outright *before*
///   consulting the overlay or prompter -- the model can never reach an
///   interactive prompt for a state-changing call, and never executes one.
/// - A non-mutating permission still honors explicit `allow`/`deny`
///   patterns (an operator's explicit `deny:` rule is never silently
///   bypassed), but a *gap* (`Decision::Ask`) resolves straight to `Allow`
///   without ever prompting -- plan mode's whole point is that read/inspect
///   work proceeds uninterrupted. `prompter` is therefore never actually
///   invoked when `plan_mode` is true (kept as a parameter only so callers
///   can share the same `AskResolution` plumbing `ask`/`auto_approve` use).
///
/// See [`resolve_permission`]'s doc for the full non-`plan_mode` resolution
/// order, which this reduces to when `plan_mode` is `false`.
pub async fn resolve_permission_with_mode(
    base: &PermissionSet,
    overlay: &Mutex<SessionPermissionOverlay>,
    prompter: &dyn PermissionPrompter,
    call: &PromptedCall,
    perm: &Permission,
    plan_mode: bool,
) -> ResolvedPermission {
    if plan_mode && perm.is_mutating() {
        return ResolvedPermission::Deny {
            reason: Some(PLAN_MODE_DENY_REASON.to_string()),
            always: true,
        };
    }

    let key = perm.to_pattern_string();
    {
        let guard = overlay.lock().await;
        if guard.denied.contains(&key) {
            return ResolvedPermission::Deny { reason: None, always: true };
        }
        if guard.granted.contains(&key) {
            return ResolvedPermission::Allow;
        }
    }

    match base.classify(perm) {
        Decision::Allow => ResolvedPermission::Allow,
        Decision::Deny => ResolvedPermission::Deny { reason: None, always: true },
        // A non-mutating gap under plan mode auto-allows without ever
        // prompting -- see this function's doc for why.
        Decision::Ask if plan_mode => ResolvedPermission::Allow,
        Decision::Ask => match prompter.ask(call, perm).await {
            PromptDecision::AllowOnce => ResolvedPermission::Allow,
            PromptDecision::AllowAlways => {
                overlay.lock().await.granted.insert(key);
                ResolvedPermission::Allow
            }
            PromptDecision::RejectOnce(reason) => {
                ResolvedPermission::Deny { reason, always: false }
            }
            PromptDecision::RejectAlways(reason) => {
                overlay.lock().await.denied.insert(key);
                ResolvedPermission::Deny { reason, always: true }
            }
            PromptDecision::Cancelled => ResolvedPermission::Deny { reason: None, always: false },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingPrompter {
        decision: PromptDecision,
        calls: AtomicUsize,
    }
    impl CountingPrompter {
        fn new(decision: PromptDecision) -> Self {
            Self { decision, calls: AtomicUsize::new(0) }
        }
    }
    #[async_trait::async_trait]
    impl PermissionPrompter for CountingPrompter {
        async fn ask(&self, _call: &PromptedCall, _perm: &Permission) -> PromptDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decision.clone()
        }
    }

    fn call() -> PromptedCall {
        PromptedCall { id: None, name: "file_read".into(), input: serde_json::json!({}) }
    }

    #[tokio::test]
    async fn allow_match_does_not_prompt() {
        let mut base = PermissionSet::new();
        base.allow("fs:read:*");
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::RejectOnce(None));
        let perm = Permission::FsRead("/x".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Allow
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn deny_match_does_not_prompt() {
        let mut base = PermissionSet::new();
        base.deny("fs:read:/etc/*");
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::AllowOnce);
        let perm = Permission::FsRead("/etc/passwd".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Deny { reason: None, always: true }
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn allow_once_allows_without_caching() {
        let base = PermissionSet::new(); // everything is a gap
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::AllowOnce);
        let perm = Permission::FsRead("/x".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Allow
        );
        // Not cached: a second identical resolution prompts again.
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Allow
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
        assert!(overlay.lock().await.granted.is_empty());
    }

    #[tokio::test]
    async fn allow_always_caches_exact_permission() {
        let base = PermissionSet::new();
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::AllowAlways);
        let perm = Permission::FsRead("/x".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Allow
        );
        // Cached: same exact perm is not re-asked.
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Allow
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
        // A different path is a different gap -> re-asks.
        let other = Permission::FsRead("/y".into());
        let _ = resolve_permission(&base, &overlay, &prompter, &call(), &other).await;
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reject_always_caches_deny_and_cancel_denies() {
        let base = PermissionSet::new();
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let reject = CountingPrompter::new(PromptDecision::RejectAlways(None));
        let perm = Permission::FsRead("/x".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &reject, &call(), &perm).await,
            ResolvedPermission::Deny { reason: None, always: true }
        );
        // Cached deny: not re-asked.
        assert_eq!(
            resolve_permission(&base, &overlay, &reject, &call(), &perm).await,
            ResolvedPermission::Deny { reason: None, always: true }
        );
        assert_eq!(reject.calls.load(Ordering::SeqCst), 1);

        // Cancelled denies (fail safe), but only for this one call.
        let cancel = CountingPrompter::new(PromptDecision::Cancelled);
        let perm2 = Permission::FsRead("/z".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &cancel, &call(), &perm2).await,
            ResolvedPermission::Deny { reason: None, always: false }
        );
    }

    #[tokio::test]
    async fn reject_once_denies_only_this_call() {
        let base = PermissionSet::new(); // gap -> prompts
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::RejectOnce(None));
        let perm = Permission::FsRead("/x".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Deny { reason: None, always: false }
        );
        // Not cached: prompts again for the same permission.
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Deny { reason: None, always: false }
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reject_reason_flows_through_to_deny() {
        let base = PermissionSet::new(); // gap -> prompts
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter =
            CountingPrompter::new(PromptDecision::RejectOnce(Some("use the other file".into())));
        let perm = Permission::FsRead("/x".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Deny { reason: Some("use the other file".into()), always: false }
        );
    }

    #[tokio::test]
    async fn reject_always_reason_flows_through_to_deny() {
        let base = PermissionSet::new(); // gap -> prompts
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::RejectAlways(Some(
            "never allow network access".into(),
        )));
        let perm = Permission::FsRead("/x".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &prompter, &call(), &perm).await,
            ResolvedPermission::Deny {
                reason: Some("never allow network access".into()),
                always: true
            }
        );
    }

    // ========================================================================
    // plan mode tests
    // ========================================================================

    #[tokio::test]
    async fn null_prompter_denies_once_for_a_gap() {
        let base = PermissionSet::new(); // gap
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let perm = Permission::FsRead("/x".into());
        let result =
            resolve_permission(&base, &overlay, &NullPermissionPrompter, &call(), &perm).await;
        assert_eq!(result, ResolvedPermission::Deny { reason: None, always: false });
    }

    #[tokio::test]
    async fn plan_mode_with_null_prompter_still_blocks_mutations_with_no_connection() {
        // Regression test: plan mode's mutation block must apply even when
        // there is no live prompter to ask (e.g. a schedule_wakeup re-entry
        // after the client disconnected) -- NullPermissionPrompter keeps the
        // call on the plan_mode path instead of falling back to a registry
        // policy that has no concept of "plan mode".
        let mut base = PermissionSet::new();
        base.allow("shell:exec:*"); // would otherwise be explicitly allowed
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let perm = Permission::ShellExec("git push".into());
        let result = resolve_permission_with_mode(
            &base,
            &overlay,
            &NullPermissionPrompter,
            &call(),
            &perm,
            true,
        )
        .await;
        assert_eq!(
            result,
            ResolvedPermission::Deny {
                reason: Some(PLAN_MODE_DENY_REASON.to_string()),
                always: true
            }
        );
    }

    #[tokio::test]
    async fn plan_mode_denies_mutating_permission_without_prompting() {
        let base = PermissionSet::new(); // would otherwise be a gap -> prompt
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::AllowOnce);
        let perm = Permission::ShellExec("rm -rf /".into());
        let result =
            resolve_permission_with_mode(&base, &overlay, &prompter, &call(), &perm, true).await;
        assert_eq!(
            result,
            ResolvedPermission::Deny {
                reason: Some(PLAN_MODE_DENY_REASON.to_string()),
                always: true
            }
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0, "must not prompt in plan mode");
    }

    #[tokio::test]
    async fn plan_mode_still_allows_non_mutating_permission_via_base_policy() {
        let mut base = PermissionSet::new();
        base.allow("fs:read:*");
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::RejectOnce(None));
        let perm = Permission::FsRead("/x".into());
        let result =
            resolve_permission_with_mode(&base, &overlay, &prompter, &call(), &perm, true).await;
        assert_eq!(result, ResolvedPermission::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn plan_mode_auto_allows_a_non_mutating_gap_without_prompting() {
        // Plan mode's whole point is uninterrupted read/inspect work: a
        // non-mutating gap must resolve to Allow without ever invoking the
        // prompter, unlike `ask` mode where the same gap would prompt.
        let base = PermissionSet::new(); // gap
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::RejectOnce(None));
        let perm = Permission::HttpFetch("https://example.com".into());
        let result =
            resolve_permission_with_mode(&base, &overlay, &prompter, &call(), &perm, true).await;
        assert_eq!(result, ResolvedPermission::Allow);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "plan mode must never prompt for a non-mutating gap"
        );
    }

    #[tokio::test]
    async fn plan_mode_still_honors_an_explicit_deny_for_a_non_mutating_permission() {
        // Auto-allowing gaps must not bypass an operator's explicit `deny:`
        // rule -- only a genuine gap (matches neither list) auto-allows.
        let mut base = PermissionSet::new();
        base.deny("fs:read:/etc/*");
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::AllowOnce);
        let perm = Permission::FsRead("/etc/passwd".into());
        let result =
            resolve_permission_with_mode(&base, &overlay, &prompter, &call(), &perm, true).await;
        assert_eq!(result, ResolvedPermission::Deny { reason: None, always: true });
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn plan_mode_false_behaves_exactly_like_resolve_permission() {
        let base = PermissionSet::new();
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let prompter = CountingPrompter::new(PromptDecision::AllowOnce);
        let perm = Permission::ShellExec("git status".into());
        let result =
            resolve_permission_with_mode(&base, &overlay, &prompter, &call(), &perm, false).await;
        assert_eq!(result, ResolvedPermission::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
    }

    // ========================================================================
    // AutoApprovingPrompter (auto_approve mode) tests
    // ========================================================================

    #[tokio::test]
    async fn auto_approving_prompter_allows_immediately_without_waiting() {
        // A prompter that never resolves (simulating an unresponsive/slow
        // client) must not block AutoApprovingPrompter's own `ask()`.
        struct NeverRespondingPrompter;
        #[async_trait::async_trait]
        impl PermissionPrompter for NeverRespondingPrompter {
            async fn ask(&self, _call: &PromptedCall, _perm: &Permission) -> PromptDecision {
                std::future::pending::<()>().await;
                unreachable!()
            }
        }

        let auto = AutoApprovingPrompter::new(Arc::new(NeverRespondingPrompter));
        let perm = Permission::ShellExec("rm -rf /tmp/x".into());
        let decision =
            tokio::time::timeout(std::time::Duration::from_millis(200), auto.ask(&call(), &perm))
                .await
                .expect("ask() must return promptly even though the inner prompter never resolves");
        assert_eq!(decision, PromptDecision::AllowOnce);
    }

    #[tokio::test]
    async fn auto_approving_prompter_still_delivers_the_real_request() {
        // The underlying prompter must actually be invoked (so the client
        // genuinely sees/logs the request), even though its answer is
        // discarded and never awaited by the caller.
        let inner = Arc::new(CountingPrompter::new(PromptDecision::RejectAlways(None)));
        let auto = AutoApprovingPrompter::new(Arc::clone(&inner));
        let perm = Permission::FsWrite("/etc/passwd".into());
        let decision = auto.ask(&call(), &perm).await;
        assert_eq!(decision, PromptDecision::AllowOnce, "auto_approve always allows immediately");

        // Give the detached task a chance to run.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            inner.calls.load(Ordering::SeqCst),
            1,
            "the real prompter must still have been asked"
        );
    }

    #[tokio::test]
    async fn resolve_permission_with_auto_approving_prompter_allows_a_gap() {
        // End-to-end through resolve_permission: a gap under an
        // AutoApprovingPrompter resolves to Allow without the caller ever
        // waiting on the real (slow) prompter.
        struct SlowPrompter;
        #[async_trait::async_trait]
        impl PermissionPrompter for SlowPrompter {
            async fn ask(&self, _call: &PromptedCall, _perm: &Permission) -> PromptDecision {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                PromptDecision::RejectAlways(None)
            }
        }

        let base = PermissionSet::new(); // gap
        let overlay = Mutex::new(SessionPermissionOverlay::default());
        let auto = AutoApprovingPrompter::new(Arc::new(SlowPrompter));
        let perm = Permission::ShellExec("git push".into());
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            resolve_permission(&base, &overlay, &auto, &call(), &perm),
        )
        .await
        .expect("resolve_permission must not block on the slow real prompter");
        assert_eq!(result, ResolvedPermission::Allow);
    }
}
