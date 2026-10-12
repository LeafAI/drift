//! `drift worker`: the per-user agent process of a multi-user deployment.
//!
//! It runs the same agent as `drift acp`, but is reached only through a supervisor: it dials out,
//! and serves a connection each time the supervisor says a browser has arrived. It runs in two
//! stages, both before any thread exists, because confinement covers only threads that start after
//! it:
//!
//! 1. **Launch** - whatever environment the launcher left is discarded: the process re-executes
//!    itself with one built from an allow-list ([`env`]), so nothing inherited by accident reaches
//!    the programs the agent starts.
//! 2. **Prepare, confine, serve** - read what lies outside the volume (secret, CA, policy), refuse
//!    to run unless the policy is unmodifiable and the secret private, confine the process
//!    ([`drift_confine`]), and only then start the async runtime and the agent.
//!
//! Every refusal to start exits with [`EXIT_REFUSED`] so a launcher can tell "this worker must not
//! run as configured" from "this worker crashed" and not restart-loop on the former.

mod args;
mod busy;
mod env;
mod prepare;
mod serve;

pub(crate) use args::WorkerArgs;

use std::os::unix::process::CommandExt;
use std::path::Path;

use drift_core::WorkerPolicy;

use self::args::Confinement;
use self::prepare::PrepareError;

/// The worker was configured so that it must not run.
pub(crate) const EXIT_REFUSED: i32 = 2;
/// The worker ran and failed.
pub(crate) const EXIT_FAILED: i32 = 1;

#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkerStartError {
    #[error(transparent)]
    Prepare(#[from] PrepareError),
    #[error("--{0}")]
    Args(String),
    #[error("the policy: {0}")]
    Policy(String),
    #[error("could not start with a clean environment: {0}")]
    Reexec(std::io::Error),
    #[error("confinement: {0}")]
    Confine(String),
    #[error("could not change into the volume {path}: {source}")]
    Chdir { path: String, source: std::io::Error },
    #[error("configuration: {0}")]
    Config(String),
    #[error("{0}")]
    Runtime(String),
}

impl WorkerStartError {
    /// Whether this is the operator's configuration being unacceptable, as opposed to a failure of
    /// something that was working.
    pub(crate) fn is_refusal(&self) -> bool {
        !matches!(self, Self::Runtime(_) | Self::Reexec(_))
    }
}

/// Runs the worker if this invocation asked for it. `None` for any other command.
///
/// Called first thing in `main`, before the async runtime exists.
pub(crate) fn run_if_requested(args: Option<WorkerArgs>) -> Option<i32> {
    let args = args?;
    Some(match run(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("drift worker: {e}");
            if e.is_refusal() { EXIT_REFUSED } else { EXIT_FAILED }
        }
    })
}

fn run(args: WorkerArgs) -> Result<(), WorkerStartError> {
    args.validate().map_err(WorkerStartError::Args)?;
    let volume = prepare::check_volume(&args.volume)?;
    if !args.stage2 {
        return Err(relaunch_clean(&volume));
    }
    let leftovers = prepare::dirty_variables(
        std::env::vars_os().collect::<Vec<_>>().iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())),
        &volume,
    );
    if !leftovers.is_empty() {
        return Err(PrepareError::DirtyEnvironment { names: leftovers.join(", ") }.into());
    }
    std::env::set_current_dir(&volume)
        .map_err(|source| WorkerStartError::Chdir { path: volume.display().to_string(), source })?;

    let ready = prepare_everything(&args, &volume)?;
    confine(&args, &ready.plan)?;
    serve::run(args, ready)
}

/// Everything read or decided before confinement.
pub(crate) struct Ready {
    pub volume: std::path::PathBuf,
    pub secret: drift_link::secret::WorkerSecret,
    pub ca_pem: String,
    pub config: crate::config::DriftConfig,
    pub supervisor: std::net::SocketAddr,
    pub server_name: String,
    pub plan: drift_confine::Plan,
}

fn prepare_everything(args: &WorkerArgs, volume: &Path) -> Result<Ready, WorkerStartError> {
    let (supervisor, host) = prepare::resolve_supervisor(&args.supervisor)?;
    let plan = prepare::build_plan(
        volume,
        supervisor.port(),
        &args.allow_connect_port,
        &args.allow_read,
        args.confinement,
    );

    // The agent must not be able to read the secret, rewrite the policy, or swap the CA for its
    // own; so none of them may lie anywhere the agent is allowed to go.
    for (what, path) in [
        ("the secret file", &args.secret_file),
        ("the CA file", &args.ca),
        ("the policy file", &args.policy),
    ] {
        prepare::ensure_outside(what, path, &plan)?;
    }
    let secret = prepare::read_secret(&args.secret_file)?;
    let ca_pem = prepare::read_text("the CA file", &args.ca)?;
    let policy = WorkerPolicy::load_file(&args.policy)
        .map_err(|e| WorkerStartError::Policy(e.to_string()))?;

    let mut config =
        crate::config::DriftConfig::load().map_err(|e| WorkerStartError::Config(e.to_string()))?;
    policy
        .check_default_mode(config.permission_mode().wire_id())
        .map_err(|e| WorkerStartError::Policy(e.to_string()))?;
    config.worker_policy = Some(std::sync::Arc::new(policy.clone()));

    let server_name = args.server_name.clone().unwrap_or(host);
    Ok(Ready {
        volume: volume.to_path_buf(),
        secret,
        ca_pem,
        config,
        supervisor,
        server_name,
        plan,
    })
}

fn confine(args: &WorkerArgs, plan: &drift_confine::Plan) -> Result<(), WorkerStartError> {
    if args.confinement == Confinement::Off {
        eprintln!(
            "drift worker: WARNING: confinement is off; the agent can reach everything this user can"
        );
        return Ok(());
    }
    let achieved =
        drift_confine::apply(plan).map_err(|e| WorkerStartError::Confine(e.to_string()))?;
    eprintln!("drift worker: confined: {achieved:?}");
    Ok(())
}

/// Re-executes this program with a clean environment. Only returns on failure.
fn relaunch_clean(volume: &Path) -> WorkerStartError {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return WorkerStartError::Reexec(e),
    };
    let clean = env::clean_env(std::env::vars_os(), volume);
    let mut argv: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    argv.push("--stage2".into());
    let err = std::process::Command::new(exe).args(argv).env_clear().envs(clean).exec();
    WorkerStartError::Reexec(err)
}
