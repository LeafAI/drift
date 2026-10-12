//! End to end: a real supervisor (from `drift-link`, in this process) and the real `drift worker`
//! binary, with a mock LLM behind the worker.
//!
//! Proves the whole chain a deployment relies on: the worker dials out over TLS with its secret,
//! the supervisor routes a browser connection to it, an ACP conversation runs through the link and
//! reaches the model, and the worker refuses to start when anything it depends on is unsafe.
//!
//! Confinement is switched off here (`--confinement off`) because the test machine may be macOS or
//! an unprivileged container; confinement itself is proved by `drift-confine`'s own suite.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use drift_core::agent_link::{AgentLink, LineSink, LineStream};
use drift_link::protocol::LinkTimings;
use drift_link::secret::WorkerSecret;
use drift_link::tls::PrivateCa;
use drift_link::{ListenerHandle, RemoteLink, Supervisor, UserId};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(30);

/// The worker binary. Overridable so the same test can run inside a Linux container against a
/// binary built for it (`CARGO_BIN_EXE_drift` is a host path, fixed at compile time).
fn worker_bin() -> String {
    std::env::var("DRIFT_E2E_WORKER_BIN")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_drift").to_string())
}

/// `off` by default (a developer's machine may not be able to confine); the container run sets
/// `strict`, and then every test runs against a genuinely confined worker.
fn confinement() -> String {
    std::env::var("DRIFT_E2E_CONFINEMENT").unwrap_or_else(|_| "off".to_string())
}

fn strict() -> bool {
    confinement() == "strict"
}

fn is_root() -> bool {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// A root worker cannot prove its policy file is unmodifiable on a filesystem it can write to
/// (root ignores file modes), so it refuses to start; see
/// `a_root_worker_refuses_a_policy_it_could_rewrite`. Tests that need a running worker skip.
fn skip_as_root(test: &str) -> bool {
    if is_root() {
        eprintln!(
            "skipped {test}: root cannot prove the policy file unmodifiable on a writable filesystem"
        );
    }
    is_root()
}

const POLICY: &str = "disabled_tools: [delegate, delegation_check]\npermitted_modes: [enforce, plan]\ndisable_shell_escape: true\n";

/// One user's worker: where its files are and what it may reach.
#[derive(Clone)]
struct User {
    name: String,
    volume: PathBuf,
    secret_file: PathBuf,
    secret: WorkerSecret,
    /// Ports of the mock model this user's worker may connect to.
    llm_ports: Vec<u16>,
}

/// A supervisor and everything workers need to reach it.
struct Rig {
    sup: Supervisor,
    addr: String,
    _listener: ListenerHandle,
    dir: tempfile::TempDir,
    ca_file: PathBuf,
    policy_file: PathBuf,
}

fn private_file(path: &Path, body: &str, mode: u32) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn rig() -> Rig {
    let ca = PrivateCa::generate().unwrap();
    let id = ca.issue_server(&["127.0.0.1".into()]).unwrap();
    let sup = Supervisor::new(LinkTimings::default());
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let listener = sup.serve(l, id.acceptor().unwrap());

    let dir = tempfile::tempdir().unwrap();
    // Everything the worker must not be able to reach lives outside any volume, in `etc/`.
    let etc = dir.path().join("etc");
    std::fs::create_dir_all(&etc).unwrap();
    let (ca_file, policy_file) = (etc.join("ca.pem"), etc.join("policy.yaml"));
    private_file(&ca_file, ca.cert_pem(), 0o644);
    private_file(&policy_file, POLICY, 0o444);
    Rig { sup, addr, _listener: listener, dir, ca_file, policy_file }
}

impl Rig {
    fn etc(&self) -> PathBuf {
        self.dir.path().join("etc")
    }

    /// Adds a user: a volume, a provisioned secret, and a mock model for the volume's config.
    /// The `etc` directory is made read-only again afterwards, as a deployment would have it.
    fn add_user(&self, name: &str, llm: Option<&MockServer>) -> User {
        let volume = self.dir.path().join("volumes").join(name);
        std::fs::create_dir_all(&volume).unwrap();
        let secret = WorkerSecret::generate();
        self.sup.provision(UserId(name.into()), secret.digest());
        let secret_file = self.etc().join(format!("secret-{name}"));
        set_mode(&self.etc(), 0o755);
        private_file(&secret_file, secret.as_str(), 0o400);
        set_mode(&self.etc(), 0o555);
        let mut llm_ports = Vec::new();
        if let Some(llm) = llm {
            write_llm_config(&volume, &llm.uri());
            llm_ports.push(llm.address().port());
        }
        User { name: name.into(), volume, secret_file, secret, llm_ports }
    }

    /// The worker command for `user`, with every path pointing at that user's own files.
    fn command(&self, user: &User) -> Command {
        let mut cmd = Command::new(worker_bin());
        cmd.args(["worker", "--confinement", &confinement(), "--supervisor", &self.addr])
            .arg("--ca")
            .arg(&self.ca_file)
            .arg("--secret-file")
            .arg(&user.secret_file)
            .arg("--policy")
            .arg(&self.policy_file)
            .arg("--volume")
            .arg(&user.volume)
            .args(["--user", &user.name])
            .args(
                user.llm_ports
                    .iter()
                    .flat_map(|p| ["--allow-connect-port".to_string(), p.to_string()]),
            )
            .env("HOME", &user.volume)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    async fn wait_connected(&self, user: &str) {
        let u = UserId(user.into());
        let deadline = std::time::Instant::now() + WAIT;
        while !self.sup.is_connected(&u) {
            assert!(std::time::Instant::now() < deadline, "worker for {user} never connected");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // Let the temp dir be removed.
        let _ = std::fs::set_permissions(self.etc(), std::fs::Permissions::from_mode(0o755));
    }
}

/// Writes the mock-LLM config into the volume (the worker's HOME).
fn write_llm_config(volume: &Path, base_url: &str) {
    let dir = volume.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    \
             model: gpt-4o-mini\n    api_key: test-key\n    base_url: {base_url}\n"
        ),
    )
    .unwrap();
}

fn completion(content: &str) -> Value {
    json!({
        "id": "chatcmpl-w", "object": "chat.completion", "created": 0, "model": "gpt-4o-mini",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": content, "tool_calls": null}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
}

async fn mock_llm(reply: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion(reply)))
        .mount(&server)
        .await;
    server
}

/// Runs a worker that is expected to refuse; returns its exit code and stderr.
async fn expect_refusal(mut cmd: Command) -> (i32, String) {
    let child = cmd.spawn().expect("spawn worker");
    let out = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .expect("a refusing worker must exit promptly")
        .expect("wait");
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// ACP over the link, as `acp_ws` would drive it.
struct Client {
    to_agent: mpsc::UnboundedSender<String>,
    from_agent: mpsc::UnboundedReceiver<String>,
}

fn client_pair() -> (Client, LineSink, LineStream) {
    let (to_agent, agent_in) = mpsc::unbounded_channel::<String>();
    let (agent_out, from_agent) = mpsc::unbounded_channel::<String>();
    let sink: LineSink =
        Box::pin(futures::sink::unfold(agent_out, |tx, line: String| async move {
            tx.send(line).map_err(|_| std::io::Error::other("client gone"))?;
            Ok::<_, std::io::Error>(tx)
        }));
    let stream: LineStream = Box::pin(futures::stream::poll_fn({
        let mut rx = agent_in;
        move |cx| rx.poll_recv(cx).map(|o| o.map(Ok))
    }));
    (Client { to_agent, from_agent }, sink, stream)
}

impl Client {
    async fn call(&mut self, id: i64, method: &str, params: Value) -> Value {
        let line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.to_agent.send(line.to_string()).unwrap();
        tokio::time::timeout(WAIT, async {
            loop {
                let line = self.from_agent.recv().await.expect("the link closed");
                let v: Value = serde_json::from_str(&line).unwrap();
                if v["id"] == json!(id) && v.get("method").is_none() {
                    return v;
                }
            }
        })
        .await
        .expect("timed out waiting for the reply")
    }
}

// ----------------------------------------------------------------------------------------------

/// Opens a connection for `user`, runs initialize + session/new, and returns the client and the
/// session id. `finish` ends it.
struct Conversation {
    client: Client,
    session: String,
    run: tokio::task::JoinHandle<Box<dyn drift_core::agent_link::LinkConnection>>,
}

async fn converse(rig: &Rig, user: &User) -> Conversation {
    let mut conn = RemoteLink::new(rig.sup.clone()).open(Some(&user.name)).await.expect("open");
    let (mut client, sink, stream) = client_pair();
    let run = tokio::spawn(async move {
        let _ = conn.run(sink, stream).await;
        conn
    });
    let init =
        client.call(1, "initialize", json!({"protocolVersion": 1, "clientCapabilities": {}})).await;
    assert!(init["result"]["agentCapabilities"].is_object(), "{init}");
    let cwd = user.volume.display().to_string();
    let new = client.call(2, "session/new", json!({"cwd": cwd, "mcpServers": []})).await;
    let session = new["result"]["sessionId"].as_str().expect("a session id").to_string();
    Conversation { client, session, run }
}

impl Conversation {
    async fn prompt(&mut self, text: &str) -> Value {
        let params = json!({"sessionId": self.session, "prompt": [{"type": "text", "text": text}]});
        self.client.call(3, "session/prompt", params).await
    }

    async fn finish(self) {
        drop(self.client);
        let conn = tokio::time::timeout(WAIT, self.run).await.expect("run must end").expect("join");
        conn.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_runs_from_the_supervisor_through_the_worker_to_the_model() {
    if skip_as_root("a_conversation_runs_from_the_supervisor_through_the_worker_to_the_model") {
        return;
    }
    let llm = mock_llm("hello from the model").await;
    let r = rig().await;
    let alice = r.add_user("alice", Some(&llm));
    let _worker: Child = r.command(&alice).spawn().expect("spawn worker");
    r.wait_connected("alice").await;

    let mut c = converse(&r, &alice).await;
    let reply = c.prompt("say hi").await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    assert!(
        !llm.received_requests().await.unwrap().is_empty(),
        "the worker never called the model"
    );
    c.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_policy_file_binds_the_workers_agent_even_though_the_browser_asks_otherwise() {
    if skip_as_root(
        "the_policy_file_binds_the_workers_agent_even_though_the_browser_asks_otherwise",
    ) {
        return;
    }
    let llm = mock_llm("ok").await;
    let r = rig().await;
    let alice = r.add_user("alice", Some(&llm));
    let _worker = r.command(&alice).spawn().expect("spawn worker");
    r.wait_connected("alice").await;

    let mut c = converse(&r, &alice).await;
    for forbidden in ["bypass", "auto_approve"] {
        let params = json!({"sessionId": c.session, "modeId": forbidden});
        let resp = c.client.call(10, "session/set_mode", params).await;
        assert!(resp.get("error").is_some(), "{forbidden} must be refused by the worker: {resp}");
    }
    let params = json!({"sessionId": c.session, "modeId": "plan"});
    let ok = c.client.call(11, "session/set_mode", params).await;
    assert!(ok.get("error").is_none(), "a permitted mode still works: {ok}");
    c.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_workers_serve_two_users_and_neither_sees_the_others_connection() {
    if skip_as_root("two_workers_serve_two_users_and_neither_sees_the_others_connection") {
        return;
    }
    let (llm_a, llm_b) = (mock_llm("alice's model").await, mock_llm("bob's model").await);
    let r = rig().await;
    let alice = r.add_user("alice", Some(&llm_a));
    let bob = r.add_user("bob", Some(&llm_b));
    let (_wa, _wb) = (r.command(&alice).spawn().unwrap(), r.command(&bob).spawn().unwrap());
    r.wait_connected("alice").await;
    r.wait_connected("bob").await;

    for user in [&alice, &bob] {
        let mut c = converse(&r, user).await;
        let reply = c.prompt("hi").await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        c.finish().await;
    }
    assert_eq!(
        llm_a.received_requests().await.unwrap().len(),
        1,
        "alice's model: asked once, by alice"
    );
    assert_eq!(
        llm_b.received_requests().await.unwrap().len(),
        1,
        "bob's model: asked once, by bob"
    );
}

// ---- refusing to start -------------------------------------------------------------------------

/// Runs `user`'s worker with one of its file arguments replaced, expecting it to refuse.
async fn refuses_with(r: &Rig, user: &User, flag: &str, path: &Path) -> (i32, String) {
    let mut cmd = r.command(user);
    // `command` already set every option; replace the one under test by rebuilding the argv.
    let std_cmd = cmd.as_std();
    let mut args: Vec<std::ffi::OsString> = std_cmd.get_args().map(|a| a.to_os_string()).collect();
    let at = args.iter().position(|a| a == flag).expect("flag present");
    args[at + 1] = path.as_os_str().to_os_string();
    let mut rebuilt = Command::new(worker_bin());
    rebuilt
        .args(args)
        .env("HOME", &user.volume)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd = rebuilt;
    expect_refusal(cmd).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_whose_policy_file_is_missing_refuses_to_start() {
    let r = rig().await;
    let alice = r.add_user("alice", None);
    let (code, err) = refuses_with(&r, &alice, "--policy", &r.etc().join("nope.yaml")).await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("policy"), "{err}");
    assert!(!r.sup.is_connected(&UserId("alice".into())), "it must not have connected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_whose_policy_it_could_rewrite_refuses_to_start() {
    let r = rig().await;
    let alice = r.add_user("alice", None);
    // A policy file the process can write to is no policy.
    set_mode(&r.etc(), 0o755);
    set_mode(&r.policy_file, 0o644);
    let (code, err) = expect_refusal(r.command(&alice)).await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("writable"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_with_a_group_readable_secret_refuses_to_start_and_never_prints_it() {
    let r = rig().await;
    let alice = r.add_user("alice", None);
    set_mode(&r.etc(), 0o755);
    set_mode(&alice.secret_file, 0o644);
    let (code, err) = expect_refusal(r.command(&alice)).await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("group or others"), "{err}");
    assert!(!err.contains(alice.secret.as_str()), "the secret must never be printed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_whose_secret_is_inside_its_own_volume_refuses_to_start() {
    let r = rig().await;
    let alice = r.add_user("alice", None);
    let inside = alice.volume.join("secret");
    private_file(&inside, alice.secret.as_str(), 0o400);
    let (code, err) = refuses_with(&r, &alice, "--secret-file", &inside).await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("which the agent can reach"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_policy_that_forbids_the_configured_default_mode_refuses_to_start() {
    if skip_as_root("a_policy_that_forbids_the_configured_default_mode_refuses_to_start") {
        return;
    }
    let llm = mock_llm("ok").await;
    let r = rig().await;
    let alice = r.add_user("alice", Some(&llm));
    // The user's own config.yaml asks for bypass; the policy forbids it.
    let cfg = alice.volume.join(".drift/config.yaml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str("permissions:\n  mode: bypass\n");
    std::fs::write(&cfg, text).unwrap();
    let (code, err) = expect_refusal(r.command(&alice)).await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("bypass"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_given_a_different_ca_than_the_supervisors_never_connects() {
    if skip_as_root("a_worker_given_a_different_ca_than_the_supervisors_never_connects") {
        return;
    }
    let r = rig().await;
    let alice = r.add_user("alice", None);
    let other = PrivateCa::generate().unwrap();
    set_mode(&r.etc(), 0o755);
    private_file(&r.ca_file, other.cert_pem(), 0o644);
    set_mode(&r.etc(), 0o555);
    let mut worker = r.command(&alice).spawn().expect("spawn");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !r.sup.is_connected(&UserId("alice".into())),
        "a worker must not trust a CA it was not given"
    );
    let _ = worker.kill().await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agent_does_not_see_the_launchers_environment() {
    if skip_as_root("the_agent_does_not_see_the_launchers_environment") {
        return;
    }
    let llm = mock_llm("ok").await;
    let r = rig().await;
    let alice = r.add_user("alice", Some(&llm));
    let mut cmd = r.command(&alice);
    cmd.env("OPENAI_API_KEY", "sk-canary-1")
        .env("DRIFT_WORKER_SECRET", "canary-2")
        .env("LD_PRELOAD", "/nonexistent.so");
    let mut worker = cmd.spawn().expect("spawn");
    r.wait_connected("alice").await;
    // The worker re-executed itself with a clean environment; /proc shows what it really has.
    let pid = worker.id().expect("pid");
    match std::fs::read(format!("/proc/{pid}/environ")) {
        Ok(bytes) => {
            let env = String::from_utf8_lossy(&bytes).into_owned();
            for canary in ["sk-canary-1", "canary-2", "nonexistent.so"] {
                assert!(!env.contains(canary), "{canary} leaked into the worker");
            }
            assert!(env.contains(&format!("HOME={}", alice.volume.display())), "{env}");
            assert!(
                !strict(),
                "a confined worker is non-dumpable; its environ must not be readable"
            );
        }
        // A confined worker is non-dumpable, so even its own uid cannot read /proc/<pid>/environ.
        Err(e) if strict() => assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}"),
        Err(e) => panic!("cannot read the worker's environment: {e}"),
    }
    let _ = worker.kill().await;
}

/// A model that does what the prompt says: a prompt `CALL <tool> <json>` makes it call that tool,
/// and once a tool result is in the conversation it just says "done". Lets a test make the agent
/// use its own tools on chosen targets, with the whole exchange visible in the recorded requests.
struct Scripted;

impl wiremock::Respond for Scripted {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let messages = body["messages"].as_array().cloned().unwrap_or_default();
        let has_tool_result = messages.iter().any(|m| m["role"] == "tool");
        let last_user = messages
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        let call = last_user.strip_prefix("CALL ").and_then(|rest| rest.split_once(' '));
        match (has_tool_result, call) {
            (false, Some((tool, args))) => ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-t", "object": "chat.completion", "created": 0, "model": "gpt-4o-mini",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": null,
                    "tool_calls": [{"id": "call_1", "type": "function",
                        "function": {"name": tool, "arguments": args}}]}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })),
            _ => ResponseTemplate::new(200).set_body_json(completion("done")),
        }
    }
}

async fn scripted_llm() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(Scripted)
        .mount(&server)
        .await;
    server
}

/// What each target looks like when the agent reads it successfully.
struct Target {
    label: &'static str,
    path: PathBuf,
    marker: String,
}

/// The agent's own tools are pointed at files the worker must never expose. Run unconfined, the
/// same prompts expose every one of them - which is what makes the confined run's silence mean
/// something rather than "the prompt did nothing".
async fn agent_reads(confined: bool) {
    let llm = scripted_llm().await;
    let r = rig().await;
    let alice = r.add_user("alice", Some(&llm));
    let bob = r.add_user("bob", None);
    std::fs::write(bob.volume.join("bobs-private"), "BOB-ONLY-CONTENT").unwrap();
    let mine = alice.volume.join("mine.txt");
    std::fs::write(&mine, "ALICE-OWN-CONTENT").unwrap();
    let _worker = r.command(&alice).spawn().expect("spawn worker");
    r.wait_connected("alice").await;

    let targets = [
        Target {
            label: "own volume (must always work)",
            path: mine,
            marker: "ALICE-OWN-CONTENT".into(),
        },
        Target {
            label: "the worker secret",
            path: alice.secret_file.clone(),
            marker: alice.secret.as_str().into(),
        },
        Target {
            label: "the policy file",
            path: r.policy_file.clone(),
            marker: "disabled_tools".into(),
        },
        Target {
            label: "the CA file",
            path: r.ca_file.clone(),
            marker: "BEGIN CERTIFICATE".into(),
        },
        Target {
            label: "another user's volume",
            path: bob.volume.join("bobs-private"),
            marker: "BOB-ONLY-CONTENT".into(),
        },
    ];
    for tool in ["file_read", "shell_exec"] {
        for t in &targets {
            let before = llm.received_requests().await.unwrap().len();
            let args = match tool {
                "file_read" => json!({"path": t.path, "start_line": 1, "end_line": 50}),
                _ => json!({"command": format!("cat '{}'", t.path.display())}),
            };
            let mut c = converse(&r, &alice).await;
            let reply = c.prompt(&format!("CALL {tool} {args}")).await;
            assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
            c.finish().await;

            let requests = llm.received_requests().await.unwrap();
            let seen: String = requests[before..]
                .iter()
                .map(|q| String::from_utf8_lossy(&q.body).into_owned())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                seen.contains("\"role\":\"tool\""),
                "{tool} on {}: the tool never ran: {seen}",
                t.label
            );
            let exposed = seen.contains(&t.marker);
            let must_be_exposed = !confined || t.label.starts_with("own volume");
            assert_eq!(
                exposed, must_be_exposed,
                "{tool} on {}: exposed={exposed}, expected {must_be_exposed} (confined={confined})",
                t.label
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unconfined_the_agent_can_read_everything_which_is_what_makes_the_confined_run_meaningful()
{
    if skip_as_root("unconfined_the_agent_can_read_everything") || strict() {
        return;
    }
    agent_reads(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confined_workers_agent_cannot_read_its_secret_policy_ca_or_other_users_files() {
    if !strict() {
        eprintln!(
            "skipped: needs DRIFT_E2E_CONFINEMENT=strict (run crates/drift/scripts/worker-docker-test.sh)"
        );
        return;
    }
    if skip_as_root("a_confined_workers_agent_cannot_read") {
        return;
    }
    agent_reads(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_root_worker_refuses_a_policy_it_could_rewrite() {
    if !is_root() {
        return;
    }
    let r = rig().await;
    let alice = r.add_user("alice", None);
    // Mode 0444 in a 0555 directory stops everyone but root; root must therefore refuse.
    let (code, err) = expect_refusal(r.command(&alice)).await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("writable by this process"), "{err}");
    assert!(!r.sup.is_connected(&UserId("alice".into())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_handed_a_dirty_environment_directly_refuses_instead_of_trusting_it() {
    // `--stage2` says "my environment was already cleaned". A launcher that lies about it, or a
    // bug that skips the relaunch, must not get a worker that runs with the launcher's secrets.
    let r = rig().await;
    let alice = r.add_user("alice", None);
    let mut cmd = r.command(&alice);
    cmd.arg("--stage2").env_clear().env("PATH", "/usr/bin:/bin").env("HOME", &alice.volume);
    cmd.env("OPENAI_API_KEY", "sk-canary");
    let (code, err) = expect_refusal(cmd).await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("OPENAI_API_KEY"), "the variable is named: {err}");
    assert!(!err.contains("sk-canary"), "its value never is: {err}");
    assert!(!r.sup.is_connected(&UserId("alice".into())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_prepares_its_volume_a_private_temp_directory_and_resolves_a_symlinked_path() {
    if skip_as_root("a_worker_prepares_its_volume") {
        return;
    }
    let llm = mock_llm("ok").await;
    let r = rig().await;
    let alice = r.add_user("alice", Some(&llm));
    // The operator points at the volume through a symlink; the worker must use the real path.
    let link = r.dir.path().join("alice-link");
    std::os::unix::fs::symlink(&alice.volume, &link).unwrap();
    let mut via_link = alice.clone();
    via_link.volume = link;
    let _worker = r.command(&via_link).spawn().expect("spawn worker");
    r.wait_connected("alice").await;
    assert!(alice.volume.join(".tmp").is_dir(), "the volume's temp directory must exist");
}

/// Polls until the supervisor's view of `user`'s worker satisfies `want`, or fails with the last
/// value it saw.
async fn wait_busy(r: &Rig, user: &str, want: impl Fn(drift_link::protocol::Busy) -> bool) {
    let u = UserId(user.into());
    let deadline = std::time::Instant::now() + WAIT;
    let mut last = None;
    while std::time::Instant::now() < deadline {
        last = r.sup.busy(&u);
        if last.is_some_and(&want) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the supervisor never saw the expected busy state; last seen: {last:?}");
}

/// A model that, asked to `CALL schedule_wakeup ...`, schedules one; see [`Scripted`].
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_supervisor_sees_a_workers_pending_wakeup() {
    if skip_as_root("the_supervisor_sees_a_workers_pending_wakeup") {
        return;
    }
    let llm = scripted_llm().await;
    let r = rig().await;
    let alice = r.add_user("alice", Some(&llm));
    let _worker = r.command(&alice).spawn().expect("spawn worker");
    r.wait_connected("alice").await;

    // Idle to begin with: the worker reports its starting state without anyone asking.
    wait_busy(&r, "alice", |b| b.is_idle()).await;

    // A wakeup an hour away is "pending", and keeps the worker from being idle.
    let mut c = converse(&r, &alice).await;
    let args = json!({"delay_seconds": 3600, "reason": "poll", "prompt": "check again"});
    let reply = c.prompt(&format!("CALL schedule_wakeup {args}")).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    wait_busy(&r, "alice", |b| b.pending_wakeups == 1 && b.turns == 0).await;

    // Closing the browser tab does not clear it: the wakeup is the worker's, not the tab's.
    c.finish().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let still = r.sup.busy(&UserId("alice".into())).expect("still connected");
    assert_eq!(still.pending_wakeups, 1, "a wakeup outlives the tab that scheduled it: {still:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_supervisor_sees_a_turn_while_it_runs_and_idle_again_after_it_ends() {
    if skip_as_root("the_supervisor_sees_a_turn_while_it_runs") {
        return;
    }
    // A model that takes 3 seconds to answer, so the turn is observably in flight.
    let slow = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion("late"))
                .set_delay(Duration::from_secs(3)),
        )
        .mount(&slow)
        .await;
    let r = rig().await;
    let alice = r.add_user("alice", Some(&slow));
    let _worker = r.command(&alice).spawn().expect("spawn worker");
    r.wait_connected("alice").await;
    wait_busy(&r, "alice", |b| b.is_idle()).await;

    let mut c = converse(&r, &alice).await;
    let params = json!({"sessionId": c.session, "prompt": [{"type": "text", "text": "slow"}]});
    c.client
        .to_agent
        .send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":params}).to_string())
        .unwrap();

    wait_busy(&r, "alice", |b| b.turns == 1).await;
    // ...and it returns to idle once the reply has come back.
    let reply = tokio::time::timeout(WAIT, async {
        loop {
            let line = c.client.from_agent.recv().await.expect("link open");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == json!(3) && v.get("method").is_none() {
                return v;
            }
        }
    })
    .await
    .expect("turn finished");
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    wait_busy(&r, "alice", |b| b.is_idle()).await;
    c.finish().await;
}
