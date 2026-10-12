//! `drift workers add|rotate|remove|list`.

use std::io::Write;

use super::args::{WorkersArgs, WorkersCommand};
use super::registry::{Registry, RegistryError};

/// Runs a `drift workers` command, writing what the operator needs to `out`. A secret goes to
/// `out` and nowhere else: not to a log, not to the registry.
pub(crate) fn run(args: &WorkersArgs, out: &mut impl Write) -> Result<(), RegistryError> {
    let mut registry = Registry::load(&args.registry)?;
    let write_err = |source| RegistryError::Write { path: "stdout".into(), source };
    match &args.command {
        WorkersCommand::Add { user } => {
            let secret = registry.add(user)?;
            writeln!(out, "{}", secret.as_str()).map_err(write_err)
        }
        WorkersCommand::Rotate { user } => {
            let secret = registry.rotate(user)?;
            writeln!(out, "{}", secret.as_str()).map_err(write_err)
        }
        WorkersCommand::Remove { user } => registry.remove(user),
        WorkersCommand::List => {
            for user in registry.users() {
                writeln!(out, "{user}").map_err(write_err)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn run_cmd(registry: &std::path::Path, args: &[&str]) -> (Result<(), RegistryError>, String) {
        let mut argv = vec!["workers", "--registry", registry.to_str().unwrap()];
        argv.extend_from_slice(args);
        let parsed = WorkersArgs::try_parse_from(argv).unwrap();
        let mut out = Vec::new();
        let r = run(&parsed, &mut out);
        (r, String::from_utf8(out).unwrap())
    }

    #[test]
    fn add_prints_exactly_the_secret_and_it_matches_the_registry() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("w.yaml");
        let (r, out) = run_cmd(&path, &["add", "alice"]);
        r.unwrap();
        let secret =
            drift_link::secret::WorkerSecret::parse(&out).expect("stdout is just the secret");
        assert_eq!(out.lines().count(), 1);
        let reg = Registry::load(&path).unwrap();
        assert_eq!(reg.entries()[0].1, secret.digest());
    }

    #[test]
    fn list_prints_users_and_never_a_secret_or_digest() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("w.yaml");
        let (_, secret_a) = run_cmd(&path, &["add", "alice"]);
        run_cmd(&path, &["add", "bob"]).0.unwrap();
        let (r, out) = run_cmd(&path, &["list"]);
        r.unwrap();
        assert_eq!(out, "alice\nbob\n");
        let digest = Registry::load(&path).unwrap().entries()[0].1.to_hex();
        assert!(!out.contains(secret_a.trim()) && !out.contains(&digest));
    }

    #[test]
    fn rotate_prints_a_new_secret_and_remove_prints_nothing() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("w.yaml");
        let (_, first) = run_cmd(&path, &["add", "alice"]);
        let (r, second) = run_cmd(&path, &["rotate", "alice"]);
        r.unwrap();
        assert_ne!(first, second);
        let (r, out) = run_cmd(&path, &["remove", "alice"]);
        r.unwrap();
        assert!(out.is_empty());
        assert!(Registry::load(&path).unwrap().users().is_empty());
    }

    #[test]
    fn errors_print_no_secret() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("w.yaml");
        run_cmd(&path, &["add", "alice"]).0.unwrap();
        let (r, out) = run_cmd(&path, &["add", "alice"]);
        assert!(matches!(r, Err(RegistryError::Exists(_))));
        assert!(out.is_empty(), "a refused add must not print anything: {out:?}");
        assert!(matches!(run_cmd(&path, &["rotate", "zed"]).0, Err(RegistryError::Unknown(_))));
    }
}
