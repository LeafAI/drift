//! Everything a worker checks and reads before it confines itself.
//!
//! After confinement the process can reach only its volume and the system's read-only
//! directories, so anything outside them - the secret, the CA, the policy - must be read first.
//! Equally, anything the agent must not read or change must be somewhere confinement will not
//! grant, which is what [`ensure_outside`] enforces.

use std::io::Read;
use std::net::{SocketAddr, ToSocketAddrs};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use drift_confine::{Plan, TcpRule};
use drift_link::secret::WorkerSecret;

use super::args::Confinement;
use super::env::tmp_dir;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PrepareError {
    #[error("the volume {path}: {detail}")]
    Volume { path: String, detail: String },
    #[error("the secret file {path}: {detail}")]
    Secret { path: String, detail: String },
    #[error("could not read {what} {path}: {source}")]
    Read { what: &'static str, path: String, source: std::io::Error },
    #[error(
        "{what} {path} is inside {root}, which the agent can reach; move it somewhere confinement \
         does not grant (a directory like /run/drift is fine)"
    )]
    Reachable { what: &'static str, path: String, root: String },
    #[error("cannot resolve the supervisor address {address}: {detail}")]
    Resolve { address: String, detail: String },
    #[error(
        "the environment holds {names}, which the launcher must not pass to a worker; start it \
         through `drift worker`, which builds a clean environment itself"
    )]
    DirtyEnvironment { names: String },
}

/// The volume, as an absolute path with symlinks resolved; its temporary directory is created.
pub(crate) fn check_volume(path: &Path) -> Result<PathBuf, PrepareError> {
    let bad = |detail: String| PrepareError::Volume { path: path.display().to_string(), detail };
    let canonical = path.canonicalize().map_err(|e| bad(e.to_string()))?;
    if !canonical.is_dir() {
        return Err(bad("is not a directory".into()));
    }
    if canonical.parent().is_none() {
        return Err(bad("is the filesystem root; the agent would be given everything".into()));
    }
    let tmp = tmp_dir(&canonical);
    std::fs::create_dir_all(&tmp)
        .map_err(|e| bad(format!("cannot create {}: {e}", tmp.display())))?;
    Ok(canonical)
}

/// Reads the worker secret. The file must be private to its owner: a secret other users can read
/// is not a secret, and it is better to refuse than to run with one.
pub(crate) fn read_secret(path: &Path) -> Result<WorkerSecret, PrepareError> {
    let bad = |detail: String| PrepareError::Secret { path: path.display().to_string(), detail };
    // Open once and ask the open handle: checking the path and then opening it would leave a
    // window in which the file could be swapped.
    let file = std::fs::File::open(path).map_err(|e| bad(e.to_string()))?;
    let meta = file.metadata().map_err(|e| bad(e.to_string()))?;
    if !meta.is_file() {
        return Err(bad("is not a regular file".into()));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(bad(format!(
            "has mode {mode:o}, so group or others can read it; make it 0400 or 0600"
        )));
    }
    let mut text = String::new();
    file.take(4096).read_to_string(&mut text).map_err(|e| bad(e.to_string()))?;
    WorkerSecret::parse(&text)
        .map_err(|_| bad("does not hold a worker secret (64 hex digits)".into()))
}

pub(crate) fn read_text(what: &'static str, path: &Path) -> Result<String, PrepareError> {
    std::fs::read_to_string(path).map_err(|source| PrepareError::Read {
        what,
        path: path.display().to_string(),
        source,
    })
}

/// Refuses `file` if it lies inside any directory the plan will let the agent reach. Resolves
/// symlinks on both sides, so a link cannot smuggle it in.
pub(crate) fn ensure_outside(
    what: &'static str,
    file: &Path,
    plan: &Plan,
) -> Result<(), PrepareError> {
    let real = file.canonicalize().map_err(|source| PrepareError::Read {
        what,
        path: file.display().to_string(),
        source,
    })?;
    let roots = plan.read_only.iter().chain(&plan.read_write).chain(&plan.devices);
    for root in roots {
        let root_real = root.canonicalize().unwrap_or_else(|_| root.clone());
        if real.starts_with(&root_real) {
            return Err(PrepareError::Reachable {
                what,
                path: real.display().to_string(),
                root: root_real.display().to_string(),
            });
        }
    }
    Ok(())
}

/// Resolves the supervisor's `host:port` to an address now, while DNS still works: a confined
/// worker can neither send a DNS query nor read a resolver socket.
pub(crate) fn resolve_supervisor(address: &str) -> Result<(SocketAddr, String), PrepareError> {
    let fail = |detail: String| PrepareError::Resolve { address: address.to_string(), detail };
    let host = address.rsplit_once(':').map(|(h, _)| h).unwrap_or(address);
    let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let first = address
        .to_socket_addrs()
        .map_err(|e| fail(e.to_string()))?
        .next()
        .ok_or_else(|| fail("no addresses".into()))?;
    Ok((first, host))
}

/// What the agent may reach: the standard system directories read-only, the volume read-write, and
/// TCP only to the supervisor and any ports the operator named.
pub(crate) fn build_plan(
    volume: &Path,
    supervisor_port: u16,
    extra_ports: &[u16],
    allow_read: &[PathBuf],
    mode: Confinement,
) -> Plan {
    let mut ports = vec![supervisor_port];
    ports.extend_from_slice(extra_ports);
    let mut plan = Plan::standard(volume, ports);
    plan.read_only.extend(allow_read.iter().cloned());
    plan.tcp = match mode {
        Confinement::FilesOnly => TcpRule::IfAvailable,
        Confinement::Strict | Confinement::Off => TcpRule::Required,
    };
    plan
}

/// Names in `names` that a worker's environment must not contain, given the volume it serves.
pub(crate) fn dirty_variables<'a>(
    vars: impl IntoIterator<Item = (&'a std::ffi::OsStr, &'a std::ffi::OsStr)>,
    volume: &Path,
) -> Vec<String> {
    let expected =
        super::env::clean_env(Vec::<(std::ffi::OsString, std::ffi::OsString)>::new(), volume);
    vars.into_iter()
        .filter(|(k, v)| {
            let is_ours = expected.iter().any(|(ek, ev)| ek == k && ev == v);
            let is_allowed_extra = super::env::passes_through(k) || super::env::added_by_the_os(k);
            !(is_ours || is_allowed_extra)
        })
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::fs::symlink;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn write_mode(path: &Path, body: &str, mode: u32) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    const GOOD: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    // ---- the secret ---------------------------------------------------------------------------

    #[test]
    fn a_private_secret_file_is_read_and_its_newline_ignored() {
        let d = tmp();
        let f = d.path().join("s");
        write_mode(&f, &format!("{GOOD}\n"), 0o400);
        assert_eq!(read_secret(&f).unwrap().as_str(), GOOD);
    }

    #[test]
    fn a_secret_that_others_can_read_is_refused() {
        let d = tmp();
        for mode in [0o440, 0o404, 0o644, 0o640, 0o604, 0o666] {
            let f = d.path().join(format!("s{mode:o}"));
            write_mode(&f, GOOD, mode);
            let e = read_secret(&f).unwrap_err().to_string();
            assert!(e.contains("group or others"), "{mode:o}: {e}");
        }
    }

    #[test]
    fn a_malformed_missing_or_non_regular_secret_is_refused() {
        let d = tmp();
        let bad = d.path().join("bad");
        write_mode(&bad, "not-hex", 0o600);
        assert!(read_secret(&bad).unwrap_err().to_string().contains("64 hex"));
        assert!(read_secret(&d.path().join("missing")).is_err());
        assert!(read_secret(d.path()).is_err(), "a directory is not a secret");
    }

    #[test]
    fn the_secret_never_appears_in_an_error() {
        let d = tmp();
        let f = d.path().join("s");
        write_mode(&f, GOOD, 0o644);
        assert!(!read_secret(&f).unwrap_err().to_string().contains(GOOD));
    }

    // ---- the volume ---------------------------------------------------------------------------

    #[test]
    fn a_volume_is_canonicalised_and_gets_its_temporary_directory() {
        let d = tmp();
        let vol = d.path().join("v");
        std::fs::create_dir(&vol).unwrap();
        let link = d.path().join("link");
        symlink(&vol, &link).unwrap();
        let got = check_volume(&link).unwrap();
        assert_eq!(got, vol.canonicalize().unwrap());
        assert!(got.join(".tmp").is_dir());
    }

    #[test]
    fn the_filesystem_root_a_file_or_a_missing_path_is_not_a_volume() {
        let d = tmp();
        let f = d.path().join("f");
        std::fs::write(&f, "x").unwrap();
        assert!(check_volume(Path::new("/")).unwrap_err().to_string().contains("root"));
        assert!(check_volume(&f).unwrap_err().to_string().contains("not a directory"));
        assert!(check_volume(&d.path().join("nope")).is_err());
    }

    // ---- what the agent can reach -------------------------------------------------------------

    fn plan_with(volume: &Path, read_only: &[&Path]) -> Plan {
        Plan {
            read_only: read_only.iter().map(|p| p.to_path_buf()).collect(),
            read_write: vec![volume.to_path_buf()],
            ..Plan::default()
        }
    }

    #[test]
    fn a_file_in_the_volume_or_a_readable_system_directory_is_refused() {
        let d = tmp();
        let vol = d.path().join("vol");
        let sys = d.path().join("sys");
        std::fs::create_dir(&vol).unwrap();
        std::fs::create_dir(&sys).unwrap();
        let plan = plan_with(&vol, &[&sys]);
        for dir in [&vol, &sys] {
            let f = dir.join("secret");
            std::fs::write(&f, "x").unwrap();
            let e = ensure_outside("the secret file", &f, &plan).unwrap_err().to_string();
            assert!(e.contains("which the agent can reach"), "{e}");
        }
    }

    #[test]
    fn a_symlink_cannot_smuggle_a_file_into_a_reachable_directory() {
        let d = tmp();
        let vol = d.path().join("vol");
        let run = d.path().join("run");
        std::fs::create_dir(&vol).unwrap();
        std::fs::create_dir(&run).unwrap();
        let real = vol.join("secret");
        std::fs::write(&real, "x").unwrap();
        let link = run.join("looks-safe");
        symlink(&real, &link).unwrap();
        let plan = plan_with(&vol, &[]);
        assert!(ensure_outside("the secret file", &link, &plan).is_err());
    }

    #[test]
    fn a_file_elsewhere_is_fine_even_if_its_name_shares_a_prefix_with_a_granted_directory() {
        let d = tmp();
        let vol = d.path().join("vol");
        let sibling = d.path().join("vol-secrets");
        std::fs::create_dir(&vol).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let f = sibling.join("secret");
        std::fs::write(&f, "x").unwrap();
        ensure_outside("the secret file", &f, &plan_with(&vol, &[]))
            .expect("a sibling is not inside");
    }

    #[test]
    fn the_plan_grants_the_supervisor_port_and_the_operators_extras_only() {
        let p = build_plan(
            Path::new("/v"),
            8443,
            &[9000],
            &[PathBuf::from("/opt/tool")],
            Confinement::Strict,
        );
        assert_eq!(p.connect_ports, [8443, 9000]);
        assert!(p.read_only.contains(&PathBuf::from("/opt/tool")));
        assert_eq!(p.read_write, [PathBuf::from("/v")]);
        assert_eq!(p.tcp, TcpRule::Required);
        let relaxed = build_plan(Path::new("/v"), 1, &[], &[], Confinement::FilesOnly);
        assert_eq!(relaxed.tcp, TcpRule::IfAvailable);
    }

    // ---- the supervisor's address -------------------------------------------------------------

    #[test]
    fn an_address_is_resolved_with_its_host_kept_for_the_certificate_name() {
        let (addr, host) = resolve_supervisor("127.0.0.1:8443").unwrap();
        assert_eq!((addr.port(), host.as_str()), (8443, "127.0.0.1"));
        let (addr, host) = resolve_supervisor("[::1]:9").unwrap();
        assert_eq!((addr.port(), host.as_str()), (9, "::1"));
        assert!(resolve_supervisor("127.0.0.1").is_err(), "a port is required");
        assert!(resolve_supervisor("no-such-host.invalid:1").is_err());
    }

    // ---- the environment ----------------------------------------------------------------------

    fn os(pairs: &[(&'static str, &'static str)]) -> Vec<(&'static OsStr, &'static OsStr)> {
        pairs.iter().map(|(k, v)| (OsStr::new(*k), OsStr::new(*v))).collect()
    }

    #[test]
    fn an_environment_with_foreign_variables_is_reported_by_name_not_value() {
        let vol = Path::new("/v");
        let dirty = dirty_variables(
            os(&[
                ("PATH", "/bin"),
                ("HOME", "/v"),
                ("TMPDIR", "/v/.tmp"),
                ("OPENAI_API_KEY", "sk-x"),
            ]),
            vol,
        );
        assert_eq!(dirty, ["OPENAI_API_KEY"]);
    }

    #[test]
    fn home_or_tmpdir_pointing_elsewhere_is_dirty() {
        let vol = Path::new("/v");
        assert_eq!(dirty_variables(os(&[("HOME", "/root")]), vol), ["HOME"]);
        assert_eq!(dirty_variables(os(&[("TMPDIR", "/tmp")]), vol), ["TMPDIR"]);
    }

    #[test]
    fn a_variable_the_os_added_itself_is_not_dirt() {
        let vol = Path::new("/v");
        let dirty =
            dirty_variables(os(&[("__CF_USER_TEXT_ENCODING", "0x1F5:0:0"), ("EVIL", "1")]), vol);
        let expected: Vec<&str> = if cfg!(target_os = "macos") {
            vec!["EVIL"]
        } else {
            vec!["__CF_USER_TEXT_ENCODING", "EVIL"]
        };
        assert_eq!(dirty, expected);
    }

    #[test]
    fn a_clean_environment_is_clean() {
        let vol = Path::new("/v");
        assert!(
            dirty_variables(
                os(&[("PATH", "/bin"), ("LANG", "C"), ("LC_ALL", "C"), ("HOME", "/v")]),
                vol
            )
            .is_empty()
        );
    }
}
