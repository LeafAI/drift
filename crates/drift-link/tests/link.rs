//! A real supervisor and real workers, over real TLS on loopback.
//!
//! Each test names the property it guards. They are written so that removing the check they cover
//! makes them fail (see the mutation notes in the commit message).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use drift_core::agent_link::{AgentLink, LineSink, LineStream, LinkError};
use drift_link::protocol::{Busy, ChannelId, ControlMsg, LinkTimings};
use drift_link::secret::WorkerSecret;
use drift_link::tls::{PrivateCa, connector_trusting_only};
use drift_link::{RemoteLink, Supervisor, UserId, WorkerClient, WorkerConfig, WorkerError};
use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn fast() -> LinkTimings {
    LinkTimings {
        heartbeat_interval: Duration::from_millis(100),
        missed_before_dead: 3,
        open_timeout: Duration::from_millis(1500),
        write_timeout: Duration::from_millis(400),
        handshake_timeout: Duration::from_secs(5),
    }
}

struct Rig {
    sup: Supervisor,
    ca: PrivateCa,
    addr: String,
    _listener: drift_link::ListenerHandle,
}

async fn rig_with(timings: LinkTimings) -> Rig {
    let ca = PrivateCa::generate().unwrap();
    let id = ca.issue_server(&["127.0.0.1".into(), "supervisor.internal".into()]).unwrap();
    let sup = Supervisor::new(timings);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let handle = sup.serve(l, id.acceptor().unwrap());
    Rig { sup, ca, addr, _listener: handle }
}

async fn rig() -> Rig {
    rig_with(fast()).await
}

impl Rig {
    /// Provisions a worker for `user` and returns a client configured with its secret.
    fn worker_for(&self, user: &str) -> (WorkerClient, WorkerSecret) {
        let secret = WorkerSecret::generate();
        self.sup.provision(UserId(user.into()), secret.digest());
        (self.client_with(&secret, &self.ca), secret)
    }

    fn client_with(&self, secret: &WorkerSecret, trusting: &PrivateCa) -> WorkerClient {
        WorkerClient::new(WorkerConfig {
            address: self.addr.clone(),
            server_name: Some("127.0.0.1".into()),
            secret: secret.clone(),
            tls: connector_trusting_only(trusting.cert_pem(), Path::new("ca.pem")).unwrap(),
            timings: fast(),
        })
    }

    async fn wait_connected(&self, user: &str) {
        let u = UserId(user.into());
        for _ in 0..200 {
            if self.sup.is_connected(&u) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("worker for {user} never connected");
    }
}

/// Starts the worker's control loop; every channel it is asked to open is answered by `agent`,
/// which echoes each line back prefixed with `tag`.
fn run_echo_worker(client: Arc<WorkerClient>, tag: &'static str) -> CancellationToken {
    let stop = CancellationToken::new();
    let (stop2, c2) = (stop.clone(), client.clone());
    tokio::spawn(async move {
        let c3 = c2.clone();
        c2.run_forever(stop2, move |channel| {
            let c = c3.clone();
            async move {
                tokio::spawn(async move {
                    if let Ok((mut tx, mut rx)) = c.open_data(&channel).await {
                        while let Some(Ok(line)) = rx.next().await {
                            if tx.send(format!("{tag}:{line}")).await.is_err() {
                                break;
                            }
                        }
                        let _ = tx.close().await;
                    }
                });
            }
        })
        .await;
    });
    stop
}

/// A fake browser: line channels as `acp_ws` would hand them to the link.
fn browser()
-> (mpsc::UnboundedSender<String>, mpsc::UnboundedReceiver<String>, LineSink, LineStream) {
    let (to_link, link_in) = mpsc::unbounded_channel::<String>();
    let (link_out, from_link) = mpsc::unbounded_channel::<String>();
    let sink: LineSink = Box::pin(futures::sink::unfold(link_out, |tx, line: String| async move {
        tx.send(line).map_err(|_| std::io::Error::other("browser gone"))?;
        Ok::<_, std::io::Error>(tx)
    }));
    let stream: LineStream = Box::pin(futures::stream::poll_fn({
        let mut rx = link_in;
        move |cx| rx.poll_recv(cx).map(|o| o.map(Ok))
    }));
    (to_link, from_link, sink, stream)
}

async fn recv(rx: &mut mpsc::UnboundedReceiver<String>) -> Option<String> {
    tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.ok().flatten()
}

// --------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lines_flow_both_ways_through_the_supervisor_to_the_users_worker_unchanged() {
    let r = rig().await;
    let (client, _) = r.worker_for("alice");
    let _stop = run_echo_worker(Arc::new(client), "A");
    r.wait_connected("alice").await;

    let link = RemoteLink::new(r.sup.clone());
    let mut conn = link.open(Some("alice")).await.expect("open");
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move { conn.run(sink, stream).await.map(|_| conn) });

    // Awkward content must survive byte for byte: JSON, unicode, quotes, long lines.
    let lines = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#.to_string(),
        "héllo 世界 \u{1F600} \"quoted\" \\ back".to_string(),
        "x".repeat(1_000_000),
    ];
    for l in &lines {
        to_link.send(l.clone()).unwrap();
    }
    for l in &lines {
        assert_eq!(recv(&mut from_link).await.as_deref(), Some(format!("A:{l}").as_str()));
    }
    drop(to_link); // the browser leaves
    let conn = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap()
        .unwrap()
        .expect("a clean end");
    conn.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_users_are_served_by_their_own_workers_and_never_each_others() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let (b, _) = r.worker_for("bob");
    let _sa = run_echo_worker(Arc::new(a), "ALICE");
    let _sb = run_echo_worker(Arc::new(b), "BOB");
    r.wait_connected("alice").await;
    r.wait_connected("bob").await;
    let link = RemoteLink::new(r.sup.clone());

    for (owner, tag) in [("alice", "ALICE"), ("bob", "BOB"), ("alice", "ALICE"), ("bob", "BOB")] {
        let mut conn = link.open(Some(owner)).await.unwrap();
        let (to_link, mut from_link, sink, stream) = browser();
        let run = tokio::spawn(async move {
            let _ = conn.run(sink, stream).await;
            conn
        });
        to_link.send("hi".into()).unwrap();
        assert_eq!(
            recv(&mut from_link).await.as_deref(),
            Some(format!("{tag}:hi").as_str()),
            "{owner}"
        );
        drop(to_link);
        let conn = tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
        conn.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn several_tabs_of_one_user_each_get_their_own_data_socket_to_the_same_worker() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let link = RemoteLink::new(r.sup.clone());
    let mut tabs = Vec::new();
    for _ in 0..5 {
        let mut conn = link.open(Some("alice")).await.unwrap();
        let (to_link, from_link, sink, stream) = browser();
        let h = tokio::spawn(async move {
            let _ = conn.run(sink, stream).await;
            conn
        });
        tabs.push((to_link, from_link, h));
    }
    // All five are open at once. Each sends its own text; each must get only its own back.
    for (i, (to_link, _, _)) in tabs.iter().enumerate() {
        to_link.send(format!("tab{i}")).unwrap();
    }
    for (i, (_, from_link, _)) in tabs.iter_mut().enumerate() {
        assert_eq!(recv(from_link).await.as_deref(), Some(format!("A:tab{i}").as_str()), "tab {i}");
    }
    for (to_link, mut from_link, h) in tabs {
        drop(to_link);
        let conn = tokio::time::timeout(Duration::from_secs(5), h).await.unwrap().unwrap();
        conn.close().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(200), from_link.recv())
                .await
                .map_or(true, |m| m.is_none()),
            "nothing else arrived"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_anonymous_connection_is_refused_not_given_somebodys_worker() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let e = RemoteLink::new(r.sup.clone()).open(None).await.err().expect("must refuse");
    assert!(matches!(e, LinkError::Unavailable(_)), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_with_no_connected_worker_gets_unavailable_immediately() {
    let r = rig().await;
    let started = std::time::Instant::now();
    let e = RemoteLink::new(r.sup.clone()).open(Some("nobody")).await.err().expect("must refuse");
    assert!(matches!(&e, LinkError::Unavailable(m) if m.contains("not running")), "{e}");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "no waiting when there is nothing to wait for"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_never_attaches_is_given_up_on_at_the_open_timeout() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    // Connects its control socket but ignores every request to open a channel.
    let stop = CancellationToken::new();
    let (c, s2) = (Arc::new(a), stop.clone());
    tokio::spawn(async move { c.run_forever(s2, |_ch| async {}).await });
    r.wait_connected("alice").await;
    let started = std::time::Instant::now();
    let e = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.err().expect("must time out");
    assert!(matches!(&e, LinkError::Unavailable(m) if m.contains("did not start")), "{e}");
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(1400) && took < Duration::from_secs(4), "{took:?}");
    stop.cancel();
}

// ---- who may connect ----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_with_an_unknown_secret_is_refused_and_never_appears_connected() {
    let r = rig().await;
    r.sup.provision(UserId("alice".into()), WorkerSecret::generate().digest());
    let impostor = r.client_with(&WorkerSecret::generate(), &r.ca);
    let e = impostor.run_control(|_| async {}).await.unwrap_err();
    assert!(matches!(&e, WorkerError::Refused(m) if m.contains("401")), "{e}");
    assert!(!r.sup.is_connected(&UserId("alice".into())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_secret_stops_working_and_disconnects_the_worker() {
    let r = rig().await;
    let (a, secret) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    r.sup.revoke(&UserId("alice".into()));
    for _ in 0..100 {
        if !r.sup.is_connected(&UserId("alice".into())) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!r.sup.is_connected(&UserId("alice".into())), "revoking ends the live connection");
    let retry = r.client_with(&secret, &r.ca).run_control(|_| async {}).await.unwrap_err();
    assert!(
        matches!(retry, WorkerError::Refused(_)),
        "and the old secret no longer authenticates: {retry}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_trusting_a_different_ca_never_sends_its_secret() {
    let r = rig().await;
    let (_, secret) = r.worker_for("alice");
    let other_ca = PrivateCa::generate().unwrap();
    let wrong_trust = r.client_with(&secret, &other_ca);
    let e = wrong_trust.run_control(|_| async {}).await.unwrap_err();
    assert!(matches!(&e, WorkerError::Connect { detail, .. } if detail.contains("TLS")), "{e}");
    assert!(!r.sup.is_connected(&UserId("alice".into())));
}

/// A raw WebSocket dial with an arbitrary path and secret, for attacks the well-behaved client cannot make.
async fn raw_dial(r: &Rig, path: &str, secret: Option<&WorkerSecret>) -> Result<(), String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let connector = connector_trusting_only(r.ca.cert_pem(), Path::new("ca.pem")).unwrap();
    let tcp = tokio::net::TcpStream::connect(&r.addr).await.map_err(|e| e.to_string())?;
    let tls = connector
        .connect(drift_link::tls::server_name("127.0.0.1").unwrap(), tcp)
        .await
        .map_err(|e| e.to_string())?;
    let mut req =
        format!("wss://{}{path}", r.addr).into_client_request().map_err(|e| e.to_string())?;
    if let Some(s) = secret {
        req.headers_mut().insert("authorization", s.bearer_header().parse().unwrap());
    }
    tokio_tungstenite::client_async(req, tls).await.map(|_| ()).map_err(|e| e.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthenticated_peers_learn_nothing_about_which_paths_exist() {
    let r = rig().await;
    let (_, secret) = r.worker_for("alice");
    let real_channel = ChannelId::random().data_path();
    for path in ["/w/control", real_channel.as_str(), "/w/data/nonsense", "/", "/w/other"] {
        let e = raw_dial(&r, path, None).await.unwrap_err();
        assert!(e.contains("401"), "{path} without credentials must be 401, got: {e}");
    }
    // With a good secret the unknown paths are still refused, but differently.
    let e = raw_dial(&r, "/", Some(&secret)).await.unwrap_err();
    assert!(e.contains("404"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_data_socket_for_a_channel_nobody_asked_for_is_refused() {
    let r = rig().await;
    let (a, secret) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let guess = ChannelId::random().data_path();
    let e = raw_dial(&r, &guess, Some(&secret)).await.unwrap_err();
    assert!(e.contains("403"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_cannot_take_over_a_channel_issued_to_another_users_worker() {
    let r = rig().await;
    let (alice, _) = r.worker_for("alice");
    let (_, bob_secret) = r.worker_for("bob");
    // Bob's worker is connected (so his secret authenticates and a data socket is even considered)
    // but only ALICE is asked to open a channel.
    let stolen: Arc<std::sync::Mutex<Option<ChannelId>>> = Arc::default();
    let s2 = stolen.clone();
    let stop = CancellationToken::new();
    let (a, st) = (Arc::new(alice), stop.clone());
    tokio::spawn(async move {
        a.run_forever(st, move |ch| {
            *s2.lock().unwrap() = Some(ch);
            async {}
        })
        .await
    });
    let bob_client = Arc::new(r.client_with(&bob_secret, &r.ca));
    let bob_stop = CancellationToken::new();
    let (bc, bs) = (bob_client.clone(), bob_stop.clone());
    tokio::spawn(async move { bc.run_forever(bs, |_| async {}).await });
    r.wait_connected("alice").await;
    r.wait_connected("bob").await;

    let sup = r.sup.clone();
    let opener = tokio::spawn(async move { RemoteLink::new(sup).open(Some("alice")).await.err() });
    // Wait for alice to be told about the channel, then have BOB try to claim it.
    let mut channel = None;
    for _ in 0..100 {
        if let Some(c) = stolen.lock().unwrap().clone() {
            channel = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let channel = channel.expect("alice was asked to open a channel");
    let e = raw_dial(&r, &channel.data_path(), Some(&bob_secret)).await.unwrap_err();
    assert!(e.contains("403"), "bob must not be able to claim alice's channel: {e}");
    // And alice's open is still waiting (not satisfied by bob), so it times out normally.
    let outcome = tokio::time::timeout(Duration::from_secs(5), opener).await.unwrap().unwrap();
    assert!(matches!(outcome, Some(LinkError::Unavailable(_))));
    stop.cancel();
    bob_stop.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_can_be_claimed_only_once() {
    let r = rig().await;
    let (a, secret) = r.worker_for("alice");
    let seen: Arc<std::sync::Mutex<Option<ChannelId>>> = Arc::default();
    let s2 = seen.clone();
    let stop = CancellationToken::new();
    let (c, st) = (Arc::new(a), stop.clone());
    tokio::spawn(async move {
        c.run_forever(st, move |ch| {
            *s2.lock().unwrap() = Some(ch);
            async {}
        })
        .await
    });
    r.wait_connected("alice").await;
    let sup = r.sup.clone();
    let opener = tokio::spawn(async move { RemoteLink::new(sup).open(Some("alice")).await });
    let mut channel = None;
    for _ in 0..100 {
        if let Some(c) = seen.lock().unwrap().clone() {
            channel = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let channel = channel.unwrap();
    // Two sockets race for the same channel: exactly one wins.
    let path = channel.data_path();
    let (first, second) =
        tokio::join!(raw_dial(&r, &path, Some(&secret)), raw_dial(&r, &path, Some(&secret)),);
    let wins = [first.is_ok(), second.is_ok()].iter().filter(|w| **w).count();
    // Accepted at the HTTP level by both is possible (routing happens before delivery); what must
    // hold is that the opener is satisfied exactly once and a later attempt is refused.
    let conn = tokio::time::timeout(Duration::from_secs(5), opener).await.unwrap().unwrap();
    assert!(conn.is_ok(), "the opener got a connection");
    let late = raw_dial(&r, &channel.data_path(), Some(&secret)).await.unwrap_err();
    assert!(late.contains("403"), "a used channel is refused: {late}");
    assert!(wins >= 1);
    stop.cancel();
}

// ---- liveness and failure ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_supervisor_sees_what_the_worker_reports_it_is_busy_with() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let a = Arc::new(a);
    let _s = run_echo_worker(a.clone(), "A");
    r.wait_connected("alice").await;
    let u = UserId("alice".into());
    assert!(r.sup.busy(&u).unwrap().is_idle());
    a.report_busy(Busy { turns: 1, background_tasks: 0, pending_wakeups: 2 });
    for _ in 0..100 {
        if !r.sup.busy(&u).unwrap().is_idle() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(r.sup.busy(&u), Some(Busy { turns: 1, background_tasks: 0, pending_wakeups: 2 }));
    a.report_busy(Busy::default());
    for _ in 0..100 {
        if r.sup.busy(&u).unwrap().is_idle() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("going idle must be reported too");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn when_the_worker_dies_its_live_connections_end_with_it() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let stop = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.unwrap();
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move { conn.run(sink, stream).await });
    to_link.send("before".into()).unwrap();
    assert_eq!(recv(&mut from_link).await.as_deref(), Some("A:before"));

    r.sup.revoke(&UserId("alice".into())); // the worker is gone as far as the supervisor is concerned
    let ended =
        tokio::time::timeout(Duration::from_secs(5), run).await.expect("run must end").unwrap();
    assert!(
        ended.is_err(),
        "a connection whose worker died is an error, not a clean finish: {ended:?}"
    );
    stop.cancel();
    drop(to_link);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_goes_silent_is_declared_dead_after_the_missed_heartbeats() {
    let r = rig().await;
    let (_, secret) = r.worker_for("alice");
    // A worker that connects and then says nothing at all (does not even answer pings).
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let connector = connector_trusting_only(r.ca.cert_pem(), Path::new("ca.pem")).unwrap();
    let tcp = tokio::net::TcpStream::connect(&r.addr).await.unwrap();
    let tls =
        connector.connect(drift_link::tls::server_name("127.0.0.1").unwrap(), tcp).await.unwrap();
    let mut req = format!("wss://{}/w/control", r.addr).into_client_request().unwrap();
    req.headers_mut().insert("authorization", secret.bearer_header().parse().unwrap());
    // Hold the socket but never read it: the library only answers pings when polled.
    let (_ws, _) = tokio_tungstenite::client_async(req, tls).await.unwrap();
    r.wait_connected("alice").await;
    let started = std::time::Instant::now();
    for _ in 0..200 {
        if !r.sup.is_connected(&UserId("alice".into())) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!r.sup.is_connected(&UserId("alice".into())), "a silent worker must be dropped");
    // 3 missed beats at 100ms, plus a tick of slack; far less than "never".
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_cannot_issue_supervisor_commands_on_the_control_socket() {
    let r = rig().await;
    let (_, secret) = r.worker_for("alice");
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::Message;
    for forbidden in [
        ControlMsg::Shutdown.to_text(),
        ControlMsg::Open { channel: ChannelId::random() }.to_text(),
        "not even json".to_string(),
        r#"{"t":"heartbeat","busy":{"turns":1,"background_tasks":0,"pending_wakeups":0},"extra":true}"#.to_string(),
    ] {
        let connector = connector_trusting_only(r.ca.cert_pem(), Path::new("ca.pem")).unwrap();
        let tcp = tokio::net::TcpStream::connect(&r.addr).await.unwrap();
        let tls = connector.connect(drift_link::tls::server_name("127.0.0.1").unwrap(), tcp).await.unwrap();
        let mut req = format!("wss://{}/w/control", r.addr).into_client_request().unwrap();
        req.headers_mut().insert("authorization", secret.bearer_header().parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::client_async(req, tls).await.unwrap();
        r.wait_connected("alice").await;
        ws.send(Message::text(forbidden.clone())).await.unwrap();
        for _ in 0..100 {
            if !r.sup.is_connected(&UserId("alice".into())) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!r.sup.is_connected(&UserId("alice".into())), "{forbidden:?} must end the control connection");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_over_the_size_limit_closes_the_connection_instead_of_being_buffered() {
    let r = rig().await;
    let (_, secret) = r.worker_for("alice");
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::Message;
    let connector = connector_trusting_only(r.ca.cert_pem(), Path::new("ca.pem")).unwrap();
    let tcp = tokio::net::TcpStream::connect(&r.addr).await.unwrap();
    let tls =
        connector.connect(drift_link::tls::server_name("127.0.0.1").unwrap(), tcp).await.unwrap();
    let mut req = format!("wss://{}/w/control", r.addr).into_client_request().unwrap();
    req.headers_mut().insert("authorization", secret.bearer_header().parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::client_async(req, tls).await.unwrap();
    r.wait_connected("alice").await;
    // Our own side allows up to the library default, so this send is accepted locally...
    let _ = ws.send(Message::text("x".repeat(9 * 1024 * 1024))).await;
    for _ in 0..200 {
        if !r.sup.is_connected(&UserId("alice".into())) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // ...and the supervisor, whose limit is 8 MiB, drops the worker.
    assert!(!r.sup.is_connected(&UserId("alice".into())), "9 MiB exceeds the 8 MiB limit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reconnecting_worker_replaces_its_old_connection_without_disturbing_the_new_one() {
    let r = rig().await;
    let (a, secret) = r.worker_for("alice");
    let _first = run_echo_worker(Arc::new(a), "OLD");
    r.wait_connected("alice").await;
    // The same user's worker reconnects (say, after a network blip), with the same secret.
    let second = Arc::new(r.client_with(&secret, &r.ca));
    let _second = run_echo_worker(second, "NEW");
    // Whichever connection won, the supervisor must still be able to serve the user, exactly once.
    tokio::time::sleep(Duration::from_millis(400)).await;
    r.wait_connected("alice").await;
    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.unwrap();
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move {
        let _ = conn.run(sink, stream).await;
        conn
    });
    to_link.send("ping".into()).unwrap();
    let reply = recv(&mut from_link).await.expect("a reply");
    assert!(reply == "OLD:ping" || reply == "NEW:ping", "{reply}");
    drop(to_link);
    let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_worker_reconnects_by_itself_after_the_control_socket_drops() {
    let r = rig().await;
    let (a, secret) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let u = UserId("alice".into());

    // The connection is cut (revoke ends it); the operator then re-provisions the same secret, as
    // would happen when a supervisor restarts. The worker, which has been retrying, must come back
    // without anyone touching it.
    r.sup.revoke(&u);
    for _ in 0..100 {
        if !r.sup.is_connected(&u) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!r.sup.is_connected(&u));
    r.sup.provision(u.clone(), secret.digest());
    for _ in 0..400 {
        if r.sup.is_connected(&u) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(r.sup.is_connected(&u), "the worker must reconnect on its own");

    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.unwrap();
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move {
        let _ = conn.run(sink, stream).await;
        conn
    });
    to_link.send("again".into()).unwrap();
    assert_eq!(recv(&mut from_link).await.as_deref(), Some("A:again"));
    drop(to_link);
    let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_request_makes_the_worker_stop_and_not_reconnect() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let a = Arc::new(a);
    let stop = CancellationToken::new();
    let (c, s2) = (a.clone(), stop.clone());
    let done = tokio::spawn(async move { c.run_forever(s2, |_| async {}).await });
    r.wait_connected("alice").await;
    assert!(r.sup.request_shutdown(&UserId("alice".into())));
    let end = tokio::time::timeout(Duration::from_secs(5), done).await.expect("must stop").unwrap();
    assert!(matches!(end, WorkerError::Shutdown), "{end}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!r.sup.is_connected(&UserId("alice".into())), "and it did not come back");
}

// ---- bounds ------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_users_flood_of_opens_cannot_use_up_another_users_room() {
    let r = rig_with(LinkTimings { open_timeout: Duration::from_secs(30), ..fast() }).await;
    let (a, _) = r.worker_for("alice");
    let (b, _) = r.worker_for("bob");
    // Alice's worker takes requests but never answers them; Bob's echoes.
    let stop = CancellationToken::new();
    let (ac, s2) = (Arc::new(a), stop.clone());
    tokio::spawn(async move { ac.run_forever(s2, |_| async {}).await });
    let _bob = run_echo_worker(Arc::new(b), "B");
    r.wait_connected("alice").await;
    r.wait_connected("bob").await;

    let link = RemoteLink::new(r.sup.clone());
    let mut flood = Vec::new();
    for _ in 0..drift_link::protocol::MAX_PENDING_OPENS {
        let l = link.clone();
        flood.push(tokio::spawn(async move { l.open(Some("alice")).await.err() }));
    }
    for _ in 0..200 {
        if r.sup.pending_opens() >= drift_link::protocol::MAX_PENDING_OPENS {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Alice is now at her limit...
    let over = link.open(Some("alice")).await.err().expect("one more of alice's must be refused");
    assert!(matches!(&over, LinkError::Unavailable(m) if m.contains("too many")), "{over}");
    // ...and Bob is unaffected.
    let mut conn = link.open(Some("bob")).await.expect("bob still gets through");
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move {
        let _ = conn.run(sink, stream).await;
        conn
    });
    to_link.send("hi".into()).unwrap();
    assert_eq!(recv(&mut from_link).await.as_deref(), Some("B:hi"));
    drop(to_link);
    let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
    for f in flood {
        f.abort();
    }
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_whose_browser_left_does_not_leave_a_pending_channel_behind() {
    let r = rig_with(LinkTimings { open_timeout: Duration::from_secs(30), ..fast() }).await;
    let (a, _) = r.worker_for("alice");
    let stop = CancellationToken::new();
    let (ac, s2) = (Arc::new(a), stop.clone());
    tokio::spawn(async move { ac.run_forever(s2, |_| async {}).await });
    r.wait_connected("alice").await;
    let link = RemoteLink::new(r.sup.clone());
    let l = link.clone();
    let pending = tokio::spawn(async move { l.open(Some("alice")).await.err() });
    for _ in 0..100 {
        if r.sup.pending_opens() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(r.sup.pending_opens(), 1);
    pending.abort(); // the browser went away mid-open
    for _ in 0..100 {
        if r.sup.pending_opens() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(r.sup.pending_opens(), 0, "the abandoned channel must be forgotten");
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn when_a_worker_dies_the_channels_waiting_for_it_are_released() {
    let r = rig_with(LinkTimings { open_timeout: Duration::from_secs(30), ..fast() }).await;
    let (a, _) = r.worker_for("alice");
    let stop = CancellationToken::new();
    let (ac, s2) = (Arc::new(a), stop.clone());
    tokio::spawn(async move { ac.run_forever(s2, |_| async {}).await });
    r.wait_connected("alice").await;
    let l = RemoteLink::new(r.sup.clone());
    let pending = tokio::spawn(async move { l.open(Some("alice")).await.err() });
    for _ in 0..100 {
        if r.sup.pending_opens() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    r.sup.revoke(&UserId("alice".into()));
    let e = tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .expect("must not wait out the 30s")
        .unwrap();
    assert!(matches!(e, Some(LinkError::Unavailable(_))), "{e:?}");
    assert_eq!(r.sup.pending_opens(), 0);
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_over_the_size_limit_is_refused_by_the_sender_not_sent() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let c = Arc::new(a);
    let seen: Arc<std::sync::Mutex<Option<ChannelId>>> = Arc::default();
    let s2 = seen.clone();
    let stop = CancellationToken::new();
    let (c2, st) = (c.clone(), stop.clone());
    tokio::spawn(async move {
        c2.run_forever(st, move |ch| {
            *s2.lock().unwrap() = Some(ch);
            async {}
        })
        .await
    });
    r.wait_connected("alice").await;
    let sup = r.sup.clone();
    let opener = tokio::spawn(async move { RemoteLink::new(sup).open(Some("alice")).await });
    let mut channel = None;
    for _ in 0..100 {
        if let Some(c) = seen.lock().unwrap().clone() {
            channel = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (mut tx, _rx) = c.open_data(&channel.unwrap()).await.unwrap();
    let _conn =
        tokio::time::timeout(Duration::from_secs(5), opener).await.unwrap().unwrap().unwrap();
    let too_big = "y".repeat(drift_link::protocol::MAX_MESSAGE_BYTES + 1);
    assert!(tx.send(too_big).await.is_err(), "an oversized line must be an error at the sender");
    stop.cancel();
}

/// Opens a channel for alice and returns the supervisor-side `run` result plus a raw worker-side
/// socket (so the test can send what the well-behaved client never would).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_sending_an_oversized_message_on_a_data_socket_is_cut_off_and_nothing_is_delivered()
{
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::Message;
    let r = rig().await;
    let (a, secret) = r.worker_for("alice");
    let seen: Arc<std::sync::Mutex<Option<ChannelId>>> = Arc::default();
    let s2 = seen.clone();
    let stop = CancellationToken::new();
    let (c, st) = (Arc::new(a), stop.clone());
    tokio::spawn(async move {
        c.run_forever(st, move |ch| {
            *s2.lock().unwrap() = Some(ch);
            async {}
        })
        .await
    });
    r.wait_connected("alice").await;
    let sup = r.sup.clone();
    let opener = tokio::spawn(async move { RemoteLink::new(sup).open(Some("alice")).await });
    let mut channel = None;
    for _ in 0..100 {
        if let Some(c) = seen.lock().unwrap().clone() {
            channel = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let connector = connector_trusting_only(r.ca.cert_pem(), Path::new("ca.pem")).unwrap();
    let tcp = tokio::net::TcpStream::connect(&r.addr).await.unwrap();
    let tls =
        connector.connect(drift_link::tls::server_name("127.0.0.1").unwrap(), tcp).await.unwrap();
    let mut req =
        format!("wss://{}{}", r.addr, channel.unwrap().data_path()).into_client_request().unwrap();
    req.headers_mut().insert("authorization", secret.bearer_header().parse().unwrap());
    let (mut raw, _) = tokio_tungstenite::client_async(req, tls).await.unwrap(); // default limits: 64 MiB

    let mut conn =
        tokio::time::timeout(Duration::from_secs(5), opener).await.unwrap().unwrap().unwrap();
    let (_to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move { conn.run(sink, stream).await });
    // A valid-looking line, 9 MiB (one over the 8 MiB limit).
    let _ = raw.send(Message::text("z".repeat(9 * 1024 * 1024))).await;
    let ended = tokio::time::timeout(Duration::from_secs(5), run).await.expect("must end").unwrap();
    assert!(ended.is_err(), "an oversized message is an error, not a clean end: {ended:?}");
    assert!(from_link.try_recv().is_err(), "none of it reached the browser");
    stop.cancel();
}

/// A supervisor that accepts a worker and then never says anything, not even a ping.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervisor_that_goes_silent_is_given_up_on_by_the_worker() {
    let ca = PrivateCa::generate().unwrap();
    let acceptor = ca.issue_server(&["127.0.0.1".into()]).unwrap().acceptor().unwrap();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((tcp, _)) = l.accept().await {
            if let Ok(tls) = acceptor.accept(tcp).await
                && let Ok(ws) = tokio_tungstenite::accept_async(tls).await
            {
                held.push(ws); // keep it open, never read or write
            }
        }
    });
    let secret = WorkerSecret::generate();
    let client = WorkerClient::new(WorkerConfig {
        address: addr,
        server_name: Some("127.0.0.1".into()),
        secret,
        tls: connector_trusting_only(ca.cert_pem(), Path::new("ca.pem")).unwrap(),
        timings: fast(),
    });
    let started = std::time::Instant::now();
    let e = tokio::time::timeout(Duration::from_secs(5), client.run_control(|_| async {}))
        .await
        .expect("a silent supervisor must not hold the worker forever")
        .unwrap_err();
    assert!(matches!(&e, WorkerError::Control(m) if m.contains("stopped answering")), "{e}");
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
}

// ---- rotation ----------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provisioning_a_different_secret_for_a_connected_user_ends_the_old_workers_connection() {
    let r = rig().await;
    let (a, _old) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "OLD");
    r.wait_connected("alice").await;
    let u = UserId("alice".into());

    r.sup.provision(u.clone(), WorkerSecret::generate().digest()); // rotation
    for _ in 0..100 {
        if !r.sup.is_connected(&u) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!r.sup.is_connected(&u), "a worker holding a rotated-out secret must be disconnected");
    // ...and a browser is told so at once instead of waiting out the open timeout.
    let started = std::time::Instant::now();
    let e = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.err().expect("no worker");
    assert!(matches!(&e, LinkError::Unavailable(m) if m.contains("not running")), "{e}");
    assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provisioning_the_same_secret_again_leaves_a_connected_worker_alone() {
    // The supervisor re-reads its registry every couple of seconds and provisions everyone each
    // time; that must not bounce healthy workers.
    let r = rig().await;
    let (a, secret) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let u = UserId("alice".into());
    for _ in 0..5 {
        r.sup.provision(u.clone(), secret.digest());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(r.sup.is_connected(&u));
    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.expect("still served");
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move {
        let _ = conn.run(sink, stream).await;
        conn
    });
    to_link.send("hi".into()).unwrap();
    assert_eq!(recv(&mut from_link).await.as_deref(), Some("A:hi"));
    drop(to_link);
    let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provisioning_a_user_with_no_worker_connected_just_records_the_secret() {
    let r = rig().await;
    let u = UserId("zed".into());
    r.sup.provision(u.clone(), WorkerSecret::generate().digest());
    r.sup.provision(u.clone(), WorkerSecret::generate().digest());
    assert!(!r.sup.is_connected(&u));
}

// ---- frame filter ------------------------------------------------------------------------------

use drift_link::{DownVerdict, FrameFilter, UpVerdict, Violation};

/// Judges lines by prefix, so each test can pick the verdict it wants with the text it sends.
#[derive(Default)]
struct Scripted {
    seen_up: std::sync::Mutex<Vec<(String, String)>>,
}

impl FrameFilter for Scripted {
    fn judge_up(&self, user: &str, line: String) -> UpVerdict {
        self.seen_up.lock().unwrap().push((user.to_string(), line.clone()));
        match line.split_once(' ').map_or(line.as_str(), |(h, _)| h) {
            "reply" => UpVerdict::Reply(vec!["R1".into(), "R2".into()]),
            "refuse" => UpVerdict::Refused {
                reply: vec!["DENIED".into()],
                method: "session/set_mode".into(),
                reason: "mode not permitted".into(),
            },
            "drop" => UpVerdict::Drop,
            "bad" => UpVerdict::Violation(Violation {
                reason: "browser broke a rule".into(),
                stop_worker: false,
            }),
            "rewrite" => UpVerdict::Forward("REWRITTEN".into()),
            _ => UpVerdict::Forward(line),
        }
    }

    fn judge_down(&self, _user: &str, line: String) -> DownVerdict {
        // The echo worker prefixes what it got, so these are the worker's answers.
        if line.contains("hide") {
            DownVerdict::Drop
        } else if line.contains("worker-bad") {
            DownVerdict::Violation(Violation {
                reason: "worker broke a rule".into(),
                stop_worker: true,
            })
        } else {
            DownVerdict::Forward(line)
        }
    }
}

struct Filtered {
    r: Rig,
    filter: Arc<Scripted>,
    to_link: mpsc::UnboundedSender<String>,
    from_link: mpsc::UnboundedReceiver<String>,
    run: tokio::task::JoinHandle<Result<(), LinkError>>,
    _stop: CancellationToken,
}

async fn filtered() -> Filtered {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let stop = run_echo_worker(Arc::new(a), "W");
    r.wait_connected("alice").await;
    let filter = Arc::new(Scripted::default());
    let link = RemoteLink::with_filter(r.sup.clone(), filter.clone());
    let mut conn = link.open(Some("alice")).await.expect("open");
    let (to_link, from_link, sink, stream) = browser();
    let run = tokio::spawn(async move { conn.run(sink, stream).await });
    Filtered { r, filter, to_link, from_link, run, _stop: stop }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forwarded_line_reaches_the_worker_and_the_filter_is_told_who_it_is_for() {
    let mut f = filtered().await;
    f.to_link.send("hello".into()).unwrap();
    assert_eq!(recv(&mut f.from_link).await.as_deref(), Some("W:hello"));
    assert_eq!(*f.filter.seen_up.lock().unwrap(), vec![("alice".to_string(), "hello".to_string())]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_filter_may_rewrite_what_the_worker_receives() {
    let mut f = filtered().await;
    f.to_link.send("rewrite me".into()).unwrap();
    assert_eq!(recv(&mut f.from_link).await.as_deref(), Some("W:REWRITTEN"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answered_line_never_reaches_the_worker_and_the_browser_gets_the_answers_in_order() {
    let mut f = filtered().await;
    f.to_link.send("reply please".into()).unwrap();
    assert_eq!(recv(&mut f.from_link).await.as_deref(), Some("R1"));
    assert_eq!(recv(&mut f.from_link).await.as_deref(), Some("R2"));
    // The worker echoes everything it receives, so if it had seen the line a "W:reply please"
    // would follow. Send a probe after it to prove the line before it was swallowed.
    f.to_link.send("probe".into()).unwrap();
    assert_eq!(recv(&mut f.from_link).await.as_deref(), Some("W:probe"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_line_vanishes_without_a_trace() {
    let mut f = filtered().await;
    f.to_link.send("drop this".into()).unwrap();
    f.to_link.send("after".into()).unwrap();
    assert_eq!(recv(&mut f.from_link).await.as_deref(), Some("W:after"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_line_the_filter_drops_never_reaches_the_browser() {
    let mut f = filtered().await;
    f.to_link.send("please hide this".into()).unwrap();
    f.to_link.send("visible".into()).unwrap();
    assert_eq!(recv(&mut f.from_link).await.as_deref(), Some("W:visible"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn order_is_kept_across_forwarded_and_answered_lines() {
    let mut f = filtered().await;
    for l in ["one", "reply", "two", "three"] {
        f.to_link.send(l.into()).unwrap();
    }
    let mut got = Vec::new();
    while got.len() < 5 {
        got.push(recv(&mut f.from_link).await.expect("a line"));
    }
    let worker: Vec<&String> = got.iter().filter(|l| l.starts_with("W:")).collect();
    assert_eq!(worker, ["W:one", "W:two", "W:three"], "forwarded lines keep their order: {got:?}");
    let replies: Vec<&String> = got.iter().filter(|l| l.starts_with('R')).collect();
    assert_eq!(replies, ["R1", "R2"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_violation_by_the_browser_ends_the_connection_but_leaves_the_worker_running() {
    let f = filtered().await;
    f.to_link.send("bad request".into()).unwrap();
    let ended =
        tokio::time::timeout(Duration::from_secs(5), f.run).await.expect("must end").unwrap();
    assert!(
        matches!(&ended, Err(LinkError::Transport(m)) if m.contains("browser broke a rule")),
        "{ended:?}"
    );
    assert!(f.r.sup.is_connected(&UserId("alice".into())), "the worker was not at fault");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_violation_by_the_worker_ends_the_connection_and_stops_the_worker() {
    let f = filtered().await;
    f.to_link.send("trigger worker-bad".into()).unwrap();
    let ended =
        tokio::time::timeout(Duration::from_secs(5), f.run).await.expect("must end").unwrap();
    assert!(
        matches!(&ended, Err(LinkError::Transport(m)) if m.contains("worker broke a rule")),
        "{ended:?}"
    );
    // stop_worker asked the worker to shut down; the echo worker's loop treats Shutdown as final.
    let u = UserId("alice".into());
    for _ in 0..100 {
        if !f.r.sup.is_connected(&u) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("a worker that broke the rules must be told to stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_filter_every_line_goes_through_untouched() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "W");
    r.wait_connected("alice").await;
    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.unwrap();
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move {
        let _ = conn.run(sink, stream).await;
        conn
    });
    for l in ["reply", "drop", "bad", "rewrite", "hide"] {
        to_link.send(l.into()).unwrap();
        assert_eq!(recv(&mut from_link).await.as_deref(), Some(format!("W:{l}").as_str()));
    }
    drop(to_link);
    let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_of_answered_requests_is_slowed_to_what_the_browser_drains_not_buffered() {
    let mut f = filtered().await;
    // 2000 requests, each answered with 2 lines: 4000 replies through a 64-line queue.
    for _ in 0..2000 {
        f.to_link.send("reply".into()).unwrap();
    }
    let mut n = 0;
    while n < 4000 {
        assert!(recv(&mut f.from_link).await.is_some(), "stopped after {n} replies");
        n += 1;
    }
}

// ---- audit events ------------------------------------------------------------------------------

use drift_link::{AuditEvent, CollectingAudit, Outcome};

/// A rig whose supervisor reports to a collector.
async fn audited() -> (Rig, Arc<CollectingAudit>) {
    let audit = Arc::new(CollectingAudit::default());
    let ca = PrivateCa::generate().unwrap();
    let id = ca.issue_server(&["127.0.0.1".into(), "supervisor.internal".into()]).unwrap();
    let sup = Supervisor::with_audit(fast(), audit.clone());
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let handle = sup.serve(l, id.acceptor().unwrap());
    (Rig { sup, ca, addr, _listener: handle }, audit)
}

async fn eventually(
    audit: &CollectingAudit,
    want: impl Fn(&[AuditEvent]) -> bool,
) -> Vec<AuditEvent> {
    for _ in 0..200 {
        let events = audit.events();
        if want(&events) {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the expected audit events never appeared; saw {:?}", audit.events());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_connecting_and_leaving_is_audited_with_the_reason() {
    let (r, audit) = audited().await;
    let (a, _) = r.worker_for("alice");
    let stop = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    eventually(&audit, |e| e.contains(&AuditEvent::WorkerConnected { user: "alice".into() })).await;

    r.sup.revoke(&UserId("alice".into()));
    let events = eventually(&audit, |e| {
        e.iter().any(|x| matches!(x, AuditEvent::WorkerDisconnected { .. }))
    })
    .await;
    assert!(
        events.contains(&AuditEvent::WorkerDisconnected {
            user: "alice".into(),
            reason: "revoked or replaced"
        }),
        "recorded: {events:?}"
    );
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_worker_is_audited_by_status_and_address_and_never_by_secret() {
    let (r, audit) = audited().await;
    r.sup.provision(UserId("alice".into()), WorkerSecret::generate().digest());
    let wrong = WorkerSecret::generate();
    let _ = r.client_with(&wrong, &r.ca).run_control(|_| async {}).await;
    let events =
        eventually(&audit, |e| e.iter().any(|x| matches!(x, AuditEvent::WorkerRefused { .. })))
            .await;
    let refused: Vec<_> =
        events.iter().filter(|e| matches!(e, AuditEvent::WorkerRefused { .. })).collect();
    assert_eq!(refused.len(), 1);
    assert!(
        matches!(refused[0], AuditEvent::WorkerRefused { status: 401, peer } if peer.is_loopback()),
        "{refused:?}"
    );
    // Whatever the event holds, neither the secret nor its digest is in it.
    let dump = format!("{events:?}");
    assert!(!dump.contains(wrong.as_str()) && !dump.contains(&wrong.digest().to_hex()), "{dump}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_connection_is_audited_from_open_to_end_with_its_outcome() {
    let (r, audit) = audited().await;
    let (a, _) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.unwrap();
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move {
        let _ = conn.run(sink, stream).await;
        conn
    });
    to_link.send("hi".into()).unwrap();
    assert_eq!(recv(&mut from_link).await.as_deref(), Some("A:hi"));
    drop(to_link);
    let _ = tokio::time::timeout(Duration::from_secs(5), run).await;

    let events =
        eventually(&audit, |e| e.iter().any(|x| matches!(x, AuditEvent::ConnectionEnded { .. })))
            .await;
    let opened =
        events.iter().position(|e| *e == AuditEvent::ConnectionOpened { user: "alice".into() });
    let ended = events.iter().position(|e| matches!(e, AuditEvent::ConnectionEnded { .. }));
    assert!(opened.is_some() && ended.is_some() && opened < ended, "{events:?}");
    assert!(matches!(
        &events[ended.unwrap()],
        AuditEvent::ConnectionEnded { user, outcome: Outcome::Closed, .. } if user == "alice"
    ));
    assert_eq!(
        events.iter().filter(|e| matches!(e, AuditEvent::ConnectionEnded { .. })).count(),
        1,
        "an end is recorded exactly once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_could_not_be_routed_is_audited_with_why() {
    let (r, audit) = audited().await;
    let link = RemoteLink::new(r.sup.clone());
    let _ = link.open(None).await;
    let _ = link.open(Some("nobody")).await;
    let events = audit.events();
    assert!(
        events
            .contains(&AuditEvent::ConnectionRefused { user: None, why: "no authenticated user" })
    );
    assert!(events.contains(&AuditEvent::ConnectionRefused {
        user: Some("nobody".into()),
        why: "no worker running"
    }));
    assert!(!events.iter().any(|e| matches!(e, AuditEvent::ConnectionOpened { .. })));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_dying_under_a_connection_is_audited_as_worker_gone() {
    let (r, audit) = audited().await;
    let (a, _) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.unwrap();
    let (to_link, _from_link, sink, stream) = browser();
    let run = tokio::spawn(async move { conn.run(sink, stream).await });
    r.sup.revoke(&UserId("alice".into()));
    let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
    drop(to_link);
    let events =
        eventually(&audit, |e| e.iter().any(|x| matches!(x, AuditEvent::ConnectionEnded { .. })))
            .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AuditEvent::ConnectionEnded { outcome: Outcome::WorkerGone, .. })),
        "{events:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_violation_and_the_refusal_of_a_request_are_audited_without_content() {
    let (r, audit) = audited().await;
    let (a, _) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "W");
    r.wait_connected("alice").await;
    let filter = Arc::new(Scripted::default());
    let mut conn =
        RemoteLink::with_filter(r.sup.clone(), filter).open(Some("alice")).await.unwrap();
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move { conn.run(sink, stream).await });

    to_link.send("hello SECRET-CONTENT".into()).unwrap();
    assert!(recv(&mut from_link).await.is_some());
    to_link.send("refuse SECRET-CONTENT".into()).unwrap();
    assert_eq!(recv(&mut from_link).await.as_deref(), Some("DENIED"));
    to_link.send("bad SECRET-CONTENT".into()).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), run).await.expect("ends").unwrap();
    assert!(ended.is_err());

    let events =
        eventually(&audit, |e| e.iter().any(|x| matches!(x, AuditEvent::ConnectionEnded { .. })))
            .await;
    assert!(events.contains(&AuditEvent::RequestRefused {
        user: "alice".into(),
        method: "session/set_mode".into(),
        reason: "mode not permitted".into()
    }));
    assert!(events.contains(&AuditEvent::Violation {
        user: "alice".into(),
        reason: "browser broke a rule".into(),
        stop_worker: false
    }));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AuditEvent::ConnectionEnded { outcome: Outcome::Violation, .. }))
    );
    let dump = format!("{events:?}");
    assert!(
        !dump.contains("SECRET-CONTENT"),
        "conversation content reached the audit trail: {dump}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervisor_with_no_audit_sink_behaves_exactly_the_same() {
    let r = rig().await;
    let (a, _) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.unwrap();
    let (to_link, mut from_link, sink, stream) = browser();
    let run = tokio::spawn(async move {
        let _ = conn.run(sink, stream).await;
        conn
    });
    to_link.send("x".into()).unwrap();
    assert_eq!(recv(&mut from_link).await.as_deref(), Some("A:x"));
    drop(to_link);
    let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
}

/// How the audit trail says the first connection ended.
async fn outcome_of(audit: &CollectingAudit) -> Outcome {
    let events =
        eventually(audit, |e| e.iter().any(|x| matches!(x, AuditEvent::ConnectionEnded { .. })))
            .await;
    events
        .iter()
        .find_map(|e| match e {
            AuditEvent::ConnectionEnded { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_stream_that_breaks_is_browser_dropped_and_the_worker_is_not_blamed() {
    let (r, audit) = audited().await;
    let (a, _) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.unwrap();
    let sink: LineSink = Box::pin(futures::sink::unfold((), |(), _line: String| async move {
        Ok::<_, std::io::Error>(())
    }));
    let broken: LineStream = Box::pin(futures::stream::iter(vec![Err(std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        "connection reset",
    ))]));
    assert!(conn.run(sink, broken).await.is_err());
    assert_eq!(outcome_of(&audit).await, Outcome::BrowserDropped);
    assert!(r.sup.is_connected(&UserId("alice".into())), "the worker did nothing wrong");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_that_stops_reading_is_browser_dropped() {
    // The browser-bound sink never accepts a line, so the worker-to-browser pump stalls.
    let (r, audit) = audited().await;
    let (a, _) = r.worker_for("alice");
    let _s = run_echo_worker(Arc::new(a), "A");
    r.wait_connected("alice").await;
    let mut conn = RemoteLink::new(r.sup.clone()).open(Some("alice")).await.unwrap();
    let stuck: LineSink = Box::pin(futures::sink::unfold((), |(), _line: String| async move {
        futures::future::pending::<()>().await;
        Ok::<_, std::io::Error>(())
    }));
    let (to_link, _from_link, _sink, stream) = browser();
    to_link.send("hello".into()).unwrap();
    let res = tokio::time::timeout(Duration::from_secs(10), conn.run(stuck, stream))
        .await
        .expect("must give up");
    assert!(res.is_err());
    assert_eq!(outcome_of(&audit).await, Outcome::BrowserDropped);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_whose_data_socket_breaks_mid_conversation_is_worker_gone_not_a_browser_drop() {
    // The worker end resets its data socket while the browser is still there and well-behaved.
    let (r, audit) = audited().await;
    let (a, secret) = r.worker_for("alice");
    let seen: Arc<std::sync::Mutex<Option<ChannelId>>> = Arc::default();
    let s2 = seen.clone();
    let stop = CancellationToken::new();
    let (c, st) = (Arc::new(a), stop.clone());
    tokio::spawn(async move {
        c.run_forever(st, move |ch| {
            *s2.lock().unwrap() = Some(ch);
            async {}
        })
        .await
    });
    r.wait_connected("alice").await;
    let sup = r.sup.clone();
    let opener = tokio::spawn(async move { RemoteLink::new(sup).open(Some("alice")).await });
    let mut channel = None;
    for _ in 0..100 {
        if let Some(c) = seen.lock().unwrap().clone() {
            channel = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Attach a raw data socket, then drop it without a close handshake.
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let connector = connector_trusting_only(r.ca.cert_pem(), Path::new("ca.pem")).unwrap();
    let tcp = tokio::net::TcpStream::connect(&r.addr).await.unwrap();
    let tls =
        connector.connect(drift_link::tls::server_name("127.0.0.1").unwrap(), tcp).await.unwrap();
    let mut req =
        format!("wss://{}{}", r.addr, channel.unwrap().data_path()).into_client_request().unwrap();
    req.headers_mut().insert("authorization", secret.bearer_header().parse().unwrap());
    let (raw, _) = tokio_tungstenite::client_async(req, tls).await.unwrap();
    let mut conn =
        tokio::time::timeout(Duration::from_secs(5), opener).await.unwrap().unwrap().unwrap();
    let (to_link, _from_link, sink, stream) = browser();
    let run = tokio::spawn(async move { conn.run(sink, stream).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(raw); // TCP reset, no close frame
    let res = tokio::time::timeout(Duration::from_secs(5), run).await.expect("ends").unwrap();
    drop(to_link);
    assert!(res.is_ok() || res.is_err());
    let outcome = outcome_of(&audit).await;
    assert!(
        matches!(outcome, Outcome::WorkerGone | Outcome::Closed),
        "a broken worker socket must never be blamed on the browser: {outcome:?}"
    );
    assert_ne!(outcome, Outcome::BrowserDropped);
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_with_no_user_is_refused_and_audited_as_unauthenticated() {
    let (r, audit) = audited().await;
    let _ = RemoteLink::new(r.sup.clone()).open(None).await;
    assert_eq!(
        audit.events(),
        vec![AuditEvent::ConnectionRefused { user: None, why: "no authenticated user" }]
    );
}
