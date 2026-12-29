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
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const STABLE_UPTIME: Duration = Duration::from_secs(60);

/// CLI overrides for outbound SSH reverse port forwarding.
#[derive(Debug, Clone, Default)]
pub struct ForwardCliOptions {
    pub host: Option<String>,
    pub remote_port: Option<u16>,
    pub remote_bind: Option<String>,
    pub ssh_port: Option<u16>,
    pub identity_file: Option<PathBuf>,
    pub agent_socket: Option<PathBuf>,
}

impl ForwardCliOptions {
    pub fn any_set(&self) -> bool {
        self.host.is_some()
            || self.remote_port.is_some()
            || self.remote_bind.is_some()
            || self.ssh_port.is_some()
            || self.identity_file.is_some()
            || self.agent_socket.is_some()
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
    ];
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

/// Computes the reconnect delay after an `ssh` process exits.
///
/// Resets back to [`INITIAL_BACKOFF`] if the tunnel stayed healthy for at least
/// [`STABLE_UPTIME`].
pub fn next_backoff(current: Duration, ran_for: Duration) -> Duration {
    if ran_for >= STABLE_UPTIME {
        INITIAL_BACKOFF
    } else {
        current.saturating_mul(2).min(MAX_BACKOFF)
    }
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
    cmd
}

/// Runs the outbound SSH reverse tunnel until `stop` is cancelled, reconnecting
/// with exponential backoff on disconnect.
pub async fn run(spec: ForwardSpec, stop: CancellationToken) {
    let mut backoff = INITIAL_BACKOFF;

    loop {
        if stop.is_cancelled() {
            return;
        }

        info!(
            "Starting SSH reverse port forward: {}:{} -> {}:{} via {}",
            bracket_if_ipv6(&spec.remote_bind),
            spec.remote_port,
            bracket_if_ipv6(&spec.local_host),
            spec.local_port,
            spec.host,
        );

        let started = Instant::now();
        let mut child = match build_ssh_command(&spec).spawn() {
            Ok(child) => child,
            Err(e) => {
                warn!("Failed to spawn ssh for port forward: {e}");
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = next_backoff(backoff, started.elapsed());
                continue;
            }
        };

        let stderr_task = child.stderr.take().map(|stderr| {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        warn!("ssh forward: {trimmed}");
                    }
                }
            })
        });

        let wait_result = tokio::select! {
            _ = stop.cancelled() => {
                let _ = child.kill().await;
                if let Some(task) = stderr_task {
                    task.abort();
                }
                info!("Stopped SSH reverse port forward to {}", spec.host);
                return;
            }
            status = child.wait() => status,
        };

        if let Some(task) = stderr_task {
            let _ = task.await;
        }

        let ran_for = started.elapsed();
        match wait_result {
            Ok(status) => {
                warn!("SSH reverse port forward exited ({status}); reconnecting in {backoff:?}")
            }
            Err(e) => warn!("Error waiting on ssh port forward: {e}; reconnecting in {backoff:?}"),
        }

        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = next_backoff(backoff, ran_for);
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
        };
        let cli = ForwardCliOptions {
            host: Some("cli@relay".into()),
            remote_port: Some(19000),
            remote_bind: Some("::1".into()),
            ssh_port: None,
            identity_file: None,
            agent_socket: Some(PathBuf::from("/tmp/cli_agent.sock")),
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
    fn backoff_doubles_and_resets_after_stable_uptime() {
        assert_eq!(
            next_backoff(Duration::from_secs(2), Duration::from_secs(5)),
            Duration::from_secs(4)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(40), Duration::from_secs(5)),
            Duration::from_secs(60)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(32), Duration::from_secs(60)),
            Duration::from_secs(2)
        );
    }
}
