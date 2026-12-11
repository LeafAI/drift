//! A private CA and the TLS configs built from it.
//!
//! The supervisor creates a CA once and keeps its key (0600). It issues the supervisor's server
//! certificate for the names workers dial. A worker is given only the CA *certificate* and trusts
//! nothing else for these connections, not the system roots: a certificate for the right name from
//! any other authority is refused.
//!
//! Workers have no client certificates; their identity is the secret in [`crate::secret`].

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::crypto::ring as ring_provider;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const CA_VALID_DAYS: i64 = 3650;
const LEAF_VALID_DAYS: i64 = 365;

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("could not generate certificate material: {0}")]
    Generate(String),
    #[error("could not read {}: {source}", path.display())]
    Read { path: PathBuf, source: std::io::Error },
    #[error("could not write {}: {source}", path.display())]
    Write { path: PathBuf, source: std::io::Error },
    #[error("{} holds no PEM certificate", .0.display())]
    NoCertificate(PathBuf),
    #[error("{} holds no PEM private key", .0.display())]
    NoKey(PathBuf),
    #[error("TLS configuration rejected the material: {0}")]
    Config(String),
    #[error("{0:?} is not a valid server name")]
    BadName(String),
}

/// The authority workers trust. Holds the CA key, so it belongs to the supervisor only.
pub struct PrivateCa {
    cert_pem: String,
    key_pem: String,
}

/// The CA's identity. Built in one place so that the certificate made at [`PrivateCa::generate`] and
/// the issuer reconstructed at [`PrivateCa::issue_server`] (possibly in a later process, from the
/// saved key) agree on subject name, key usages and key identifier - which is all an issuer
/// contributes to the certificates it signs.
fn ca_params() -> Result<CertificateParams, TlsError> {
    let mut params = CertificateParams::new(Vec::<String>::new())
        .map_err(|e| TlsError::Generate(e.to_string()))?;
    params.distinguished_name.push(DnType::CommonName, "drift worker link CA");
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    Ok(params)
}

impl PrivateCa {
    /// Creates a new CA, valid ten years.
    pub fn generate() -> Result<Self, TlsError> {
        let key = KeyPair::generate().map_err(|e| TlsError::Generate(e.to_string()))?;
        let mut params = ca_params()?;
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::days(1);
        params.not_after = now + time::Duration::days(CA_VALID_DAYS);
        let cert = params.self_signed(&key).map_err(|e| TlsError::Generate(e.to_string()))?;
        Ok(Self { cert_pem: cert.pem(), key_pem: key.serialize_pem() })
    }

    /// The certificate to give workers. Public.
    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    /// Loads a CA written by [`Self::save`].
    pub fn load(dir: &Path) -> Result<Self, TlsError> {
        let read = |name: &str| {
            let path = dir.join(name);
            std::fs::read_to_string(&path).map_err(|source| TlsError::Read { path, source })
        };
        Ok(Self { cert_pem: read("ca.pem")?, key_pem: read("ca.key")? })
    }

    /// Writes `ca.pem` (public) and `ca.key` (0600, created that way, never chmod'd afterwards, so
    /// the key is never readable by others even for an instant). Refuses to overwrite either.
    pub fn save(&self, dir: &Path) -> Result<(), TlsError> {
        std::fs::create_dir_all(dir)
            .map_err(|source| TlsError::Write { path: dir.to_path_buf(), source })?;
        write_new(&dir.join("ca.key"), self.key_pem.as_bytes(), 0o600)?;
        write_new(&dir.join("ca.pem"), self.cert_pem.as_bytes(), 0o644)
    }

    /// Issues the supervisor's server certificate for `names` (DNS names or IP literals).
    pub fn issue_server(&self, names: &[String]) -> Result<ServerIdentity, TlsError> {
        let ca_key =
            KeyPair::from_pem(&self.key_pem).map_err(|e| TlsError::Generate(e.to_string()))?;
        let issuer = Issuer::new(ca_params()?, ca_key);
        let leaf_key = KeyPair::generate().map_err(|e| TlsError::Generate(e.to_string()))?;
        let mut params = CertificateParams::new(names.to_vec())
            .map_err(|e| TlsError::Generate(e.to_string()))?;
        params.distinguished_name.push(DnType::CommonName, "drift supervisor");
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::days(1);
        params.not_after = now + time::Duration::days(LEAF_VALID_DAYS);
        let leaf =
            params.signed_by(&leaf_key, &issuer).map_err(|e| TlsError::Generate(e.to_string()))?;
        Ok(ServerIdentity { cert_pem: leaf.pem(), key_pem: leaf_key.serialize_pem() })
    }
}

fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<(), TlsError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    let _ = mode;
    let mut f =
        opts.open(path).map_err(|source| TlsError::Write { path: path.to_path_buf(), source })?;
    f.write_all(bytes).map_err(|source| TlsError::Write { path: path.to_path_buf(), source })?;
    f.sync_all().map_err(|source| TlsError::Write { path: path.to_path_buf(), source })
}

/// A certificate + key for the supervisor's listener, issued by a [`PrivateCa`].
pub struct ServerIdentity {
    cert_pem: String,
    key_pem: String,
}

impl ServerIdentity {
    /// A TLS acceptor serving this identity. HTTP/1.1 only: the WebSocket upgrade needs it.
    pub fn acceptor(&self) -> Result<TlsAcceptor, TlsError> {
        let certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(self.cert_pem.as_bytes())
                .collect::<Result<_, _>>()
                .map_err(|e| TlsError::Config(e.to_string()))?;
        let key = PrivateKeyDer::from_pem_slice(self.key_pem.as_bytes())
            .map_err(|e| TlsError::Config(e.to_string()))?;
        // Intentionally use the pure-Rust `ring` provider (no C/CMake build);
        // rustls 0.23.48 deprecated it only for lacking post-quantum support.
        #[allow(deprecated)]
        let provider = Arc::new(ring_provider::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| TlsError::Config(e.to_string()))?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| TlsError::Config(e.to_string()))?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(TlsAcceptor::from(Arc::new(config)))
    }
}

/// A connector that trusts exactly the CA certificate(s) in `ca_pem` and no system root.
pub fn connector_trusting_only(ca_pem: &str, source: &Path) -> Result<TlsConnector, TlsError> {
    let mut roots = RootCertStore::empty();
    let mut found = false;
    for cert in CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
        let cert = cert.map_err(|e| TlsError::Config(e.to_string()))?;
        roots.add(cert).map_err(|e| TlsError::Config(e.to_string()))?;
        found = true;
    }
    if !found {
        return Err(TlsError::NoCertificate(source.to_path_buf()));
    }
    #[allow(deprecated)]
    let provider = Arc::new(ring_provider::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsError::Config(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

/// Reads the CA certificate a worker was given and builds the connector from it.
pub fn connector_from_ca_file(path: &Path) -> Result<TlsConnector, TlsError> {
    let pem = std::fs::read_to_string(path)
        .map_err(|source| TlsError::Read { path: path.to_path_buf(), source })?;
    connector_trusting_only(&pem, path)
}

/// The name to verify the supervisor's certificate against, from the host part of its address.
pub fn server_name(host: &str) -> Result<ServerName<'static>, TlsError> {
    ServerName::try_from(host.to_string()).map_err(|_| TlsError::BadName(host.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serves one TLS connection that echoes a byte, and returns the address.
    async fn echo_server(identity: &ServerIdentity) -> std::net::SocketAddr {
        let acceptor = identity.acceptor().unwrap();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut t) = acceptor.accept(s).await {
                        let mut b = [0u8; 1];
                        if t.read_exact(&mut b).await.is_ok() {
                            let _ = t.write_all(&b).await;
                        }
                    }
                });
            }
        });
        addr
    }

    async fn try_roundtrip(
        connector: &TlsConnector,
        addr: std::net::SocketAddr,
        name: &str,
    ) -> Result<u8, String> {
        let tcp = tokio::net::TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
        let mut t = connector
            .connect(server_name(name).map_err(|e| e.to_string())?, tcp)
            .await
            .map_err(|e| e.to_string())?;
        t.write_all(&[7]).await.map_err(|e| e.to_string())?;
        let mut b = [0u8; 1];
        t.read_exact(&mut b).await.map_err(|e| e.to_string())?;
        Ok(b[0])
    }

    #[tokio::test]
    async fn a_worker_trusting_the_ca_connects_to_a_server_it_issued_for_that_name() {
        let ca = PrivateCa::generate().unwrap();
        let id = ca.issue_server(&["supervisor.internal".into(), "127.0.0.1".into()]).unwrap();
        let addr = echo_server(&id).await;
        let c = connector_trusting_only(ca.cert_pem(), Path::new("ca.pem")).unwrap();
        assert_eq!(try_roundtrip(&c, addr, "supervisor.internal").await.unwrap(), 7);
        assert_eq!(try_roundtrip(&c, addr, "127.0.0.1").await.unwrap(), 7);
    }

    #[tokio::test]
    async fn the_right_ca_but_the_wrong_name_is_refused() {
        let ca = PrivateCa::generate().unwrap();
        let id = ca.issue_server(&["supervisor.internal".into()]).unwrap();
        let addr = echo_server(&id).await;
        let c = connector_trusting_only(ca.cert_pem(), Path::new("ca.pem")).unwrap();
        let e = try_roundtrip(&c, addr, "evil.example").await.unwrap_err();
        assert!(e.to_lowercase().contains("cert") || e.contains("NotValidForName"), "{e}");
    }

    #[tokio::test]
    async fn a_certificate_from_another_authority_is_refused_even_for_the_right_name() {
        let real = PrivateCa::generate().unwrap();
        let impostor = PrivateCa::generate().unwrap();
        let id = impostor.issue_server(&["supervisor.internal".into()]).unwrap();
        let addr = echo_server(&id).await;
        // The worker trusts only `real`; the server presents a certificate from `impostor`.
        let c = connector_trusting_only(real.cert_pem(), Path::new("ca.pem")).unwrap();
        let e = try_roundtrip(&c, addr, "supervisor.internal").await.unwrap_err();
        assert!(
            e.to_lowercase().contains("unknownissuer") || e.to_lowercase().contains("cert"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn the_server_certificate_alone_is_not_a_trust_anchor_for_other_servers() {
        // A worker holding the CA cert must not accept a self-signed certificate for the same name.
        let ca = PrivateCa::generate().unwrap();
        let (self_signed_cert, self_signed_key) = {
            let key = KeyPair::generate().unwrap();
            let params = CertificateParams::new(vec!["supervisor.internal".to_string()]).unwrap();
            let cert = params.self_signed(&key).unwrap();
            (cert.pem(), key.serialize_pem())
        };
        let id = ServerIdentity { cert_pem: self_signed_cert, key_pem: self_signed_key };
        let addr = echo_server(&id).await;
        let c = connector_trusting_only(ca.cert_pem(), Path::new("ca.pem")).unwrap();
        assert!(try_roundtrip(&c, addr, "supervisor.internal").await.is_err());
    }

    #[test]
    fn a_connector_needs_at_least_one_certificate() {
        let e = connector_trusting_only("", Path::new("empty.pem")).err().expect("must refuse");
        assert!(matches!(e, TlsError::NoCertificate(_)), "{e}");
        let e = connector_trusting_only("not pem at all", Path::new("junk.pem"))
            .err()
            .expect("must refuse");
        assert!(matches!(e, TlsError::NoCertificate(_)), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn the_ca_key_is_private_from_the_moment_it_exists_and_nothing_is_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ca = PrivateCa::generate().unwrap();
        ca.save(dir.path()).unwrap();
        let mode =
            |n: &str| std::fs::metadata(dir.path().join(n)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("ca.key"), 0o600);
        assert_eq!(mode("ca.pem"), 0o644);
        // A second save would destroy a key an operator may be relying on.
        assert!(matches!(ca.save(dir.path()), Err(TlsError::Write { .. })));
        let loaded = PrivateCa::load(dir.path()).unwrap();
        assert_eq!(loaded.cert_pem(), ca.cert_pem());
        // ...and a loaded CA can still issue certificates workers will accept.
        assert!(loaded.issue_server(&["x.internal".into()]).is_ok());
    }

    #[test]
    fn a_bad_server_name_is_an_error_not_a_panic() {
        assert!(server_name("").is_err());
        assert!(server_name("has space").is_err());
        assert!(server_name("supervisor.internal").is_ok());
        assert!(server_name("127.0.0.1").is_ok());
    }
}
