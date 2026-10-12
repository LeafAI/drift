//! Command line of `drift supervisor` and `drift workers`.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// Serves browsers and routes each one to its user's worker; runs no agent of its own.
///
/// Browser-facing options (TLS, trusted proxies, origins, login) are the same as `drift acp
/// --listen`, and the same safety rules apply: nothing is exposed beyond loopback without TLS (or a
/// declared TLS-terminating proxy) and authentication.
#[derive(Parser, Debug, Clone)]
pub(crate) struct SupervisorArgs {
    /// Where browsers connect (HTTPS/WSS), e.g. 0.0.0.0:8443.
    #[arg(long, value_name = "ADDR")]
    pub listen: SocketAddr,

    /// Where workers connect (always TLS, always with a worker secret).
    #[arg(long, value_name = "ADDR")]
    pub worker_listen: SocketAddr,

    /// A name workers will check the supervisor's certificate for. Repeatable. The worker listen
    /// address is always included when it is a concrete IP.
    #[arg(long = "worker-name", value_name = "NAME", value_delimiter = ',')]
    pub worker_names: Vec<String>,

    /// Directory for the worker CA (`ca.pem`, `ca.key`); created on first start. Give workers
    /// `ca.pem`; keep `ca.key` here and nowhere else.
    #[arg(long, value_name = "DIR")]
    pub ca_dir: PathBuf,

    /// The worker registry (which users have a worker, and a digest of each secret). Managed with
    /// `drift workers`; re-read while running.
    #[arg(long, value_name = "FILE")]
    pub registry: PathBuf,

    /// The policy workers run under (the same file each worker is given with `--policy`). The
    /// supervisor enforces it too: it refuses forbidden requests before they reach a worker, and
    /// stops a worker that announces something the policy forbids. Required: a supervisor with no
    /// policy of its own would be a pipe, and a multi-user deployment must not be one.
    #[arg(long, value_name = "FILE")]
    pub policy: PathBuf,

    /// Where to append the audit trail: one JSON object per line recording who connected, what was
    /// refused and why, and every change to who has a worker - never what anyone said. Created
    /// owner-only. Optional, but a multi-user deployment should have one.
    #[arg(long, value_name = "FILE")]
    pub audit_log: Option<PathBuf>,

    /// PEM certificate chain for browsers (`wss://`). Requires `--tls-key`.
    #[arg(long, value_name = "FILE", requires = "tls_key", conflicts_with = "tls_self_signed")]
    pub tls_cert: Option<PathBuf>,

    /// PEM private key matching `--tls-cert`.
    #[arg(long, value_name = "FILE", requires = "tls_cert")]
    pub tls_key: Option<PathBuf>,

    /// Serve browsers over a self-signed certificate drift generates once and reuses.
    #[arg(long)]
    pub tls_self_signed: bool,

    /// Extra names for the `--tls-self-signed` certificate.
    #[arg(long, value_name = "NAME", value_delimiter = ',', requires = "tls_self_signed")]
    pub tls_name: Vec<String>,

    /// CIDRs of reverse proxies whose `X-Forwarded-*` headers are believed.
    #[arg(long, value_name = "CIDR", value_delimiter = ',')]
    pub trust_proxy: Vec<String>,

    /// Allowed `Origin` values for browser WebSocket connections.
    #[arg(long, value_name = "ORIGIN", value_delimiter = ',')]
    pub allow_origin: Vec<String>,
}

/// Manage the users who have a worker.
#[derive(Parser, Debug, Clone)]
pub(crate) struct WorkersArgs {
    /// The worker registry file.
    #[arg(long, value_name = "FILE")]
    pub registry: PathBuf,

    #[command(subcommand)]
    pub command: WorkersCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum WorkersCommand {
    /// Register a user and print the worker secret to stdout (the only time it is shown). Write it
    /// to a file readable only by that user's worker.
    Add { user: String },
    /// Replace a user's worker secret and print the new one. The old one stops working.
    Rotate { user: String },
    /// Forget a user's worker; its connection ends.
    Remove { user: String },
    /// List registered users (never secrets).
    List,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sup(extra: &[&str]) -> Result<SupervisorArgs, clap::Error> {
        let mut v = vec![
            "supervisor",
            "--listen",
            "127.0.0.1:8443",
            "--worker-listen",
            "127.0.0.1:8444",
            "--ca-dir",
            "/var/lib/drift/ca",
            "--registry",
            "/var/lib/drift/workers.yaml",
            "--policy",
            "/etc/drift/policy.yaml",
        ];
        v.extend_from_slice(extra);
        SupervisorArgs::try_parse_from(v)
    }

    #[test]
    fn the_required_options_are_required() {
        assert!(sup(&[]).is_ok());
        for missing in ["--listen", "--worker-listen", "--ca-dir", "--registry", "--policy"] {
            let all = [
                ("--listen", "127.0.0.1:1"),
                ("--worker-listen", "127.0.0.1:2"),
                ("--ca-dir", "c"),
                ("--registry", "r"),
                ("--policy", "p"),
            ];
            let mut argv = vec!["supervisor".to_string()];
            for (k, v) in all.iter().filter(|(k, _)| *k != missing) {
                argv.extend([(*k).to_string(), (*v).to_string()]);
            }
            assert!(SupervisorArgs::try_parse_from(argv).is_err(), "{missing}");
        }
    }

    #[test]
    fn tls_cert_and_key_come_together_and_exclude_self_signed() {
        assert!(sup(&["--tls-cert", "c"]).is_err());
        assert!(sup(&["--tls-key", "k"]).is_err());
        assert!(sup(&["--tls-cert", "c", "--tls-key", "k"]).is_ok());
        assert!(sup(&["--tls-cert", "c", "--tls-key", "k", "--tls-self-signed"]).is_err());
        assert!(sup(&["--tls-name", "x"]).is_err(), "names need --tls-self-signed");
    }

    #[test]
    fn list_options_split_on_commas() {
        let a =
            sup(&["--worker-name", "a.internal,b.internal", "--trust-proxy", "10.0.0.0/8,::1/128"])
                .unwrap();
        assert_eq!(a.worker_names, ["a.internal", "b.internal"]);
        assert_eq!(a.trust_proxy.len(), 2);
    }

    #[test]
    fn a_workers_command_needs_a_registry_and_a_user_where_one_is_meant() {
        let ok =
            WorkersArgs::try_parse_from(["workers", "--registry", "r", "add", "alice"]).unwrap();
        assert!(matches!(ok.command, WorkersCommand::Add { ref user } if user == "alice"));
        assert!(WorkersArgs::try_parse_from(["workers", "add", "alice"]).is_err());
        assert!(WorkersArgs::try_parse_from(["workers", "--registry", "r", "add"]).is_err());
        assert!(WorkersArgs::try_parse_from(["workers", "--registry", "r", "list"]).is_ok());
        // It belongs before the subcommand, so a user name can never be mistaken for it.
        assert!(WorkersArgs::try_parse_from(["workers", "list", "--registry", "r"]).is_err());
    }
}
