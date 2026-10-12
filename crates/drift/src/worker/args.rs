//! Command line of `drift worker`.

use std::path::PathBuf;

use clap::{Parser, ValueEnum};

/// How hard the worker confines itself before it touches anything the user controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Confinement {
    /// Landlock (files and TCP), seccomp, no_new_privs, non-dumpable, no capabilities. Refuses to
    /// start if the kernel cannot do all of it.
    Strict,
    /// As `strict`, but a kernel that cannot restrict TCP (before Linux 6.7) is accepted. The
    /// worker can then reach any TCP port; use only where the network is limited from outside.
    FilesOnly,
    /// No confinement at all. For development and tests on a machine that cannot confine.
    Off,
}

/// The per-user agent process of a multi-user deployment.
///
/// It dials out to the supervisor, and serves that user's agent over the connections the supervisor
/// asks for. It has no listening port.
#[derive(Parser, Debug, Clone)]
pub(crate) struct WorkerArgs {
    /// Where the supervisor's worker endpoint is, as `host:port`. The host is resolved once, before
    /// confinement, because a confined worker cannot make DNS queries.
    #[arg(long, value_name = "HOST:PORT")]
    pub supervisor: String,

    /// The name in the supervisor's certificate, when it differs from the host in `--supervisor`.
    #[arg(long, value_name = "NAME")]
    pub server_name: Option<String>,

    /// PEM file with the CA certificate the supervisor's certificate must chain to. Nothing else is
    /// trusted.
    #[arg(long, value_name = "FILE")]
    pub ca: PathBuf,

    /// File holding this worker's secret. Never an environment variable or argument: those are
    /// inherited by every program the agent starts. Must not be readable by group or others.
    #[arg(long, value_name = "FILE")]
    pub secret_file: PathBuf,

    /// The policy file the supervisor wrote. Required, and it must be unmodifiable by this process
    /// (mount it read-only); the worker refuses to run otherwise.
    #[arg(long, value_name = "FILE")]
    pub policy: PathBuf,

    /// The user's volume: the worker's HOME, working directory, and the only place it may write.
    #[arg(long, value_name = "DIR")]
    pub volume: PathBuf,

    /// The user this worker serves. Every connection it accepts belongs to this user.
    #[arg(long, value_name = "NAME")]
    pub user: String,

    /// How strongly to confine the worker.
    #[arg(long, value_enum, default_value = "strict")]
    pub confinement: Confinement,

    /// An extra directory the agent may read (a toolchain under /opt, say). Repeatable.
    #[arg(long = "allow-read", value_name = "DIR")]
    pub allow_read: Vec<PathBuf>,

    /// An extra TCP port on which the agent may connect, on any address. Repeatable.
    #[arg(long = "allow-connect-port", value_name = "PORT")]
    pub allow_connect_port: Vec<u16>,

    /// Internal: this process was re-executed with a clean environment.
    #[arg(long, hide = true)]
    pub stage2: bool,
}

impl WorkerArgs {
    /// Checks what can be checked without touching the filesystem.
    pub(crate) fn validate(&self) -> Result<(), String> {
        let user = self.user.as_str();
        if user.is_empty() || user.len() > 128 || user.chars().any(char::is_control) {
            return Err("--user must be 1 to 128 characters with no control characters".into());
        }
        if !self.supervisor.contains(':') {
            return Err(format!("--supervisor {:?} must be host:port", self.supervisor));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(extra: &[&str]) -> Result<WorkerArgs, clap::Error> {
        let mut v = vec![
            "worker",
            "--supervisor",
            "sup.internal:8443",
            "--ca",
            "/etc/ca.pem",
            "--secret-file",
            "/run/secret",
            "--policy",
            "/etc/policy.yaml",
            "--volume",
            "/home/alice",
            "--user",
            "alice",
        ];
        v.extend_from_slice(extra);
        WorkerArgs::try_parse_from(v)
    }

    #[test]
    fn confinement_defaults_to_strict() {
        assert_eq!(parse(&[]).unwrap().confinement, Confinement::Strict);
    }

    #[test]
    fn every_required_option_is_required() {
        for missing in ["--supervisor", "--ca", "--secret-file", "--policy", "--volume", "--user"] {
            let all = [
                ("--supervisor", "a:1"),
                ("--ca", "c"),
                ("--secret-file", "s"),
                ("--policy", "p"),
                ("--volume", "v"),
                ("--user", "u"),
            ];
            let mut argv = vec!["worker".to_string()];
            for (k, v) in all.iter().filter(|(k, _)| *k != missing) {
                argv.push((*k).into());
                argv.push((*v).into());
            }
            assert!(WorkerArgs::try_parse_from(argv).is_err(), "{missing} must be required");
        }
    }

    #[test]
    fn a_secret_cannot_be_given_as_an_argument_or_environment() {
        assert!(parse(&["--secret", "abc"]).is_err());
    }

    #[test]
    fn user_and_address_are_validated() {
        for bad in ["", "a\nb", &"x".repeat(129)] {
            let mut a = parse(&[]).unwrap();
            a.user = bad.to_string();
            assert!(a.validate().is_err(), "{bad:?}");
        }
        let mut a = parse(&[]).unwrap();
        a.supervisor = "no-port".into();
        assert!(a.validate().is_err());
        assert!(parse(&[]).unwrap().validate().is_ok());
    }

    #[test]
    fn extra_reads_and_ports_repeat() {
        let a = parse(&[
            "--allow-read",
            "/opt/a",
            "--allow-read",
            "/opt/b",
            "--allow-connect-port",
            "9000",
            "--allow-connect-port",
            "9001",
        ])
        .unwrap();
        assert_eq!(a.allow_read.len(), 2);
        assert_eq!(a.allow_connect_port, [9000, 9001]);
    }
}
