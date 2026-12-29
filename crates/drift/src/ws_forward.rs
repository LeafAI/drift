//! Optional outbound SSH reverse tunnel for `drift acp --listen` in `web-auth` mode.
//!
//! Spawns `ssh -N -T -R <remote_bind>:<remote_port>:<local_host>:<local_port> <host>`
//! so a remote machine without an inbound public IP can expose its authenticated
//! listener on a trusted relay host (where a reverse proxy terminates TLS).
//!
//! Security notes:
//! - Refuses to start unless cookie-login (`web-auth`) is active (`has_gate == true`).
//! - Uses `BatchMode=yes`, `ExitOnForwardFailure=yes`, and keepalives so it never
//!   hangs on prompts or silently sits dead after a network blip.
//! - Rejects `host` values starting with `-` so a config or flag cannot inject
//!   arbitrary `ssh` options.
//! - Redirects `stdin`/`stdout` to `/dev/null` and pipes `stderr` into `tracing`,
//!   so it never interferes with `drift acp`'s stdio JSON-RPC transport.

use crate::config::WebForwardConfig;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(8);
/// A machine that slept longer than this has lost its tunnel, whatever ssh still believes.
const SLEPT: Duration = Duration::from_secs(15);
/// How long ssh gets to end when asked, and its last words to arrive.
const GRACE: Duration = Duration::from_secs(2);

/// CLI overrides for outbound SSH reverse port forwarding.
#[derive(Debug, Clone, Default)]
pub struct ForwardCliOptions {
    pub host: Option<String>,
    pub remote_port: Option<u16>,
    pub remote_bind: Option<String>,
    pub ssh_port: Option<u16>,
    pub identity_file: Option<PathBuf>,
    pub agent_socket: Option<PathBuf>,
    pub proxy: Option<String>,
}

impl ForwardCliOptions {
    pub fn any_set(&self) -> bool {
        self.host.is_some()
            || self.remote_port.is_some()
            || self.remote_bind.is_some()
            || self.ssh_port.is_some()
            || self.identity_file.is_some()
            || self.agent_socket.is_some()
            || self.proxy.is_some()
    }
}

/// Fully validated specification for an outbound SSH reverse tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardSpec {
    pub host: String,
    pub remote_bind: String,
    pub remote_port: u16,
    pub local_host: String,
    pub local_port: u16,
    pub ssh_port: Option<u16>,
    pub identity_file: Option<PathBuf>,
    pub agent_socket: Option<PathBuf>,
    /// Absent leaves it to the ssh configuration.
    pub proxy: Option<crate::ssh_proxy::Proxy>,
}

impl ForwardSpec {
    /// Formats the `ssh -R` forwarding specification, bracketing IPv6 addresses.
    pub fn reverse_arg(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            bracket_if_ipv6(&self.remote_bind),
            self.remote_port,
            bracket_if_ipv6(&self.local_host),
            self.local_port,
        )
    }
}

fn bracket_if_ipv6(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// Maps wildcard bind addresses (`0.0.0.0`, `::`) to loopback so `ssh -R` can
/// dial the local listener.
pub fn local_connect_target(addr: SocketAddr) -> (String, u16) {
    let ip = match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => "127.0.0.1".to_string(),
        IpAddr::V6(v6) if v6.is_unspecified() => "::1".to_string(),
        other => other.to_string(),
    };
    (ip, addr.port())
}

/// Merges CLI flags and `web.forward` config, validating safety constraints.
///
/// Returns `Ok(None)` when forwarding is not requested.
pub fn resolve_forward_spec(
    local_addr: SocketAddr,
    cli: &ForwardCliOptions,
    cfg: Option<&WebForwardConfig>,
    has_gate: bool,
) -> Result<Option<ForwardSpec>, String> {
    let enabled_in_cfg = cfg.is_some_and(|c| c.enabled);
    let requested = cli.host.is_some() || enabled_in_cfg;

    if !requested {
        if cli.any_set() {
            return Err(
                "port forwarding flags require --forward-host (or web.forward.enabled: true with host in config.yaml)".into(),
            );
        }
        return Ok(None);
    }

    if !has_gate {
        return Err(
            "refusing to enable outbound port forwarding without web-auth login configured \
             (add users under web.auth.users in config.yaml and build with --features web-auth)"
                .into(),
        );
    }

    let host = cli
        .host
        .as_deref()
        .or_else(|| cfg.and_then(|c| c.host.as_deref()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("port forwarding requires a target host (--forward-host or web.forward.host)")?
        .to_string();

    if host.starts_with('-') {
        return Err(format!("invalid forwarding host {host:?}: must not start with '-'"));
    }

    let remote_port = cli.remote_port.or_else(|| cfg.and_then(|c| c.remote_port)).ok_or(
        "port forwarding requires a remote port (--forward-port or web.forward.remote_port)",
    )?;
    if remote_port == 0 {
        return Err("port forwarding remote_port must be between 1 and 65535".into());
    }

    let remote_bind = cli
        .remote_bind
        .as_deref()
        .or_else(|| cfg.map(|c| c.remote_bind.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1")
        .to_string();

    let ssh_port = cli.ssh_port.or_else(|| cfg.and_then(|c| c.ssh_port));
    if ssh_port == Some(0) {
        return Err("port forwarding ssh_port must be between 1 and 65535".into());
    }

    let identity_file =
        cli.identity_file.clone().or_else(|| cfg.and_then(|c| c.identity_file.clone()));

    let agent_socket =
        cli.agent_socket.clone().or_else(|| cfg.and_then(|c| c.agent_socket.clone()));
    if let Some(ref sock) = agent_socket
        && sock.as_os_str().is_empty()
    {
        return Err("port forwarding agent_socket must not be empty".into());
    }

    let proxy = cli
        .proxy
        .as_deref()
        .or_else(|| cfg.and_then(|c| c.proxy.as_deref()))
        .map(str::parse)
        .transpose()
        .map_err(|e| format!("web.forward.proxy: {e}"))?;

    let (local_host, local_port) = local_connect_target(local_addr);

    Ok(Some(ForwardSpec {
        host,
        remote_bind,
        remote_port,
        local_host,
        local_port,
        ssh_port,
        identity_file,
        agent_socket,
        proxy,
    }))
}

/// Builds the argument list passed to `ssh`.
pub fn build_ssh_args(spec: &ForwardSpec) -> Vec<String> {
    let mut args = vec![
        "-N".to_string(),
        "-T".to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        "ConnectTimeout=15".to_string(),
        "-o".to_string(),
        "TCPKeepAlive=yes".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=30".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=3".to_string(),
        // With a shared connection (ControlMaster, ControlPersist) ssh hands the tunnel to another
        // process and exits at once; the tunnel then goes when that process does.
        "-o".to_string(),
        "ControlMaster=no".to_string(),
        "-o".to_string(),
        "ControlPath=none".to_string(),
        // Says when the tunnel is up; those lines are not logged.
        "-o".to_string(),
        "LogLevel=DEBUG1".to_string(),
    ];
    if let Some(ref proxy) = spec.proxy {
        args.push("-o".to_string());
        args.push(format!("ProxyCommand={}", proxy.command()));
    }
    if let Some(port) = spec.ssh_port {
        args.push("-p".to_string());
        args.push(port.to_string());
    }
    if let Some(ref key) = spec.identity_file {
        args.push("-i".to_string());
        args.push(key.display().to_string());
    }
    args.push("-R".to_string());
    args.push(spec.reverse_arg());
    args.push("--".to_string());
    args.push(spec.host.clone());
    args
}

/// How long to wait before the next attempt, after one that waited `last`. A tunnel that was up
/// has not failed: the next one is tried soon.
pub fn next_backoff(last: Option<Duration>, was_up: bool) -> Duration {
    match last {
        Some(last) if !was_up => last.saturating_mul(2).min(MAX_BACKOFF),
        _ => INITIAL_BACKOFF,
    }
}

/// Resolves when the machine has been asleep. `Instant` stands still meanwhile, the wall clock
/// does not.
async fn slept() {
    let (mut awake, mut wall) = (Instant::now(), SystemTime::now());
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (now, now_wall) = (Instant::now(), SystemTime::now());
        if was_asleep(now - awake, now_wall.duration_since(wall).unwrap_or_default()) {
            return;
        }
        (awake, wall) = (now, now_wall);
    }
}

fn was_asleep(awake: Duration, wall: Duration) -> bool {
    wall.saturating_sub(awake) > SLEPT
}

/// Builds the configured `ssh` command, setting `SSH_AUTH_SOCK` when an
/// explicit agent socket is configured.
pub fn build_ssh_command(spec: &ForwardSpec) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(build_ssh_args(spec))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(ref sock) = spec.agent_socket {
        cmd.env("SSH_AUTH_SOCK", sock);
    }
    if let Some(url) = spec.proxy.as_ref().and_then(|p| p.url()) {
        // It can hold a password, which arguments would show to everyone.
        cmd.env(crate::ssh_proxy::URL_VAR, url);
    }
    cmd
}

/// Runs the outbound SSH reverse tunnel until `stop` is cancelled, reconnecting when it ends.
pub async fn run(spec: ForwardSpec, stop: CancellationToken) {
    let tunnel = format!(
        "{}:{} -> {}:{} via {}",
        bracket_if_ipv6(&spec.remote_bind),
        spec.remote_port,
        bracket_if_ipv6(&spec.local_host),
        spec.local_port,
        spec.host,
    );
    keep_up(&tunnel, || build_ssh_command(&spec), &stop, slept).await;
    info!("Stopped SSH reverse port forward to {}", spec.host);
}

async fn keep_up<S: Future<Output = ()>>(
    tunnel: &str,
    ssh: impl Fn() -> Command,
    stop: &CancellationToken,
    slept: impl Fn() -> S,
) {
    let mut last = None;
    loop {
        info!("Starting SSH reverse port forward: {tunnel}");
        let end = attempt(ssh(), stop, slept()).await;
        if stop.is_cancelled() {
            return;
        }
        let wait = match end.why {
            Why::Slept => Duration::ZERO,
            _ => next_backoff(last, end.was_up),
        };
        last = (!wait.is_zero()).then_some(wait);
        warn!("SSH reverse port forward ended ({}); reconnecting in {wait:?}", end.why);
        tokio::select! {
            () = stop.cancelled() => return,
            () = slept() => last = None,
            () = tokio::time::sleep(wait) => {}
        }
    }
}

struct End {
    was_up: bool,
    why: Why,
}

enum Why {
    Exited(std::process::ExitStatus),
    Failed(std::io::Error),
    Slept,
    Stopped,
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exited(status) => write!(f, "{status}"),
            Self::Failed(e) => write!(f, "ssh: {e}"),
            Self::Slept => write!(f, "this machine was asleep"),
            Self::Stopped => write!(f, "stopped"),
        }
    }
}

/// One ssh, from its start to its end.
async fn attempt(
    mut ssh: Command,
    stop: &CancellationToken,
    slept: impl Future<Output = ()>,
) -> End {
    let mut child = match ssh.spawn() {
        Ok(child) => child,
        Err(e) => return End { was_up: false, why: Why::Failed(e) },
    };
    let up = Arc::new(AtomicBool::new(false));
    let words = child.stderr.take().map(|stderr| tokio::spawn(read_words(stderr, up.clone())));
    let why = tokio::select! {
        () = stop.cancelled() => Why::Stopped,
        () = slept => Why::Slept,
        status = child.wait() => status.map_or_else(Why::Failed, Why::Exited),
    };
    if matches!(why, Why::Stopped | Why::Slept) {
        end(&mut child).await;
    }
    if let Some(mut words) = words {
        // A helper of ssh, such as its proxy command, can hold the pipe open after it.
        if tokio::time::timeout(GRACE, &mut words).await.is_err() {
            words.abort();
        }
    }
    End { was_up: up.load(Ordering::Relaxed), why }
}

/// Asks ssh to end, so that it ends its proxy command too, and insists after a moment.
async fn end(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: a plain system call. The child has not been waited for, so the id is its own.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if tokio::time::timeout(GRACE, child.wait()).await.is_ok() {
            return;
        }
    }
    let _ = child.kill().await;
}

/// Logs what ssh says, but for its debug lines, and notes when the tunnel is up.
async fn read_words(stderr: tokio::process::ChildStderr, up: Arc<AtomicBool>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.starts_with("debug") {
            if line.contains("remote forward success") {
                up.store(true, Ordering::Relaxed);
                info!("SSH reverse port forward is up");
            }
        } else if !line.is_empty() {
            warn!("ssh forward: {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn wildcard_local_addr_maps_to_loopback() {
        assert_eq!(local_connect_target(sa("0.0.0.0:8700")), ("127.0.0.1".to_string(), 8700));
        assert_eq!(local_connect_target(sa("[::]:8700")), ("::1".to_string(), 8700));
        assert_eq!(local_connect_target(sa("127.0.0.1:9000")), ("127.0.0.1".to_string(), 9000));
    }

    #[test]
    fn disabled_when_neither_cli_nor_config_requests_it() {
        let cli = ForwardCliOptions::default();
        assert_eq!(resolve_forward_spec(sa("127.0.0.1:8700"), &cli, None, false).unwrap(), None);
        assert_eq!(resolve_forward_spec(sa("127.0.0.1:8700"), &cli, None, true).unwrap(), None);
    }

    #[test]
    fn stray_flag_without_host_errors() {
        let cli = ForwardCliOptions { remote_port: Some(18700), ..Default::default() };
        let err = resolve_forward_spec(sa("127.0.0.1:8700"), &cli, None, true).unwrap_err();
        assert!(err.contains("--forward-host"), "{err}");
    }

    #[test]
    fn refuses_forwarding_without_web_auth_gate() {
        let cli = ForwardCliOptions {
            host: Some("alice@relay.example.com".into()),
            remote_port: Some(18700),
            ..Default::default()
        };
        let err = resolve_forward_spec(sa("127.0.0.1:8700"), &cli, None, false).unwrap_err();
        assert!(err.contains("web-auth"), "{err}");
    }

    #[test]
    fn rejects_host_starting_with_dash() {
        let cli = ForwardCliOptions {
            host: Some("-oProxyCommand=bad".into()),
            remote_port: Some(18700),
            ..Default::default()
        };
        let err = resolve_forward_spec(sa("127.0.0.1:8700"), &cli, None, true).unwrap_err();
        assert!(err.contains("must not start with '-'"), "{err}");
    }

    #[test]
    fn cli_overrides_config_values() {
        let cfg = WebForwardConfig {
            enabled: true,
            host: Some("cfg@relay".into()),
            remote_port: Some(18700),
            remote_bind: "127.0.0.1".into(),
            ssh_port: Some(2222),
            identity_file: Some(PathBuf::from("/tmp/cfg_key")),
            agent_socket: Some(PathBuf::from("/tmp/cfg_agent.sock")),
            proxy: Some("socks5://cfg:1".into()),
        };
        let cli = ForwardCliOptions {
            host: Some("cli@relay".into()),
            remote_port: Some(19000),
            remote_bind: Some("::1".into()),
            ssh_port: None,
            identity_file: None,
            agent_socket: Some(PathBuf::from("/tmp/cli_agent.sock")),
            proxy: Some("none".into()),
        };
        let spec =
            resolve_forward_spec(sa("0.0.0.0:8700"), &cli, Some(&cfg), true).unwrap().unwrap();
        assert_eq!(spec.host, "cli@relay");
        assert_eq!(spec.remote_port, 19000);
        assert_eq!(spec.remote_bind, "::1");
        assert_eq!(spec.local_host, "127.0.0.1");
        assert_eq!(spec.local_port, 8700);
        assert_eq!(spec.ssh_port, Some(2222));
        assert_eq!(spec.identity_file, Some(PathBuf::from("/tmp/cfg_key")));
        assert_eq!(spec.agent_socket, Some(PathBuf::from("/tmp/cli_agent.sock")));
        assert_eq!(spec.proxy, Some(crate::ssh_proxy::Proxy::None));
        assert_eq!(spec.reverse_arg(), "[::1]:19000:127.0.0.1:8700");
    }

    #[test]
    fn rejects_empty_agent_socket() {
        let cli = ForwardCliOptions {
            host: Some("alice@relay.example.com".into()),
            remote_port: Some(18700),
            agent_socket: Some(PathBuf::from("")),
            ..Default::default()
        };
        let err = resolve_forward_spec(sa("127.0.0.1:8700"), &cli, None, true).unwrap_err();
        assert!(err.contains("agent_socket"), "{err}");
    }

    #[test]
    fn build_ssh_command_sets_auth_sock_when_configured() {
        let spec = ForwardSpec {
            host: "alice@relay.example.com".into(),
            remote_bind: "127.0.0.1".into(),
            remote_port: 18700,
            local_host: "127.0.0.1".into(),
            local_port: 8700,
            ssh_port: None,
            identity_file: None,
            agent_socket: Some(PathBuf::from("/run/user/1000/ssh-agent.sock")),
            proxy: None,
        };
        let cmd = build_ssh_command(&spec);
        let auth_sock = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| *k == "SSH_AUTH_SOCK")
            .and_then(|(_, v)| v)
            .and_then(|v| v.to_str());
        assert_eq!(auth_sock, Some("/run/user/1000/ssh-agent.sock"));
    }

    #[test]
    fn build_ssh_args_includes_safety_options_and_separator() {
        let spec = ForwardSpec {
            host: "alice@relay.example.com".into(),
            remote_bind: "127.0.0.1".into(),
            remote_port: 18700,
            local_host: "127.0.0.1".into(),
            local_port: 8700,
            ssh_port: Some(2222),
            identity_file: Some(PathBuf::from("/home/alice/.ssh/relay")),
            agent_socket: None,
            proxy: None,
        };
        let args = build_ssh_args(&spec);
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"ExitOnForwardFailure=yes".to_string()));
        assert!(args.contains(&"ConnectTimeout=15".to_string()));
        assert!(args.contains(&"TCPKeepAlive=yes".to_string()));
        assert!(args.contains(&"ServerAliveInterval=30".to_string()));
        assert!(args.contains(&"ServerAliveCountMax=3".to_string()));
        assert!(args.contains(&"ControlMaster=no".to_string()));
        assert!(args.contains(&"ControlPath=none".to_string()));
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"2222".to_string()));
        assert!(args.contains(&"-i".to_string()));
        assert!(args.contains(&"-R".to_string()));
        assert!(args.contains(&"127.0.0.1:18700:127.0.0.1:8700".to_string()));
        assert_eq!(&args[args.len() - 2..], ["--", "alice@relay.example.com"]);
    }

    #[test]
    fn a_proxy_of_its_own_comes_before_the_one_in_the_ssh_configuration() {
        let cfg = WebForwardConfig {
            enabled: true,
            host: Some("relay".into()),
            remote_port: Some(1),
            proxy: Some("socks5://u:secret@127.0.0.1:1080".into()),
            ..Default::default()
        };
        let resolve = |cli: &ForwardCliOptions| {
            resolve_forward_spec(sa("127.0.0.1:8765"), cli, Some(&cfg), true)
        };
        let spec = resolve(&ForwardCliOptions::default()).unwrap().unwrap();
        let args = build_ssh_args(&spec).join(" ");
        assert!(args.contains("ProxyCommand=") && !args.contains("secret"), "{args}");
        let none = ForwardCliOptions { proxy: Some("none".into()), ..Default::default() };
        let args = build_ssh_args(&resolve(&none).unwrap().unwrap()).join(" ");
        assert!(args.contains("ProxyCommand=none"), "{args}");
        let bad = ForwardCliOptions { proxy: Some("ftp://x".into()), ..Default::default() };
        assert!(resolve(&bad).unwrap_err().contains("proxy"));
    }

    #[test]
    fn waits_grow_to_eight_seconds_and_start_again_once_the_tunnel_was_up() {
        let mut waits = Vec::new();
        for was_up in [false, false, false, false, true, false] {
            waits.push(next_backoff(waits.last().copied(), was_up));
        }
        assert_eq!(waits.iter().map(Duration::as_secs).collect::<Vec<_>>(), [2, 4, 8, 8, 2, 4]);
    }

    #[test]
    fn sleep_is_time_that_only_the_wall_clock_saw() {
        let s = Duration::from_secs;
        assert!(was_asleep(s(1), s(60)));
        assert!(!was_asleep(s(1), s(2)));
        assert!(!was_asleep(s(30), s(1)), "the wall clock was set back");
    }

    #[cfg(unix)]
    fn script(text: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", text]).stdin(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
        cmd
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_attempt_ends_with_its_ssh_even_if_a_helper_goes_on() {
        let stop = CancellationToken::new();
        let began = Instant::now();
        let ssh =
            script("echo 'debug1: remote forward success for: listen 1' >&2; sleep 30 & exit 255");
        let end = attempt(ssh, &stop, std::future::pending()).await;
        assert!(end.was_up && matches!(end.why, Why::Exited(_)));
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
        let refused = script("echo 'debug1: Connecting' >&2; echo refused >&2; exit 255");
        assert!(!attempt(refused, &stop, std::future::pending()).await.was_up);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_tunnel_is_replaced_at_once_after_sleep() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("starts");
        let text = format!("echo start >> {}; exec sleep 60", log.display());
        let naps = std::sync::atomic::AtomicUsize::new(0);
        let stop = CancellationToken::new();
        let starts = || std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        let slept = || {
            let first = naps.fetch_add(1, Ordering::Relaxed) == 0;
            async move {
                if !first {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        };
        let watch = async {
            let began = Instant::now();
            while starts() < 2 && began.elapsed() < Duration::from_secs(10) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            stop.cancel();
            began.elapsed()
        };
        let ((), took) = tokio::join!(keep_up("t", || script(&text), &stop, slept), watch);
        assert_eq!(starts(), 2);
        assert!(took < Duration::from_secs(2), "it waited: {took:?}");
    }
}
