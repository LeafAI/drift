//! The in-process [`AgentLink`]: the agent runs in this very process.
//!
//! This is what a plain `drift acp --listen` has always done, behind the seam
//! the multi-user server will plug a remote implementation into. Nothing about
//! the conversation changes; only who decides how a connection is wired.

use std::sync::Arc;

use agent_client_protocol::{ConnectTo, Lines};
use async_trait::async_trait;
use drift_core::agent_link::{AgentLink, LineSink, LineStream, LinkConnection, LinkError};

use crate::acp_server::{AcpServer, ConnectionEpoch, ConnectionMeta, ServerState};

/// Serves connections with the agent in [`ServerState`].
#[derive(Clone)]
pub(crate) struct InProcessLink {
    state: ServerState,
}

impl InProcessLink {
    pub(crate) fn new(state: ServerState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl AgentLink for InProcessLink {
    async fn open(&self, owner: Option<&str>) -> Result<Box<dyn LinkConnection>, LinkError> {
        // A fresh epoch per connection lets the registry entries this connection
        // creates be told apart from another connection's for the same session,
        // so closing removes exactly its own. It also carries the owner, which is
        // what the approval broker filters on.
        let epoch: ConnectionEpoch = Arc::new(ConnectionMeta::new(owner.map(str::to_string)));
        Ok(Box::new(InProcessConnection { state: self.state.clone(), epoch }))
    }
}

struct InProcessConnection {
    state: ServerState,
    epoch: ConnectionEpoch,
}

#[async_trait]
impl LinkConnection for InProcessConnection {
    fn mark_local(&mut self) {
        self.epoch.mark_local();
    }

    fn bind_lifetime(&mut self, revoked: drift_core::agent_link::AuthorizationExpiry) {
        Arc::get_mut(&mut self.epoch).expect("epoch is unique before run").revoked = Some(revoked);
    }

    async fn run(&mut self, outgoing: LineSink, incoming: LineStream) -> Result<(), LinkError> {
        AcpServer::agent_component(self.state.clone(), self.epoch.clone())
            .connect_to(Lines::new(outgoing, without_variables(incoming, self.epoch.clone())))
            .await
            .map_err(LinkError::Protocol)
    }

    async fn close(self: Box<Self>) {
        // Remove the dead transport even when a session-owned turn is still running.
        AcpServer::remove_connections_for_epoch(&self.state, &self.epoch).await;
    }
}

/// Variables are taken out of a request before the protocol library sees it: what that cannot
/// read it logs, request and all.
fn without_variables(incoming: LineStream, epoch: ConnectionEpoch) -> LineStream {
    use futures::StreamExt;
    Box::pin(incoming.map(move |line| line.map(|line| epoch.hold_env(line))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use drift_core::agent_link::AgentLink;
    use std::time::Duration;

    /// A client that talks ACP through the link, over in-memory line channels.
    struct Client {
        to_agent: tokio::sync::mpsc::UnboundedSender<String>,
        from_agent: tokio::sync::mpsc::UnboundedReceiver<String>,
        /// Every frame `call` read on the way to its reply (notifications included).
        seen: Vec<serde_json::Value>,
    }

    impl Client {
        async fn call(
            &mut self,
            id: i64,
            method: &str,
            params: serde_json::Value,
        ) -> serde_json::Value {
            let line = serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
            self.to_agent.send(line.to_string()).unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let line = self.from_agent.recv().await.expect("agent closed the link");
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if v["id"] == serde_json::json!(id) && v.get("method").is_none() {
                        return v;
                    }
                    self.seen.push(v);
                }
            })
            .await
            .expect("timed out waiting for the reply")
        }
    }

    fn wire() -> (LineSink, LineStream, Client) {
        let (to_agent, agent_in) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (agent_out, from_agent) = tokio::sync::mpsc::unbounded_channel::<String>();
        let sink = futures::sink::unfold(agent_out, |tx, line: String| async move {
            tx.send(line).map_err(|_| std::io::Error::other("client gone"))?;
            Ok::<_, std::io::Error>(tx)
        });
        let stream = tokio_stream_from(agent_in);
        (Box::pin(sink), Box::pin(stream), Client { to_agent, from_agent, seen: Vec::new() })
    }

    fn tokio_stream_from(
        mut rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> impl futures::Stream<Item = std::io::Result<String>> {
        futures::stream::poll_fn(move |cx| rx.poll_recv(cx).map(|o| o.map(Ok)))
    }

    #[tokio::test]
    async fn the_in_process_link_serves_a_real_acp_conversation() {
        let state = crate::acp_server::tests_support::state();
        let link = InProcessLink::new(state);
        let mut conn = link.open(None).await.unwrap();
        let (sink, stream, mut client) = wire();
        let run = tokio::spawn(async move {
            let r = conn.run(sink, stream).await;
            (r, conn)
        });
        let init = client
            .call(1, "initialize", serde_json::json!({"protocolVersion":1,"clientCapabilities":{}}))
            .await;
        assert!(init["result"]["agentCapabilities"].is_object(), "got {init}");
        let new =
            client.call(2, "session/new", serde_json::json!({"cwd":"/tmp","mcpServers":[]})).await;
        assert!(new["result"]["sessionId"].is_string(), "got {new}");

        drop(client); // the client goes away: run() ends
        let (result, conn) =
            tokio::time::timeout(Duration::from_secs(10), run).await.unwrap().unwrap();
        result.unwrap();
        conn.close().await;
    }

    /// Sends one prompt through a real ACP conversation and returns every frame seen until the reply.
    async fn prompt_and_collect(
        state: crate::acp_server::ServerState,
        cwd: &std::path::Path,
        text: &str,
    ) -> Vec<serde_json::Value> {
        let link = InProcessLink::new(state);
        let mut conn = link.open(None).await.unwrap();
        let (sink, stream, mut client) = wire();
        let run = tokio::spawn(async move {
            let _ = conn.run(sink, stream).await;
            conn
        });
        client
            .call(1, "initialize", serde_json::json!({"protocolVersion":1,"clientCapabilities":{}}))
            .await;
        let new = client
            .call(
                2,
                "session/new",
                serde_json::json!({"cwd": cwd.to_str().unwrap(), "mcpServers":[]}),
            )
            .await;
        let sid = new["result"]["sessionId"].as_str().unwrap().to_string();
        let reply = client
            .call(
                3,
                "session/prompt",
                serde_json::json!({"sessionId":sid,"prompt":[{"type":"text","text":text}]}),
            )
            .await;
        let mut frames = std::mem::take(&mut client.seen);
        frames.push(reply);
        while let Ok(line) = client.from_agent.try_recv() {
            frames.push(serde_json::from_str(&line).unwrap());
        }
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
        frames
    }

    /// The real ACP method, not the helper behind it: `session/set_mode` to a forbidden mode must
    /// come back as an ERROR (a client that got `result` would believe the mode changed), the
    /// mode must stay as it was, and a permitted mode must still succeed.
    #[tokio::test]
    async fn session_set_mode_to_a_forbidden_mode_is_an_error_response_and_changes_nothing() {
        let mut state = crate::acp_server::tests_support::state();
        let mut config = (*state.config).clone();
        config.worker_policy = Some(std::sync::Arc::new(
            drift_core::WorkerPolicy::from_yaml("permitted_modes: [enforce, plan]\n").unwrap(),
        ));
        state.config = std::sync::Arc::new(config);
        let link = InProcessLink::new(state.clone());
        let mut conn = link.open(None).await.unwrap();
        let (sink, stream, mut client) = wire();
        let run = tokio::spawn(async move {
            let _ = conn.run(sink, stream).await;
            conn
        });
        client
            .call(1, "initialize", serde_json::json!({"protocolVersion":1,"clientCapabilities":{}}))
            .await;
        let new =
            client.call(2, "session/new", serde_json::json!({"cwd":"/tmp","mcpServers":[]})).await;
        let sid = new["result"]["sessionId"].as_str().unwrap().to_string();
        let before = state.permissions.effective_mode(&sid).await;

        for forbidden in ["bypass", "auto_approve"] {
            let r = client
                .call(
                    10,
                    "session/set_mode",
                    serde_json::json!({"sessionId": sid, "modeId": forbidden}),
                )
                .await;
            assert!(r.get("result").is_none(), "{forbidden} must not report success: {r}");
            assert_eq!(r["error"]["code"], -32602, "{r}");
            assert!(r["error"]["message"].as_str().unwrap().contains("not permitted"), "{r}");
            assert_eq!(
                state.permissions.effective_mode(&sid).await,
                before,
                "{forbidden} changed the mode"
            );
        }
        let ok = client
            .call(11, "session/set_mode", serde_json::json!({"sessionId": sid, "modeId": "plan"}))
            .await;
        assert!(ok.get("error").is_none(), "a permitted mode succeeds: {ok}");
        assert_eq!(
            state.permissions.effective_mode(&sid).await,
            crate::config::PermissionMode::Plan
        );

        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(10), run).await;
    }

    #[tokio::test]
    async fn the_shell_escape_runs_normally_without_a_policy() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::acp_server::tests_support::state();
        prompt_and_collect(state, dir.path(), "!echo escaped > ran.txt").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            dir.path().join("ran.txt").exists(),
            "the control: `!` works when nothing forbids it"
        );
    }

    #[tokio::test]
    async fn the_shell_escape_is_refused_when_the_policy_disables_it_and_nothing_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::acp_server::tests_support::state();
        let mut config = (*state.config).clone();
        config.worker_policy = Some(std::sync::Arc::new(
            drift_core::WorkerPolicy::from_yaml("disable_shell_escape: true\n").unwrap(),
        ));
        state.config = std::sync::Arc::new(config);
        let frames = prompt_and_collect(state, dir.path(), "!echo escaped > ran.txt").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!dir.path().join("ran.txt").exists(), "the command must not have run");
        let text = serde_json::to_string(&frames).unwrap();
        assert!(text.contains("shell escape is disabled"), "the user is told why: {text}");
        let reply =
            frames.iter().find(|f| f["id"] == serde_json::json!(3)).expect("the prompt reply");
        assert_eq!(reply["result"]["stopReason"], "end_turn", "and the prompt ends cleanly");
    }

    #[tokio::test]
    async fn closing_removes_the_connections_own_registry_entries_and_its_approval_channel() {
        let state = crate::acp_server::tests_support::state();
        let link = InProcessLink::new(state.clone());
        let mut conn = link.open(Some("alice")).await.unwrap();
        let (sink, stream, mut client) = wire();
        let run = tokio::spawn(async move {
            let _ = conn.run(sink, stream).await;
            conn
        });
        client
            .call(1, "initialize", serde_json::json!({"protocolVersion":1,"clientCapabilities":{}}))
            .await;
        let new =
            client.call(2, "session/new", serde_json::json!({"cwd":"/tmp","mcpServers":[]})).await;
        let sid = new["result"]["sessionId"].as_str().unwrap().to_string();
        client
            .call(
                3,
                "session/prompt",
                serde_json::json!({"sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}),
            )
            .await;
        assert!(
            state.connections.has_approver(&sid),
            "alice's connection is attached to her session"
        );
        assert!(state.connections.pick_one(&sid).await.is_some());

        drop(client);
        let conn = tokio::time::timeout(Duration::from_secs(10), run).await.unwrap().unwrap();
        // run() ending is not enough: only close() releases the registry entries.
        assert!(
            state.connections.pick_one(&sid).await.is_some(),
            "still registered before close()"
        );
        conn.close().await;
        assert!(state.connections.pick_one(&sid).await.is_none(), "close() removed the connection");
        assert!(!state.connections.has_approver(&sid), "and detached its approval channel");
    }

    /// A connection being served on its own task. `finish` waits for `run` to
    /// end (the client must be dropped first) and then closes it, as the
    /// transport does.
    struct Served {
        run: tokio::task::JoinHandle<Box<dyn LinkConnection>>,
    }

    impl Served {
        async fn finish(self) {
            let conn = tokio::time::timeout(Duration::from_secs(10), self.run)
                .await
                .expect("run() did not end after the client left")
                .unwrap();
            conn.close().await;
        }
    }

    async fn attach(link: &InProcessLink, owner: &str) -> (Served, Client) {
        let mut conn = link.open(Some(owner)).await.unwrap();
        let (sink, stream, client) = wire();
        let run = tokio::spawn(async move {
            let _ = conn.run(sink, stream).await;
            conn
        });
        (Served { run }, client)
    }

    #[tokio::test]
    async fn two_connections_close_independently() {
        let state = crate::acp_server::tests_support::state();
        let link = InProcessLink::new(state.clone());
        let (a_served, mut a) = attach(&link, "alice").await;
        let (b_served, mut b) = attach(&link, "bob").await;
        let init = serde_json::json!({"protocolVersion":1,"clientCapabilities":{}});
        let new = serde_json::json!({"cwd":"/tmp","mcpServers":[]});
        a.call(1, "initialize", init.clone()).await;
        b.call(1, "initialize", init).await;
        let sid_a = a.call(2, "session/new", new.clone()).await["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        let sid_b = b.call(2, "session/new", new).await["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        for (c, sid) in [(&mut a, &sid_a), (&mut b, &sid_b)] {
            let prompt = serde_json::json!({"sessionId":sid,"prompt":[{"type":"text","text":"x"}]});
            c.call(3, "session/prompt", prompt).await;
        }
        assert!(state.connections.pick_one(&sid_a).await.is_some());
        assert!(state.connections.pick_one(&sid_b).await.is_some());

        drop(a);
        a_served.finish().await;
        assert!(state.connections.pick_one(&sid_a).await.is_none(), "alice's connection is gone");
        assert!(state.connections.pick_one(&sid_b).await.is_some(), "bob's is untouched");

        drop(b);
        b_served.finish().await;
        assert!(state.connections.pick_one(&sid_b).await.is_none());
    }
}
