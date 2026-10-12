//! The supervisor's link to its workers: a private CA, a listener for workers, and a registry that
//! is re-read while running so a rotated or removed secret takes effect without a restart.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use drift_link::protocol::LinkTimings;
use drift_link::tls::{PrivateCa, TlsError};
use drift_link::{ListenerHandle, RemoteLink, Supervisor, UserId};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::registry::{Registry, RegistryError};

/// How often the registry file is re-read.
pub(crate) const REGISTRY_POLL: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub(crate) enum LinkSetupError {
    #[error("the worker CA: {0}")]
    Ca(#[from] TlsError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
    #[error("cannot listen for workers on {addr}: {source}")]
    Bind { addr: SocketAddr, source: std::io::Error },
}

/// Where the supervisor keeps what it needs to talk to workers.
#[derive(Debug, Clone)]
pub(crate) struct LinkConfig {
    /// Where workers connect.
    pub listen: SocketAddr,
    /// Names the workers will check the supervisor's certificate for (DNS names or IP literals).
    pub names: Vec<String>,
    /// Holds `ca.pem` and `ca.key`; created on first use.
    pub ca_dir: PathBuf,
    pub registry: PathBuf,
}

/// A running worker endpoint.
pub(crate) struct WorkerEndpoint {
    pub supervisor: Supervisor,
    pub local_addr: SocketAddr,
    _listener: ListenerHandle,
    stop: CancellationToken,
}

impl WorkerEndpoint {
    pub(crate) fn link(&self) -> Arc<RemoteLink> {
        Arc::new(RemoteLink::new(self.supervisor.clone()))
    }
}

impl Drop for WorkerEndpoint {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Loads the CA from `dir`, creating and saving it the first time.
pub(crate) fn load_or_create_ca(dir: &Path) -> Result<PrivateCa, TlsError> {
    if dir.join("ca.key").exists() {
        return PrivateCa::load(dir);
    }
    let ca = PrivateCa::generate()?;
    ca.save(dir)?;
    info!("created a new worker CA in {}", dir.display());
    Ok(ca)
}

/// Brings `supervisor`'s provisioned secrets in line with `registry`: new users added, changed
/// secrets replaced, removed users revoked (which also ends their worker's connection).
pub(crate) fn sync(supervisor: &Supervisor, registry: &Registry, known: &mut BTreeSet<String>) {
    let wanted = registry.entries();
    let wanted_users: BTreeSet<String> = wanted.iter().map(|(u, _)| u.clone()).collect();
    for (user, digest) in wanted {
        supervisor.provision(UserId(user), digest);
    }
    for gone in known.difference(&wanted_users) {
        supervisor.revoke(&UserId(gone.clone()));
    }
    *known = wanted_users;
}

pub(crate) async fn start(
    cfg: LinkConfig,
    timings: LinkTimings,
) -> Result<WorkerEndpoint, LinkSetupError> {
    let ca = load_or_create_ca(&cfg.ca_dir)?;
    let acceptor = ca.issue_server(&cfg.names)?.acceptor()?;
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .map_err(|source| LinkSetupError::Bind { addr: cfg.listen, source })?;
    let local_addr = listener.local_addr().unwrap_or(cfg.listen);

    let supervisor = Supervisor::new(timings);
    let mut known = BTreeSet::new();
    sync(&supervisor, &Registry::load(&cfg.registry)?, &mut known);
    let handle = supervisor.serve(listener, acceptor);

    let stop = CancellationToken::new();
    spawn_registry_watch(supervisor.clone(), cfg.registry, known, stop.clone());
    info!("accepting workers on {local_addr}");
    Ok(WorkerEndpoint { supervisor, local_addr, _listener: handle, stop })
}

/// Re-reads the registry and applies it. A registry that cannot be read right now changes nothing:
/// keeping the last good one is safer than revoking everybody because of a half-written file.
/// Returns whether the registry was applied.
pub(crate) fn reload(supervisor: &Supervisor, path: &Path, known: &mut BTreeSet<String>) -> bool {
    match Registry::load(path) {
        Ok(registry) => {
            sync(supervisor, &registry, known);
            true
        }
        Err(e) => {
            warn!("keeping the previous worker registry: {e}");
            false
        }
    }
}

fn spawn_registry_watch(
    supervisor: Supervisor,
    path: PathBuf,
    mut known: BTreeSet<String>,
    stop: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(REGISTRY_POLL) => {}
            }
            reload(&supervisor, &path, &mut known);
        }
    });
}

#[cfg(test)]
mod tests {
    use drift_link::secret::WorkerSecret;

    use super::*;

    fn registry_with(dir: &Path, users: &[&str]) -> (Registry, Vec<WorkerSecret>) {
        let mut r = Registry::load(&dir.join("w.yaml")).unwrap();
        let secrets = users.iter().map(|u| r.add(u).unwrap()).collect();
        (r, secrets)
    }

    #[test]
    fn the_ca_is_created_once_and_reused() {
        let d = tempfile::tempdir().unwrap();
        let ca_dir = d.path().join("ca");
        let first = load_or_create_ca(&ca_dir).unwrap();
        let second = load_or_create_ca(&ca_dir).unwrap();
        assert_eq!(first.cert_pem(), second.cert_pem(), "a restart must keep the same CA");
        let key = ca_dir.join("ca.key");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(key).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn a_registry_that_cannot_be_read_changes_nothing_and_a_good_one_is_applied() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("w.yaml");
        let sup = Supervisor::new(LinkTimings::default());
        let mut reg = Registry::load(&path).unwrap();
        reg.add("alice").unwrap();
        reg.add("bob").unwrap();
        let mut known = BTreeSet::new();
        assert!(reload(&sup, &path, &mut known));
        assert_eq!(known.len(), 2);

        // Half-written / corrupted: nobody may be revoked because of it.
        std::fs::write(&path, "workers: [unclosed").unwrap();
        assert!(!reload(&sup, &path, &mut known));
        assert_eq!(known.iter().map(String::as_str).collect::<Vec<_>>(), ["alice", "bob"]);

        // An empty-but-valid file IS a real instruction: nobody has a worker.
        std::fs::write(&path, "workers: {}\n").unwrap();
        assert!(reload(&sup, &path, &mut known));
        assert!(known.is_empty());
    }

    #[test]
    fn sync_provisions_new_users_and_revokes_removed_ones() {
        let d = tempfile::tempdir().unwrap();
        let sup = Supervisor::new(LinkTimings::default());
        let (mut reg, _) = registry_with(d.path(), &["alice", "bob"]);
        let mut known = BTreeSet::new();
        sync(&sup, &reg, &mut known);
        assert_eq!(known.iter().map(String::as_str).collect::<Vec<_>>(), ["alice", "bob"]);

        reg.remove("alice").unwrap();
        reg.add("carol").unwrap();
        sync(&sup, &reg, &mut known);
        assert_eq!(known.iter().map(String::as_str).collect::<Vec<_>>(), ["bob", "carol"]);
    }
}
