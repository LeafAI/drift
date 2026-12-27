//! `drift supervisor`: terminate browsers, pipe each to its user's worker.

use std::sync::Arc;

use drift_link::protocol::LinkTimings;

use super::args::SupervisorArgs;
use super::link::{self, LinkConfig, LinkSetupError};

#[derive(Debug, thiserror::Error)]
pub(crate) enum SupervisorError {
    #[error("configuration: {0}")]
    Config(String),
    #[error(transparent)]
    Link(#[from] LinkSetupError),
    #[error("the browser listener failed: {0}")]
    Serve(String),
    #[error("the policy {path}: {detail}")]
    Policy { path: String, detail: String },
    #[error("cannot open the audit log {path}: {source}")]
    Audit { path: String, source: std::io::Error },
}

/// Reads the policy file. Unlike a worker, the supervisor does not insist that the file be
/// unwritable by its own process: it is the party that owns the policy, and the file is the
/// operator's. It does insist that the policy parses and is something this version can enforce.
pub(crate) fn load_policy(
    path: &std::path::Path,
) -> Result<drift_core::WorkerPolicy, SupervisorError> {
    let fail =
        |detail: String| SupervisorError::Policy { path: path.display().to_string(), detail };
    let text = std::fs::read_to_string(path).map_err(|e| fail(e.to_string()))?;
    drift_core::WorkerPolicy::from_yaml(&text).map_err(|e| fail(e.to_string()))
}

/// The names the supervisor's worker-facing certificate is valid for: those given, plus the worker
/// listen address when it is a concrete IP (so connecting to it by address verifies).
pub(crate) fn worker_cert_names(args: &SupervisorArgs) -> Vec<String> {
    let mut names = args.worker_names.clone();
    if !args.worker_listen.ip().is_unspecified() {
        names.push(args.worker_listen.ip().to_string());
    }
    names
}

/// The names for the worker-facing certificate, or why there are none: a certificate with no name
/// verifies for nobody, so a wildcard bind address needs `--worker-name`.
pub(crate) fn require_cert_names(args: &SupervisorArgs) -> Result<Vec<String>, SupervisorError> {
    let names = worker_cert_names(args);
    if names.is_empty() {
        return Err(SupervisorError::Config(
            "--worker-listen is a wildcard address, so name the supervisor with --worker-name \
             (the name workers will connect to); the certificate needs one"
                .into(),
        ));
    }
    Ok(names)
}

pub(crate) async fn run(args: SupervisorArgs) -> Result<(), SupervisorError> {
    let names = require_cert_names(&args)?;
    let policy = load_policy(&args.policy)?;
    let cfg = crate::vault::load_config(crate::vault::NoTerminal::Wait)
        .map_err(|e| SupervisorError::Config(e.to_string()))?;
    let browser = crate::BrowserOptions {
        tls_cert: args.tls_cert.as_ref(),
        tls_key: args.tls_key.as_ref(),
        tls_self_signed: args.tls_self_signed,
        tls_name: &args.tls_name,
        trust_proxy: &args.trust_proxy,
        allow_origin: &args.allow_origin,
        listen_secret: None,
    };
    // Built before anything binds a port, so an unsafe exposure is refused first.
    let options = crate::build_browser_serve_options(args.listen, &browser, &cfg)
        .map_err(SupervisorError::Config)?;

    // Opened before anything binds: a log that can never be written is a start-up error, not a
    // line in a log nobody reads.
    let audit: Arc<dyn drift_link::AuditSink> = match &args.audit_log {
        Some(path) => Arc::new(super::audit::FileAudit::open(path).map_err(|source| {
            SupervisorError::Audit { path: path.display().to_string(), source }
        })?),
        None => Arc::new(drift_link::NoAudit),
    };
    let endpoint = link::start(
        LinkConfig {
            listen: args.worker_listen,
            names,
            ca_dir: args.ca_dir.clone(),
            registry: args.registry.clone(),
        },
        LinkTimings::default(),
        audit,
    )
    .await?;
    tracing::info!(
        "supervisor: browsers on {}, workers on {}; give workers {}/ca.pem",
        args.listen,
        endpoint.local_addr,
        args.ca_dir.display()
    );

    let filter = Arc::new(super::filter::PolicyFilter::new(policy));
    let remote: Arc<dyn drift_core::agent_link::AgentLink> =
        Arc::new(drift_link::RemoteLink::with_filter(endpoint.supervisor.clone(), filter));
    crate::acp_ws::serve(options, remote).await.map_err(|e| SupervisorError::Serve(e.to_string()))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn args(extra: &[&str]) -> SupervisorArgs {
        let mut v = vec![
            "supervisor",
            "--listen",
            "127.0.0.1:8443",
            "--ca-dir",
            "/c",
            "--registry",
            "/r",
            "--policy",
            "/p",
        ];
        v.extend_from_slice(extra);
        SupervisorArgs::try_parse_from(v).unwrap()
    }

    #[test]
    fn a_policy_that_is_missing_or_unusable_is_refused_before_anything_starts() {
        let d = tempfile::tempdir().unwrap();
        let w = |name: &str, body: &str| {
            let p = d.path().join(name);
            std::fs::write(&p, body).unwrap();
            p
        };
        assert!(load_policy(&d.path().join("missing")).is_err());
        assert!(load_policy(&w("junk", "disabled_tools: [unclosed")).is_err());
        assert!(load_policy(&w("typo", "disabled_tool: [delegate]\n")).is_err());
        assert!(
            load_policy(&w("promise", "allow_always: false\n")).is_err(),
            "cannot promise what is not enforced"
        );
        let ok = load_policy(&w("ok", "permitted_modes: [enforce]\ndisable_shell_escape: true\n"))
            .unwrap();
        assert!(ok.disable_shell_escape);
        // Unlike a worker, the supervisor accepts a policy file it could itself rewrite.
        assert!(std::fs::OpenOptions::new().write(true).open(d.path().join("ok")).is_ok());
    }

    #[test]
    fn a_concrete_worker_address_names_the_certificate_and_given_names_come_first() {
        let a = args(&["--worker-listen", "10.0.0.5:8444", "--worker-name", "sup.internal"]);
        assert_eq!(worker_cert_names(&a), ["sup.internal", "10.0.0.5"]);
    }

    #[test]
    fn a_wildcard_worker_address_without_a_name_is_refused_before_anything_starts() {
        let a = args(&["--worker-listen", "0.0.0.0:8444"]);
        let e = require_cert_names(&a).unwrap_err().to_string();
        assert!(e.contains("--worker-name"), "{e}");
        assert!(
            require_cert_names(&args(&["--worker-listen", "0.0.0.0:8444", "--worker-name", "s"]))
                .is_ok()
        );
        assert!(require_cert_names(&args(&["--worker-listen", "127.0.0.1:8444"])).is_ok());
    }

    #[test]
    fn a_wildcard_worker_address_adds_no_name_so_one_must_be_given() {
        let a = args(&["--worker-listen", "0.0.0.0:8444"]);
        assert!(worker_cert_names(&a).is_empty());
        let a = args(&["--worker-listen", "0.0.0.0:8444", "--worker-name", "sup.internal"]);
        assert_eq!(worker_cert_names(&a), ["sup.internal"]);
    }
}
