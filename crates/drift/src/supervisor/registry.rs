//! The worker registry: which users have a worker, and the digest of each worker's secret.
//!
//! One YAML file the operator owns. It holds digests, never secrets, so reading it gives an
//! attacker nothing a worker can present; the secret itself exists only in the file handed to that
//! user's worker. The file is rewritten atomically, so a crash never leaves half a registry.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use drift_link::secret::{SecretDigest, SecretError, WorkerSecret};
use serde::{Deserialize, Serialize};

/// Longest user name accepted. Names appear in logs and file names; bounding them bounds both.
const MAX_USER_LEN: usize = 128;

#[derive(Debug, thiserror::Error)]
pub(crate) enum RegistryError {
    #[error("cannot read the worker registry {path}: {source}")]
    Read { path: String, source: std::io::Error },
    #[error("cannot write the worker registry {path}: {source}")]
    Write { path: String, source: std::io::Error },
    #[error("the worker registry {path} is not valid: {detail}")]
    Invalid { path: String, detail: String },
    #[error("{0:?} is not a valid user name (1 to 128 characters, no control characters)")]
    BadUser(String),
    #[error("user {0:?} already has a worker; remove it first, or use `rotate`")]
    Exists(String),
    #[error("user {0:?} has no worker")]
    Unknown(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// SHA-256 of the worker's secret, as 64 hex digits.
    digest: String,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    workers: BTreeMap<String, Entry>,
}

/// An in-memory view of the registry file, with the path it came from.
#[derive(Debug)]
pub(crate) struct Registry {
    path: PathBuf,
    file: File,
}

fn valid_user(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_USER_LEN && !name.chars().any(char::is_control)
}

impl Registry {
    /// Loads the registry. A missing file is an empty registry (the first `add` creates it); a
    /// file that exists but cannot be understood is an error, never silently treated as empty -
    /// that would turn a typo into "nobody has a worker".
    pub(crate) fn load(path: &Path) -> Result<Self, RegistryError> {
        let shown = path.display().to_string();
        let file = match std::fs::read_to_string(path) {
            Ok(text) => {
                let file: File = serde_yaml::from_str(&text).map_err(|e| {
                    RegistryError::Invalid { path: shown.clone(), detail: e.to_string() }
                })?;
                for (user, entry) in &file.workers {
                    let bad = |detail: String| RegistryError::Invalid {
                        path: shown.clone(),
                        detail: format!("user {user:?}: {detail}"),
                    };
                    if !valid_user(user) {
                        return Err(bad("not a valid user name".into()));
                    }
                    SecretDigest::from_hex(&entry.digest)
                        .map_err(|e: SecretError| bad(format!("digest: {e}")))?;
                }
                file
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => File::default(),
            Err(source) => return Err(RegistryError::Read { path: shown, source }),
        };
        Ok(Self { path: path.to_path_buf(), file })
    }

    /// Every user and the digest of their worker's secret.
    pub(crate) fn entries(&self) -> Vec<(String, SecretDigest)> {
        self.file
            .workers
            .iter()
            .filter_map(|(user, e)| {
                SecretDigest::from_hex(&e.digest).ok().map(|d| (user.clone(), d))
            })
            .collect()
    }

    pub(crate) fn users(&self) -> Vec<&str> {
        self.file.workers.keys().map(String::as_str).collect()
    }

    /// Registers `user` with a freshly minted secret, saves, and returns the secret. This is the
    /// only time it exists outside the worker's own file.
    pub(crate) fn add(&mut self, user: &str) -> Result<WorkerSecret, RegistryError> {
        if !valid_user(user) {
            return Err(RegistryError::BadUser(user.to_string()));
        }
        if self.file.workers.contains_key(user) {
            return Err(RegistryError::Exists(user.to_string()));
        }
        self.set(user)
    }

    /// Replaces `user`'s secret with a new one. The old secret stops working when the supervisor
    /// next reads the registry.
    pub(crate) fn rotate(&mut self, user: &str) -> Result<WorkerSecret, RegistryError> {
        if !self.file.workers.contains_key(user) {
            return Err(RegistryError::Unknown(user.to_string()));
        }
        self.set(user)
    }

    fn set(&mut self, user: &str) -> Result<WorkerSecret, RegistryError> {
        let secret = WorkerSecret::generate();
        let previous =
            self.file.workers.insert(user.to_string(), Entry { digest: secret.digest().to_hex() });
        if let Err(e) = self.save() {
            // Keep memory and disk in step: a failed save must not leave a worker nobody can reach.
            match previous {
                Some(p) => self.file.workers.insert(user.to_string(), p),
                None => self.file.workers.remove(user),
            };
            return Err(e);
        }
        Ok(secret)
    }

    pub(crate) fn remove(&mut self, user: &str) -> Result<(), RegistryError> {
        let Some(previous) = self.file.workers.remove(user) else {
            return Err(RegistryError::Unknown(user.to_string()));
        };
        if let Err(e) = self.save() {
            self.file.workers.insert(user.to_string(), previous);
            return Err(e);
        }
        Ok(())
    }

    /// Writes to a temporary file in the same directory and renames it over the registry, so a
    /// reader sees either the old file or the new one and a crash leaves one of them intact.
    fn save(&self) -> Result<(), RegistryError> {
        let shown = self.path.display().to_string();
        let write_err = |source| RegistryError::Write { path: shown.clone(), source };
        let text = serde_yaml::to_string(&self.file)
            .map_err(|e| RegistryError::Invalid { path: shown.clone(), detail: e.to_string() })?;
        let dir =
            self.path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).map_err(write_err)?;
        let tmp = dir.join(format!(".registry-{}.tmp", std::process::id()));
        let result = (|| {
            let mut f = {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)?
            };
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(write_err)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn a_missing_registry_is_empty_and_the_first_add_creates_it() {
        let d = dir();
        let path = d.path().join("sub/workers.yaml");
        let mut r = Registry::load(&path).unwrap();
        assert!(r.users().is_empty());
        let secret = r.add("alice").unwrap();
        assert!(path.is_file());
        let again = Registry::load(&path).unwrap();
        assert_eq!(again.users(), ["alice"]);
        assert_eq!(again.entries()[0].1, secret.digest());
    }

    #[test]
    fn the_file_holds_the_digest_and_never_the_secret() {
        let d = dir();
        let path = d.path().join("w.yaml");
        let mut r = Registry::load(&path).unwrap();
        let secret = r.add("alice").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(secret.as_str()), "the secret leaked into the registry: {text}");
        assert!(text.contains(&secret.digest().to_hex()));
    }

    #[test]
    fn the_registry_file_is_private_to_its_owner() {
        let d = dir();
        let path = d.path().join("w.yaml");
        Registry::load(&path).unwrap().add("alice").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn each_user_gets_their_own_secret() {
        let d = dir();
        let mut r = Registry::load(&d.path().join("w.yaml")).unwrap();
        let (a, b) = (r.add("alice").unwrap(), r.add("bob").unwrap());
        assert_ne!(a.as_str(), b.as_str());
        let users: Vec<String> = r.entries().into_iter().map(|(u, _)| u).collect();
        assert_eq!(users, ["alice", "bob"]);
    }

    #[test]
    fn adding_an_existing_user_is_refused_and_changes_nothing() {
        let d = dir();
        let mut r = Registry::load(&d.path().join("w.yaml")).unwrap();
        let first = r.add("alice").unwrap();
        assert!(matches!(r.add("alice"), Err(RegistryError::Exists(_))));
        assert_eq!(r.entries()[0].1, first.digest(), "the existing secret must survive");
    }

    #[test]
    fn rotating_replaces_the_secret_and_needs_an_existing_user() {
        let d = dir();
        let path = d.path().join("w.yaml");
        let mut r = Registry::load(&path).unwrap();
        let old = r.add("alice").unwrap();
        let new = r.rotate("alice").unwrap();
        assert_ne!(old.digest(), new.digest());
        assert_eq!(Registry::load(&path).unwrap().entries()[0].1, new.digest());
        assert!(matches!(r.rotate("nobody"), Err(RegistryError::Unknown(_))));
    }

    #[test]
    fn removing_forgets_the_user_and_an_unknown_user_is_an_error() {
        let d = dir();
        let path = d.path().join("w.yaml");
        let mut r = Registry::load(&path).unwrap();
        r.add("alice").unwrap();
        r.add("bob").unwrap();
        r.remove("alice").unwrap();
        assert_eq!(Registry::load(&path).unwrap().users(), ["bob"]);
        assert!(matches!(r.remove("alice"), Err(RegistryError::Unknown(_))));
    }

    #[test]
    fn user_names_are_validated() {
        let d = dir();
        let mut r = Registry::load(&d.path().join("w.yaml")).unwrap();
        for bad in ["", "a\nb", "tab\t", &"x".repeat(129)] {
            assert!(matches!(r.add(bad), Err(RegistryError::BadUser(_))), "{bad:?}");
        }
        assert!(r.add(&"x".repeat(128)).is_ok());
        assert!(r.add("josé 张伟").is_ok(), "ordinary non-ASCII names are fine");
    }

    #[test]
    fn a_file_that_cannot_be_understood_is_an_error_not_an_empty_registry() {
        let d = dir();
        let good = WorkerSecret::generate().digest().to_hex();
        for (label, body) in [
            ("not yaml", "workers: [unclosed".to_string()),
            ("unknown field", "workers: {}\nextra: 1\n".to_string()),
            (
                "unknown field in entry",
                format!("workers:\n  a:\n    digest: {good}\n    note: x\n"),
            ),
            ("short digest", "workers:\n  a:\n    digest: abc\n".to_string()),
            ("uppercase digest", format!("workers:\n  a:\n    digest: {}\n", good.to_uppercase())),
            ("bad user name", format!("workers:\n  \"a\\nb\":\n    digest: {good}\n")),
        ] {
            let path = d.path().join(format!("{}.yaml", label.replace(' ', "_")));
            std::fs::write(&path, body).unwrap();
            assert!(matches!(Registry::load(&path), Err(RegistryError::Invalid { .. })), "{label}");
        }
    }

    #[test]
    fn a_failed_save_leaves_memory_and_disk_as_they_were() {
        let d = dir();
        let path = d.path().join("w.yaml");
        let mut r = Registry::load(&path).unwrap();
        r.add("alice").unwrap();
        // Make the directory unwritable so the next save fails.
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let can_still_write = std::fs::write(d.path().join("probe"), "x").is_ok();
        if !can_still_write {
            assert!(matches!(r.add("bob"), Err(RegistryError::Write { .. })));
            assert_eq!(r.users(), ["alice"], "bob must not appear in memory if he was not saved");
            assert!(matches!(r.remove("alice"), Err(RegistryError::Write { .. })));
            assert_eq!(
                r.users(),
                ["alice"],
                "alice must not vanish from memory if the save failed"
            );
        }
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(Registry::load(&path).unwrap().users(), ["alice"]);
    }

    #[test]
    fn a_failed_save_leaves_no_temporary_file_either() {
        let d = dir();
        let path = d.path().join("w.yaml");
        let mut r = Registry::load(&path).unwrap();
        r.add("alice").unwrap();
        // Make the rename fail: the registry path is now a non-empty directory.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("occupied"), "x").unwrap();
        assert!(matches!(r.add("bob"), Err(RegistryError::Write { .. })));
        let leftovers: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "the half-written file must be removed: {leftovers:?}");
    }

    #[test]
    fn no_temporary_file_is_left_behind() {
        let d = dir();
        let path = d.path().join("w.yaml");
        let mut r = Registry::load(&path).unwrap();
        r.add("alice").unwrap();
        r.rotate("alice").unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
}
