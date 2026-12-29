//! Which client connections are attached to which session.

use super::*;
use drift_core::SavedOwner;

/// Identifies one physical ACP connection (one WebSocket socket, or the
/// single stdio connection for the process's lifetime), independent of the
/// `ConnectionTo<Client>` handle itself (which exposes no equality/identity
/// operation). Compared with [`Arc::ptr_eq`], mirroring
/// [`CancelToken::same_token`]'s pattern for the analogous "is this still
/// the same logical thing" check on [`CancelRegistry`].
///
/// Under the stdio transport there is exactly one connection for the whole
/// process, so its epoch is created once and never needs to be checked --
/// the process exits when it closes. Under the WebSocket transport
/// (`acp_ws`), a fresh epoch is created per accepted TCP connection so its
/// registry entries can be identified and removed when that connection
/// closes, without disturbing entries a newer connection may have since
/// inserted for the same session id (see [`AcpServer::remove_connections_for_epoch`]).
pub(crate) type ConnectionEpoch = Arc<ConnectionMeta>;

/// What is known about one connection beyond its identity as a registry key.
///
/// Carried inside the [`ConnectionEpoch`] so everything that already holds the
/// epoch can ask who the connection belongs to. `owner` is `None` for stdio
/// and for a WebSocket served without login; with login it is the
/// authenticated user whose session admitted the connection. Features that
/// must only ever act among one user's own connections (approval prompts, and
/// later per-user storage) key off this rather than re-deriving identity.
#[derive(Debug)]
pub(crate) struct ConnectionMeta {
    pub(super) owner: Option<String>,
    pub(super) peer: AtomicBool,
    /// The client asked to be told how much of a session it has been sent.
    pub(super) checkpoints: AtomicBool,
    pub(super) closed: AtomicBool,
    pub(super) trusted_local: bool,
    /// Set only for transports that support session-owned turns.
    pub(crate) revoked: Option<drift_core::agent_link::AuthorizationExpiry>,
    /// This connection's identity to the approval broker. One per connection,
    /// however many sessions it attaches to.
    pub(super) channel: drift_approval::ChannelId,
    /// The client is on this machine and has no login: it may give a session variables.
    local: AtomicBool,
    /// The program that started this process, on its standard input: whose the sessions are
    /// does not concern it.
    operator: bool,
    /// Tells this connection from every other, for what goes when it does.
    id: u64,
    /// Variables taken out of requests before they are read, by the number left in their place.
    held: std::sync::Mutex<HashMap<String, Vec<(String, String)>>>,
}

impl Default for ConnectionMeta {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ConnectionMeta {
    pub(crate) fn new(owner: Option<String>) -> Self {
        Self {
            owner,
            peer: AtomicBool::new(false),
            checkpoints: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            trusted_local: false,
            revoked: None,
            channel: drift_approval::ChannelId::fresh(),
            local: AtomicBool::new(false),
            operator: false,
            held: Default::default(),
            id: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
        }
    }

    // Only the Zulip bridge mints a trusted-local connection.
    #[cfg(feature = "zulip")]
    pub(crate) fn new_trusted_local() -> Self {
        Self { trusted_local: true, ..Self::new(None) }
    }

    /// The connection of the process's own standard input.
    pub(crate) fn stdio() -> Self {
        Self { local: AtomicBool::new(true), operator: true, ..Self::new(None) }
    }

    pub(crate) fn mark_local(&self) {
        self.local.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn is_local(&self) -> bool {
        self.local.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Takes the variables out of a request and leaves a number there, so that nothing that
    /// reads the request after this, and may log it, sees them. Kept only for a local client.
    pub(crate) fn hold_env(&self, line: String) -> String {
        if !line.contains(crate::acp_attach::ENV_META_KEY) {
            return line;
        }
        let Ok(mut request) = serde_json::from_str::<serde_json::Value>(&line) else {
            return line;
        };
        let Some(given) = request
            .get_mut("params")
            .and_then(|p| p.get_mut("_meta"))
            .and_then(|m| m.get_mut(crate::acp_attach::ENV_META_KEY))
        else {
            return line;
        };
        let mut held = self.held.lock().unwrap_or_else(|p| p.into_inner());
        let number = held.len().to_string();
        let env = std::mem::replace(given, number.clone().into());
        if self.is_local() {
            held.insert(number, variables(&env));
        }
        request.to_string()
    }

    pub(super) fn held_env(&self, number: &str) -> Option<Vec<(String, String)>> {
        self.held.lock().unwrap_or_else(|p| p.into_inner()).get(number).cloned()
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn is_trusted_local(&self) -> bool {
        self.trusted_local
    }

    pub(crate) fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    pub(super) fn mark_peer(&self) {
        self.peer.store(true, Ordering::SeqCst);
    }
    pub(super) fn is_peer(&self) -> bool {
        self.peer.load(Ordering::SeqCst)
    }

    pub(crate) fn channel(&self) -> drift_approval::ChannelId {
        self.channel
    }
}

/// Registry of live ACP connections keyed by session id, so a background
/// task started from outside the request-handler scope (`schedule_wakeup`'s
/// deferred re-prompt, `web_crawl`/`delegate`'s background completion
/// notices) can still push session updates -- and, if the turn errors, an
/// error notification -- to every client currently attached to that session,
/// not just whichever one happened to prompt it most recently.
///
/// One session id can map to *more than one* connection: under the
/// WebSocket transport, several clients can independently attach to the
/// same session id -- by `session/prompt`ing it themselves, or by
/// `session/load`/`session/resume`ing it purely to observe another
/// connection's turns (there is no per-connection session affinity -- see
/// `ServerState`'s own doc) -- and all of them should receive a background
/// task's live notifications, not just the last one to prompt. All three
/// request handlers (`handle_prompt_request`, `handle_load_session`,
/// `handle_resume_session`) register their connection here for exactly
/// this reason: an attach-only client that never sends its own
/// `session/prompt` must still see another connection's live turns, not
/// just the one-time history replay `session/load` performs at attach time.
/// See [`ConnectionRegistry::fanout`] for the "send to everyone" access
/// pattern and [`ConnectionRegistry::pick_one`] for the "I need exactly one
/// connection to bind a request/response round-trip to" pattern (used by
/// the permission prompter and client-tool invoker, where "ask all clients"
/// has no sensible meaning for a single decision).
///
/// Each entry is paired with the [`ConnectionEpoch`] of the connection that
/// inserted it. Under stdio, entries are intentionally never removed: an ACP
/// session has no explicit "disconnected" signal short of the whole process
/// exiting, and a stale entry is harmless there — sending on a closed
/// connection is a no-op failure the wakeup task already treats as "give up
/// silently". Under WebSocket, where the process stays alive across many
/// connections, `acp_ws` removes a connection's entries via
/// [`AcpServer::remove_connections_for_epoch`] once that connection closes,
/// so a long-lived process doesn't accumulate one zombie `ConnectionTo`
/// handle per session ever prompted.
/// One session id's live connections: every `(epoch, connection)` pair
/// currently attached to it, oldest first.
pub(super) struct ConnectionEntry {
    pub(super) epoch: ConnectionEpoch,
    pub(super) connection: ConnectionTo<Client>,
    // An attach-only observer receives notifications, never client tool calls.
    pub(super) interactive: bool,
}

pub(super) type ConnectionEntries = Vec<ConnectionEntry>;

type Launchers = std::collections::BTreeMap<u64, chrono::DateTime<chrono::Utc>>;

/// What of a session's work ends.
#[derive(Clone, Copy)]
pub(super) enum Ending {
    All,
    Before(chrono::DateTime<chrono::Utc>),
}

impl Ending {
    pub(super) fn covers(self, started_at: chrono::DateTime<chrono::Utc>) -> bool {
        match self {
            Self::All => true,
            Self::Before(next) => started_at < next,
        }
    }
}

/// The variables of a request that can be set on a process.
fn variables(given: &serde_json::Value) -> Vec<(String, String)> {
    given
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| !name.is_empty() && !name.contains(['=', '\0']))
        .filter_map(|(name, value)| {
            let value = value.as_str().filter(|v| !v.contains('\0'))?;
            Some((name.clone(), value.to_string()))
        })
        .collect()
}

/// Who may see the saved sessions.
pub(crate) struct OwnerPolicy {
    pub(crate) sessions: SessionManager,
    pub(crate) config: Arc<crate::config::DriftConfig>,
}

impl OwnerPolicy {
    /// Whether `user` may use a session that was saved without an owner: with web users, only
    /// the host owners, and whom the programs of this machine act for.
    fn may_use_unowned(&self, user: Option<&str>) -> bool {
        let web = &self.config.web;
        !web.auth_users_configured()
            || web.is_host_owner(user)
            || web.local_owner().as_deref() == user
    }
}

/// What became of what a connection brought to a session.
pub(super) enum Registered {
    Yes,
    /// The connection had gone already; whether another has the session open.
    Gone {
        open_elsewhere: bool,
    },
}

#[derive(Clone, Default)]
pub struct ConnectionRegistry {
    /// Absent where sessions have no owners to check, as in tests.
    pub(super) policy: Option<Arc<OwnerPolicy>>,
    pub(super) inner: Arc<Mutex<HashMap<String, ConnectionEntries>>>,
    pub(super) shared: Arc<std::sync::Mutex<HashMap<String, Option<String>>>>,
    pub(crate) prompts: crate::prompt_queue::PromptQueues,
    /// The connections that a session ends with, by [`ConnectionMeta::id`], and when each opened
    /// it: it ends when the last of them does. One with none left is ending. A session that is
    /// not here outlives its connections.
    launchers: Arc<std::sync::Mutex<HashMap<String, Launchers>>>,
    /// Who may answer an approval prompt for each session. Kept beside the
    /// connection list because both change at the same moments: a connection
    /// attaching to a session, and a connection closing.
    pub(super) approvals: crate::acp_permission::ApprovalBrokerHandle,
}

impl ConnectionRegistry {
    /// Process-local, default-deny policy for peer connections.
    pub(super) fn shared_with(&self, id: &str, epoch: &ConnectionEpoch) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .is_some_and(|owner| owner.as_deref() == epoch.owner())
    }

    fn launchers(&self) -> std::sync::MutexGuard<'_, HashMap<String, Launchers>> {
        self.launchers.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A registry that keeps sessions to their owners.
    pub(crate) fn with_policy(policy: OwnerPolicy) -> Self {
        Self { policy: Some(Arc::new(policy)), ..Default::default() }
    }

    /// Gives the session what a connection brought: its variables, and if `ends`, that the
    /// session ends with it, unless it was open elsewhere before. Nothing of a connection that
    /// has gone is taken: what cleans up after it may have run already.
    pub(super) async fn register(
        &self,
        session_id: &str,
        epoch: &ConnectionEpoch,
        ends: bool,
        give: impl FnOnce(),
    ) -> Registered {
        // Held throughout: a connection is marked as gone under this lock.
        let map = self.inner.lock().await;
        let open_elsewhere = map
            .get(session_id)
            .is_some_and(|entries| entries.iter().any(|entry| !Arc::ptr_eq(&entry.epoch, epoch)));
        let mut launchers = self.launchers();
        if epoch.closed.load(Ordering::SeqCst) {
            return Registered::Gone {
                open_elsewhere: open_elsewhere || launchers.contains_key(session_id),
            };
        }
        give();
        if ends && (!open_elsewhere || launchers.contains_key(session_id)) {
            let of_session = launchers.entry(session_id.to_string()).or_default();
            of_session.entry(epoch.id()).or_insert_with(chrono::Utc::now);
        }
        Registered::Yes
    }

    /// Forgets a connection that has gone, and says what of the sessions it launched ends with it:
    /// everything, or what was started before the next launcher came. That one may be here before
    /// it is noticed that this one has gone.
    fn take_ending(&self, epoch: &ConnectionEpoch) -> Vec<(String, Ending)> {
        let mut launchers = self.launchers();
        let left = launchers.iter_mut().filter_map(|(session_id, of_session)| {
            of_session.remove(&epoch.id())?;
            let next = of_session.values().min().copied();
            Some((session_id.clone(), next.map_or(Ending::All, Ending::Before)))
        });
        left.collect()
    }

    pub(super) fn has_launcher(&self, session_id: &str) -> bool {
        self.launchers().get(session_id).is_some_and(|of_session| !of_session.is_empty())
    }

    pub(crate) fn permits(&self, id: &str, epoch: &ConnectionEpoch) -> bool {
        if epoch.is_trusted_local() {
            return true;
        }
        !self.known_foreign(id, epoch) && (!epoch.is_peer() || self.shared_with(id, epoch))
    }

    pub(super) async fn enter_peer_mode(&self, epoch: &ConnectionEpoch) {
        let mut map = self.inner.lock().await;
        if epoch.is_peer() {
            return;
        }
        epoch.mark_peer();
        self.approvals.detach(epoch.channel());
        map.retain(|_, entries| {
            entries.retain(|entry| !Arc::ptr_eq(&entry.epoch, epoch));
            !entries.is_empty()
        });
    }

    pub(crate) async fn share_session(&self, id: &str, owner: Option<&str>, allow: bool) -> usize {
        let mut map = self.inner.lock().await;
        let mut shared = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        if allow {
            shared.insert(id.to_string(), owner.map(str::to_string));
            return 0;
        }
        shared.remove(id);
        let Some(entries) = map.get_mut(id) else { return 0 };
        let mut revoked = 0;
        entries.retain(|entry| {
            if entry.epoch.is_peer() {
                self.approvals.detach_session(id, entry.epoch.channel());
                if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
                    SESSION_REVOKED_METHOD,
                    serde_json::json!({"sessionId":id}),
                ) {
                    let _ = entry.connection.send_notification(notification);
                }
                revoked += 1;
                false
            } else {
                true
            }
        });
        if entries.is_empty() {
            map.remove(id);
        }
        revoked
    }

    pub(crate) fn shared_sessions(&self, owner: Option<&str>) -> Vec<String> {
        let mut ids: Vec<_> = self
            .shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(_, principal)| principal.as_deref() == owner)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }

    pub(crate) fn may_share(&self, id: &str, owner: Option<&str>) -> bool {
        match self.approvals.owner_of(id) {
            Some(principal) => principal.as_deref() == owner,
            None => owner.is_none(),
        }
    }

    /// Records `connection` as attached to `session_id`, tagged with
    /// `epoch`. Idempotent per `(session_id, epoch)` pair: re-inserting for
    /// a connection that's already recorded for this session (e.g. a
    /// second `session/prompt` over the same WebSocket connection) replaces
    /// its existing entry rather than accumulating a duplicate, since the
    /// `ConnectionTo` handle itself may differ in identity even though it's
    /// the same logical connection.
    pub(crate) async fn insert(
        &self,
        session_id: String,
        epoch: ConnectionEpoch,
        connection: ConnectionTo<Client>,
    ) -> bool {
        let mut map = self.inner.lock().await;
        if !self.permits(&session_id, &epoch) {
            return false;
        }
        // A queued request may outlive the sender. Never re-register a
        // connection whose transport has already been removed.
        if epoch.closed.load(Ordering::SeqCst) {
            return self.approvals.claim(&session_id, &epoch.owner().map(str::to_string));
        }
        if epoch.is_peer() {
            self.approvals.claim(&session_id, &epoch.owner().map(str::to_string));
        } else {
            self.approvals.attach(
                &session_id,
                epoch.channel(),
                epoch.owner().map(str::to_string),
                Arc::new(crate::acp_permission::AcpChannel::new(connection.clone())),
            );
        }
        let entries = map.entry(session_id).or_default();
        entries.retain(|entry| !Arc::ptr_eq(&entry.epoch, &epoch));
        let interactive = !epoch.is_peer();
        entries.push(ConnectionEntry { epoch, connection, interactive });
        true
    }

    /// Attach as a live observer, without claiming ownership or asking this
    /// client to answer already-pending approvals. An existing registration
    /// remains unchanged. Prompting later uses the regular insert path.
    pub(crate) async fn attach_observer(
        &self,
        session_id: &str,
        epoch: &ConnectionEpoch,
        connection: ConnectionTo<Client>,
    ) -> Option<usize> {
        let mut map = self.inner.lock().await;
        if !self.shared_with(session_id, epoch) || !self.can_observe(session_id, epoch) {
            return None;
        }
        let entries = map.entry(session_id.to_string()).or_default();
        if !entries.iter().any(|entry| Arc::ptr_eq(&entry.epoch, epoch)) {
            entries.push(ConnectionEntry { epoch: epoch.clone(), connection, interactive: false });
        }
        Some(entries.len())
    }

    pub(crate) async fn detach_session(
        &self,
        session_id: &str,
        epoch: &ConnectionEpoch,
    ) -> (bool, usize) {
        let mut map = self.inner.lock().await;
        self.approvals.detach_session(session_id, epoch.channel());
        let Some(entries) = map.get_mut(session_id) else { return (false, 0) };
        let before = entries.len();
        entries.retain(|entry| !Arc::ptr_eq(&entry.epoch, epoch));
        let count = entries.len();
        if count == 0 {
            map.remove(session_id);
        }
        (before != count, count)
    }

    pub(crate) async fn connection_count(&self, session_id: &str) -> usize {
        self.inner.lock().await.get(session_id).map_or(0, Vec::len)
    }

    /// Tells the clients of `session_id` that asked for it where the history stands as a turn
    /// starts (only the client `prompter` identifies, which sent the prompt) or ends (`None`:
    /// all of them). A client told of both has been sent everything up to `cursor`; one told
    /// only of the end has missed something and can ask for it.
    pub(crate) async fn checkpoint(
        &self,
        session_id: &str,
        prompter: Option<&ConnectionEpoch>,
        cursor: drift_core::HistoryCursor,
    ) {
        let turn = if prompter.is_some() { "started" } else { "ended" };
        let map = self.inner.lock().await;
        for entry in map.get(session_id).into_iter().flatten() {
            if !entry.epoch.checkpoints.load(Ordering::SeqCst)
                || prompter.is_some_and(|only| !Arc::ptr_eq(only, &entry.epoch))
            {
                continue;
            }
            if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
                crate::session_history::SESSION_CHECKPOINT_METHOD,
                serde_json::json!({ "sessionId": session_id, "turn": turn, "cursor": cursor }),
            ) {
                let _ = entry.connection.send_notification(notification);
            }
        }
    }

    /// Whether the connection `epoch` identifies is registered for `session_id`: it loaded,
    /// resumed, prompted or attached to the session, and has not detached or closed since.
    pub(crate) async fn is_attached(&self, session_id: &str, epoch: &ConnectionEpoch) -> bool {
        self.inner
            .lock()
            .await
            .get(session_id)
            .is_some_and(|entries| entries.iter().any(|entry| Arc::ptr_eq(&entry.epoch, epoch)))
    }

    pub(crate) async fn remove_session(&self, session_id: &str) {
        self.launchers().remove(session_id);
        if let Some(entries) = self.inner.lock().await.remove(session_id) {
            for entry in entries.iter().filter(|entry| entry.epoch.is_peer()) {
                if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
                    SESSION_REVOKED_METHOD,
                    serde_json::json!({"sessionId":session_id,"reason":"closed"}),
                ) {
                    let _ = entry.connection.send_notification(notification);
                }
            }
        }
    }

    /// An explicitly attached observer must be the authenticated owner.
    /// An unclaimed in-memory session is accessible only in the anonymous
    /// local transport case. Do not claim it on behalf of an observer.
    pub(super) fn can_observe(&self, session_id: &str, epoch: &ConnectionEpoch) -> bool {
        let principal = epoch.owner().map(str::to_string);
        match self.approvals.owner_of(session_id) {
            Some(owner) => owner == principal,
            None => self.shared_with(session_id, epoch),
        }
    }

    pub(super) fn known_foreign(&self, session_id: &str, epoch: &ConnectionEpoch) -> bool {
        self.foreign(session_id, epoch, |policy| policy.sessions.saved_owner(session_id))
    }

    /// [`Self::permits`] for a session whose saved owner is at hand, as in a listing.
    pub(crate) fn permits_listed(
        &self,
        id: &str,
        owner: Option<&str>,
        epoch: &ConnectionEpoch,
    ) -> bool {
        if epoch.is_trusted_local() {
            return true;
        }
        let saved =
            |_: &OwnerPolicy| owner.map_or(SavedOwner::Nobody, |o| SavedOwner::User(o.to_string()));
        !self.foreign(id, epoch, saved) && (!epoch.is_peer() || self.shared_with(id, epoch))
    }

    fn foreign(
        &self,
        session_id: &str,
        epoch: &ConnectionEpoch,
        saved: impl FnOnce(&OwnerPolicy) -> SavedOwner,
    ) -> bool {
        if epoch.is_trusted_local() {
            return false;
        }
        let user = epoch.owner();
        let by_owner = match self.approvals.owner_of(session_id) {
            Some(Some(owner)) => user != Some(owner.as_str()),
            // No web user holds it in memory: what was saved decides, if it names one.
            // Without web users there is nobody to keep a session from.
            claimed => match self
                .policy
                .as_deref()
                .filter(|p| !epoch.operator && p.config.web.auth_users_configured())
                .map_or(SavedOwner::Unsaved, saved)
            {
                SavedOwner::User(owner) => user != Some(owner.as_str()),
                _ if claimed.is_some() => user.is_some(),
                SavedOwner::Nobody => {
                    self.policy.as_ref().is_some_and(|p| !p.may_use_unowned(user))
                }
                SavedOwner::Unsaved => false,
            },
        };
        by_owner
            || self
                .shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_id)
                .is_some_and(|owner| owner.as_deref() != user)
    }

    /// The broker that routes approval prompts for this registry's sessions.
    pub(crate) fn approvals(&self) -> &crate::acp_permission::ApprovalBrokerHandle {
        &self.approvals
    }

    /// Makes `epoch`'s user the owner of `session_id`, unless it already has
    /// one. Called when a session is created, so its creator owns it from the
    /// first instant rather than whoever happens to attach first.
    pub(crate) fn claim(&self, session_id: &str, epoch: &ConnectionEpoch) -> bool {
        self.approvals.claim(session_id, &epoch.owner().map(str::to_string))
    }

    /// True when some connection that may answer for `session_id` is attached.
    /// What a background turn (a wakeup, a finished delegation) asks before
    /// building an interactive prompter: with nobody to ask there is no point
    /// in one, and the turn must fall back to its no-client behaviour.
    pub(crate) fn has_approver(&self, session_id: &str) -> bool {
        self.approvals.has_eligible(session_id)
    }

    /// Returns every connection currently attached to `session_id`, oldest
    /// first. Empty when no client has ever prompted this session, or every
    /// connection that once did has since closed. Use this for anything
    /// that should reach *every* attached client -- background-task
    /// completion notices, wakeup results -- not just one of them.
    pub(crate) async fn fanout(&self, session_id: &str) -> Vec<ConnectionTo<Client>> {
        let map = self.inner.lock().await;
        map.get(session_id)
            .map(|entries| entries.iter().map(|entry| entry.connection.clone()).collect())
            .unwrap_or_default()
    }

    /// Returns one connection currently attached to `session_id`, if any
    /// (the oldest still-open one, for determinism), for a caller that
    /// needs to bind a single request/response round-trip to exactly one
    /// client -- the permission prompter and client-tool invoker, where
    /// "ask every attached client" has no sensible meaning for a decision
    /// that must resolve to one answer. `None` when no client is attached.
    pub(crate) async fn pick_one(&self, session_id: &str) -> Option<ConnectionTo<Client>> {
        let map = self.inner.lock().await;
        map.get(session_id)
            .and_then(|entries| entries.iter().find(|entry| entry.interactive))
            .map(|entry| entry.connection.clone())
    }

    /// Removes every entry tagged with `epoch`, across every session,
    /// dropping a session's own list entirely once it becomes empty.
    /// Called by `acp_ws` when a WebSocket connection closes, so a
    /// long-lived process doesn't accumulate one zombie `ConnectionTo`
    /// handle per session ever prompted over that connection.
    pub(crate) async fn remove_epoch(&self, epoch: &ConnectionEpoch) {
        // First, so no approval is sent to a connection that is already gone.
        let mut map = self.inner.lock().await;
        epoch.closed.store(true, Ordering::SeqCst);
        self.approvals.detach(epoch.channel());
        let mut removed = 0usize;
        map.retain(|_, entries| {
            let before = entries.len();
            entries.retain(|entry| !Arc::ptr_eq(&entry.epoch, epoch));
            removed += before - entries.len();
            !entries.is_empty()
        });
        if removed > 0 {
            debug!(
                "Removed {removed} connection registry entr{} for a closed connection",
                if removed == 1 { "y" } else { "ies" },
            );
        }
    }
}

/// Sends `update` to every connection currently attached to `session_id`
/// (via [`ConnectionRegistry::fanout`]), not just whichever single
/// connection happens to be handling the request that produced it. Used
/// throughout `handle_prompt_request` for the turn's own live output
/// (slash-command replies, hook denials, streamed text, tool-call
/// announcements, the final response) so a session with more than one
/// attached client -- e.g. a `session/load`-only observer watching a turn
/// another connection is driving -- sees the same live activity every
/// attached client sees, not just the one connection that issued this
/// particular `session/prompt`. Best-effort per connection: one failed
/// send is logged and does not stop the others from receiving it.
pub(crate) async fn broadcast_session_update(
    state: &ServerState,
    session_id: &str,
    update: SessionUpdate,
) {
    let acp_session_id = SessionId::new(session_id.to_string());
    for connection in state.connections.fanout(session_id).await {
        let notification = SessionNotification::new(acp_session_id.clone(), update.clone());
        if let Err(e) = connection.send_notification(notification) {
            warn!("Failed to broadcast a session/update for session {}: {}", session_id, e);
        }
    }
}

impl AcpServer {
    /// Removes every [`ConnectionRegistry`] entry tagged with `epoch`. Thin
    /// wrapper over [`ConnectionRegistry::remove_epoch`] kept as an
    /// `AcpServer` method since `acp_ws` calls it alongside other
    /// `AcpServer::` functions.
    pub(crate) async fn remove_connections_for_epoch(state: &ServerState, epoch: &ConnectionEpoch) {
        state.connections.remove_epoch(epoch).await;
        state.session_manager.drop_env_given_by(epoch.id());
        for (session_id, ending) in state.connections.take_ending(epoch) {
            let session_id = DriftSessionId(session_id);
            match ending {
                Ending::All => Self::end_launched_session(state, &session_id).await,
                Ending::Before(_) => Self::stop_session_work(state, &session_id, ending).await,
            }
        }
    }
}
