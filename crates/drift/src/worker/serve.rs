//! The confined worker's main loop: the agent, and the link to the supervisor.

use std::sync::Arc;

use drift_core::agent_link::AgentLink;
use drift_link::tls::connector_trusting_only;
use drift_link::{WorkerClient, WorkerConfig, WorkerError};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::{Ready, WorkerArgs, WorkerStartError};
use crate::agent_link::InProcessLink;

pub(super) fn run(args: WorkerArgs, ready: Ready) -> Result<(), WorkerStartError> {
    // Built only now, after confinement: threads started earlier would not be confined.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(16 * 1024 * 1024)
        .build()
        .map_err(|e| {
            WorkerStartError::Runtime(format!("could not start the async runtime: {e}"))
        })?;
    runtime.block_on(serve(args, ready))
}

async fn serve(args: WorkerArgs, ready: Ready) -> Result<(), WorkerStartError> {
    let cli = <crate::AcpArgs as clap::Parser>::parse_from(["drift"]);
    let server = crate::build_acp_server(&cli, &ready.config, true)
        .await
        .map_err(|e| WorkerStartError::Runtime(format!("could not build the agent: {e}")))?;
    let link = Arc::new(InProcessLink::new(server.state().clone()));

    let tls = connector_trusting_only(&ready.ca_pem, &args.ca)
        .map_err(|e| WorkerStartError::Runtime(format!("the CA file: {e}")))?;
    let client = Arc::new(WorkerClient::new(WorkerConfig {
        address: ready.supervisor.to_string(),
        server_name: Some(ready.server_name.clone()),
        secret: ready.secret,
        tls,
        timings: drift_link::protocol::LinkTimings::default(),
    }));

    let stop = CancellationToken::new();
    spawn_signal_handler(stop.clone());
    spawn_busy_reporter(Arc::clone(&client), server.state().clone(), stop.clone());
    info!("worker for {} serving from {}", args.user, ready.volume.display());

    let owner = Arc::new(args.user.clone());
    let opener = Arc::clone(&client);
    let end = Arc::clone(&client)
        .run_forever(stop, move |channel| {
            let (client, link, owner) =
                (Arc::clone(&opener), Arc::clone(&link), Arc::clone(&owner));
            async move {
                tokio::spawn(async move {
                    serve_connection(&client, link.as_ref(), &owner, channel).await
                });
            }
        })
        .await;
    match end {
        WorkerError::Shutdown => Ok(()),
        other => Err(WorkerStartError::Runtime(other.to_string())),
    }
}

/// One browser connection: open its data socket, and run the agent over it until either side ends.
async fn serve_connection(
    client: &WorkerClient,
    link: &dyn AgentLink,
    owner: &str,
    channel: drift_link::protocol::ChannelId,
) {
    let (sink, stream) = match client.open_data(&channel).await {
        Ok(io) => io,
        Err(e) => return warn!("could not open the data socket: {e}"),
    };
    let mut conn = match link.open(Some(owner)).await {
        Ok(c) => c,
        Err(e) => return warn!("could not open the agent connection: {e}"),
    };
    if let Err(e) = conn.run(sink, stream).await {
        info!("connection ended: {e}");
    }
    conn.close().await;
}

/// Keeps the supervisor told what the agent is doing, so its idle reaper never stops a worker that
/// is mid-turn, running a task, or waiting on a wakeup.
fn spawn_busy_reporter(
    client: Arc<WorkerClient>,
    state: crate::acp_server::ServerState,
    stop: CancellationToken,
) {
    tokio::spawn(async move {
        let sample = || {
            let state = state.clone();
            async move { super::busy::snapshot(&state).await }
        };
        super::busy::run_reporter(
            sample,
            |busy| client.report_busy(busy),
            super::busy::SAMPLE_INTERVAL,
            stop,
        )
        .await;
    });
}

/// SIGTERM and SIGINT ask the worker to stop; it then finishes by returning from `run_forever`.
fn spawn_signal_handler(stop: CancellationToken) {
    use tokio::signal::unix::{SignalKind, signal};
    tokio::spawn(async move {
        let (Ok(mut term), Ok(mut int)) =
            (signal(SignalKind::terminate()), signal(SignalKind::interrupt()))
        else {
            return warn!("could not install signal handlers");
        };
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        stop.cancel();
    });
}
