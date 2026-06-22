//! ACP-agnostic permission-prompt seam for the ask-permission flow.
//!
//! `drift-tools` defines the prompter trait and the pure resolution logic so it
//! is unit-testable with a mock and carries no ACP dependency. The concrete
//! ACP-backed prompter lives in the `drift` binary crate.

use crate::Permission;
use drift_core::permissions::{Decision, PermissionSet};
use std::collections::HashSet;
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

/// Per-session, in-memory record of `*Always` decisions. Holds exact resolved
/// permission strings only; never persisted.
#[derive(Debug, Default)]
pub struct SessionPermissionOverlay {
    pub granted: HashSet<String>,
    pub denied: HashSet<String>,
}

/// Final per-permission resolution after consulting the overlay, the base
/// policy, and (for gaps) the prompter. `Deny` carries the user's optional
/// reason when one was supplied interactively.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedPermission {
    Allow,
    Deny(Option<String>),
}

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
    let key = perm.to_pattern_string();
    {
        let guard = overlay.lock().await;
        if guard.denied.contains(&key) {
            return ResolvedPermission::Deny(None);
        }
        if guard.granted.contains(&key) {
            return ResolvedPermission::Allow;
        }
    }

    match base.classify(perm) {
        Decision::Allow => ResolvedPermission::Allow,
        Decision::Deny => ResolvedPermission::Deny(None),
        Decision::Ask => match prompter.ask(call, perm).await {
            PromptDecision::AllowOnce => ResolvedPermission::Allow,
            PromptDecision::AllowAlways => {
                overlay.lock().await.granted.insert(key);
                ResolvedPermission::Allow
            }
            PromptDecision::RejectOnce(reason) => ResolvedPermission::Deny(reason),
            PromptDecision::RejectAlways(reason) => {
                overlay.lock().await.denied.insert(key);
                ResolvedPermission::Deny(reason)
            }
            PromptDecision::Cancelled => ResolvedPermission::Deny(None),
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
            ResolvedPermission::Deny(None)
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
            ResolvedPermission::Deny(None)
        );
        // Cached deny: not re-asked.
        assert_eq!(
            resolve_permission(&base, &overlay, &reject, &call(), &perm).await,
            ResolvedPermission::Deny(None)
        );
        assert_eq!(reject.calls.load(Ordering::SeqCst), 1);

        // Cancelled denies (fail safe).
        let cancel = CountingPrompter::new(PromptDecision::Cancelled);
        let perm2 = Permission::FsRead("/z".into());
        assert_eq!(
            resolve_permission(&base, &overlay, &cancel, &call(), &perm2).await,
            ResolvedPermission::Deny(None)
        );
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
            ResolvedPermission::Deny(Some("use the other file".into()))
        );
    }
}
