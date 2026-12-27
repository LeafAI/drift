use crate::crypto::{self, Blob, Enveloped, KdfParams, Key, Sealed};
use crate::{Result, VaultError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// The passphrase is the only thing between a stolen file and its content.
pub const MIN_PASSPHRASE_CHARS: usize = 16;

/// Secrets by name. The values are wiped from memory when dropped.
pub type Secrets = BTreeMap<String, Zeroizing<String>>;

const FORMAT: &str = "drift-vault";
const VERSION: u32 = 1;
const KEM: &str = "X25519+ML-KEM-768 (X-Wing)";
const SEED_CONTEXT: &str = "drift-vault v1 seed";
const AUTH_PURPOSE: &str = "drift-vault v1 writer";
const BODY_PURPOSE: &str = "drift-vault v1 body";

/// Authenticated along with everything encrypted, so none of it can be altered.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Header {
    format: String,
    version: u32,
    kem: String,
    kdf: KdfParams,
    salt: Blob,
    public_key: Blob,
}

impl Header {
    fn context(&self, purpose: &str) -> Vec<u8> {
        let mut out = purpose.as_bytes().to_vec();
        out.push(0);
        out.extend(serde_json::to_vec(self).expect("a header always serializes"));
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultFile {
    header: Header,
    seed: Sealed,
    body: Enveloped,
}

/// An unlocked vault. It holds the private key, not the secrets: those are read from the
/// file on each use, so a change made by another process is seen.
pub struct Vault {
    path: PathBuf,
    seed: Key,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vault").field("path", &self.path).finish_non_exhaustive()
    }
}

impl Vault {
    pub fn create(path: &Path, passphrase: &str) -> Result<Self> {
        Self::create_with(path, passphrase, KdfParams::STANDARD)
    }

    pub(crate) fn create_with(path: &Path, passphrase: &str, kdf: KdfParams) -> Result<Self> {
        check_passphrase(passphrase)?;
        let _lock = lock(path)?;
        if path.exists() {
            return Err(VaultError::Exists(path.into()));
        }
        Self::write_new(path, passphrase, kdf, &Secrets::new())
    }

    pub fn unlock(path: &Path, passphrase: &str) -> Result<Self> {
        let file = read(path)?;
        let key = crypto::passphrase_key(passphrase, &file.header.salt.0, file.header.kdf)?;
        let seed = crypto::open(&key, &file.seed, &file.header.context(SEED_CONTEXT))
            .ok_or(VaultError::Unlock)?;
        let seed = <[u8; 32]>::try_from(seed.as_slice()).map_err(|_| VaultError::Unlock)?;
        let vault = Self { path: path.into(), seed: Zeroizing::new(seed) };
        vault.open_body(&file).ok_or(VaultError::Unlock)?;
        Ok(vault)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn secrets(&self) -> Result<Secrets> {
        self.open_body(&read(&self.path)?).ok_or(VaultError::Stale)
    }

    pub fn get(&self, name: &str) -> Result<Zeroizing<String>> {
        self.secrets()?.remove(name).ok_or_else(|| VaultError::NoEntry(name.into()))
    }

    /// Changes the secrets under a lock. Nothing is written if `change` fails.
    pub fn update<T>(&self, change: impl FnOnce(&mut Secrets) -> Result<T>) -> Result<T> {
        let _lock = lock(&self.path)?;
        let file = read(&self.path)?;
        let mut secrets = self.open_body(&file).ok_or(VaultError::Stale)?;
        let out = change(&mut secrets)?;
        secrets.keys().try_for_each(|name| check_name(name))?;
        self.write(file.header, file.seed, &secrets)?;
        Ok(out)
    }

    /// Moves the secrets under a new passphrase and a new private key, so an old copy of
    /// the file with the old passphrase opens nothing saved from now on. Other processes
    /// that hold this vault open have to unlock it again.
    pub fn change_passphrase(&self, passphrase: &str) -> Result<Self> {
        self.change_passphrase_with(passphrase, KdfParams::STANDARD)
    }

    pub(crate) fn change_passphrase_with(&self, passphrase: &str, kdf: KdfParams) -> Result<Self> {
        check_passphrase(passphrase)?;
        let _lock = lock(&self.path)?;
        Self::write_new(&self.path, passphrase, kdf, &self.secrets()?)
    }

    fn write_new(path: &Path, passphrase: &str, kdf: KdfParams, secrets: &Secrets) -> Result<Self> {
        let vault = Self { path: path.into(), seed: Zeroizing::new(crypto::random()?) };
        let salt: [u8; 16] = crypto::random()?;
        let header = Header {
            format: FORMAT.into(),
            version: VERSION,
            kem: KEM.into(),
            kdf,
            salt: Blob(salt.to_vec()),
            public_key: Blob(crypto::public_key(&vault.seed)),
        };
        let key = crypto::passphrase_key(passphrase, &salt, kdf)?;
        let seed = crypto::seal(&key, &*vault.seed, &header.context(SEED_CONTEXT))?;
        vault.write(header, seed, secrets)?;
        Ok(vault)
    }

    fn writer_key(&self) -> Key {
        crypto::derive(&*self.seed, AUTH_PURPOSE)
    }

    fn open_body(&self, file: &VaultFile) -> Option<Secrets> {
        let context = file.header.context(BODY_PURPOSE);
        let writer = self.writer_key();
        let plain = crypto::open_with(&self.seed, &*writer, &file.body, &context, BODY_PURPOSE)?;
        serde_json::from_slice(&plain).ok()
    }

    fn write(&self, header: Header, seed: Sealed, secrets: &Secrets) -> Result<()> {
        let plain = Zeroizing::new(
            serde_json::to_vec(secrets).map_err(|e| VaultError::Invalid(e.to_string()))?,
        );
        let context = header.context(BODY_PURPOSE);
        // To our own key as computed from the seed, not to whatever the file claims.
        let public = crypto::public_key(&self.seed);
        let writer = self.writer_key();
        let body = crypto::seal_to(&public, &*writer, &plain, &context, BODY_PURPOSE)?;
        let file = VaultFile { header, seed, body };
        let text = serde_json::to_vec_pretty(&file).expect("a vault file always serializes");
        write_atomic(&self.path, &text, None)
    }
}

pub(crate) fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 200 || name.chars().any(char::is_control) {
        return Err(VaultError::Invalid(
            "a name is 1 to 200 bytes without control characters".into(),
        ));
    }
    Ok(())
}

pub fn check_passphrase(passphrase: &str) -> Result<()> {
    if passphrase.chars().count() < MIN_PASSPHRASE_CHARS {
        return Err(VaultError::Invalid(format!(
            "the passphrase needs at least {MIN_PASSPHRASE_CHARS} characters; several random \
             words work well"
        )));
    }
    Ok(())
}

fn io(action: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> VaultError {
    let path = path.to_path_buf();
    move |source| VaultError::Io { action, path, source }
}

fn read(path: &Path) -> Result<VaultFile> {
    let text = match fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(VaultError::Missing(path.into()));
        }
        other => other.map_err(io("cannot read", path))?,
    };
    let file: VaultFile =
        serde_json::from_slice(&text).map_err(|e| VaultError::Format(e.to_string()))?;
    if file.header.format != FORMAT || file.header.version != VERSION {
        return Err(VaultError::Format("unknown format or version".into()));
    }
    Ok(file)
}

/// Held for a read-change-write. On its own file, because saving replaces the vault's.
fn lock(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(io("cannot create", dir))?;
    }
    let lock_path = path.with_extension("lock");
    let file = private_options()
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(io("cannot open", &lock_path))?;
    file.lock().map_err(io("cannot lock", &lock_path))?;
    Ok(file)
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Replaces `path` in one step, so a crash leaves the old file or the new one. The file is
/// private to its owner unless `permissions` says otherwise.
pub(crate) fn write_atomic(
    path: &Path,
    bytes: &[u8],
    permissions: Option<fs::Permissions>,
) -> Result<()> {
    let suffix = u64::from_le_bytes(crypto::random()?);
    let temp = path.with_extension(format!("{suffix:016x}.tmp"));
    let written = private_options().create_new(true).open(&temp).and_then(|mut file| {
        file.write_all(bytes)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        fs::rename(&temp, path)
    });
    written.map_err(|source| {
        let _ = fs::remove_file(&temp);
        VaultError::Io { action: "cannot write", path: path.into(), source }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const FAST: KdfParams = KdfParams { memory_kib: 64, iterations: 1, lanes: 1 };
    pub(crate) const PASS: &str = "correct horse battery";

    pub(crate) fn vault(dir: &Path, name: &str) -> Vault {
        Vault::create_with(&dir.join(name), PASS, FAST).unwrap()
    }

    fn add(v: &Vault, name: &str, value: &str) {
        v.update(|s| {
            s.insert(name.into(), value.to_string().into());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_saved_secret_comes_back_and_the_file_shows_neither_value_nor_name() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        add(&v, "anthropic", "sk-very-secret");
        let again = Vault::unlock(v.path(), PASS).unwrap();
        assert_eq!(again.get("anthropic").unwrap().as_str(), "sk-very-secret");
        let text = fs::read_to_string(v.path()).unwrap();
        assert!(!text.contains("anthropic") && !text.contains("very-secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(v.path()).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_wrong_or_short_passphrase_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        assert!(matches!(
            Vault::unlock(v.path(), "correct horse batterz"),
            Err(VaultError::Unlock)
        ));
        assert!(matches!(
            Vault::create_with(&dir.path().join("w"), "short", FAST),
            Err(VaultError::Invalid(_))
        ));
        assert!(matches!(Vault::create_with(v.path(), PASS, FAST), Err(VaultError::Exists(_))));
        assert!(matches!(Vault::unlock(&dir.path().join("x"), PASS), Err(VaultError::Missing(_))));
    }

    #[test]
    fn changing_any_part_of_the_file_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        add(&v, "a", "1");
        let original: serde_json::Value =
            serde_json::from_slice(&fs::read(v.path()).unwrap()).unwrap();
        let other = vault(dir.path(), "other");
        let foreign: serde_json::Value =
            serde_json::from_slice(&fs::read(other.path()).unwrap()).unwrap();
        for pointer in [
            "/header/salt",
            "/header/public_key",
            "/seed/nonce",
            "/seed/data",
            "/body/kem",
            "/body/nonce",
            "/body/data",
            "/header/kdf/iterations",
            "/body",
            "/seed",
        ] {
            let mut file = original.clone();
            let field = file.pointer_mut(pointer).unwrap();
            // Flip one byte of a blob; swap in another vault's part for the rest.
            *field = match field.as_str() {
                Some(text) => {
                    let mut raw = serde_json::from_value::<Blob>(text.into()).unwrap();
                    raw.0[0] ^= 1;
                    serde_json::to_value(raw).unwrap()
                }
                None if field.is_number() => 2.into(),
                None => foreign.pointer(pointer).unwrap().clone(),
            };
            fs::write(v.path(), file.to_string()).unwrap();
            assert!(matches!(Vault::unlock(v.path(), PASS), Err(VaultError::Unlock)), "{pointer}");
            assert!(pointer.starts_with("/seed") || v.secrets().is_err(), "{pointer}");
        }
        fs::write(v.path(), original.to_string()).unwrap();
        assert_eq!(v.secrets().unwrap().len(), 1);
    }

    /// The public key is in the file. Encrypting to it must not be enough to plant an entry.
    #[test]
    fn a_body_made_with_only_the_public_key_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        let mut file = read(v.path()).unwrap();
        let context = file.header.context(BODY_PURPOSE);
        for extra in [&[][..], &[0u8; 32][..]] {
            file.body =
                crypto::seal_to(&file.header.public_key.0, extra, b"{}", &context, BODY_PURPOSE)
                    .unwrap();
            fs::write(v.path(), serde_json::to_vec(&file).unwrap()).unwrap();
            assert!(matches!(Vault::unlock(v.path(), PASS), Err(VaultError::Unlock)));
        }
    }

    #[test]
    fn a_new_passphrase_also_replaces_the_private_key() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        add(&v, "a", "1");
        let new = v.change_passphrase_with("another long phrase", FAST).unwrap();
        assert!(matches!(Vault::unlock(v.path(), PASS), Err(VaultError::Unlock)));
        assert_eq!(new.get("a").unwrap().as_str(), "1");
        assert!(Vault::unlock(v.path(), "another long phrase").is_ok());
        assert!(matches!(v.get("a"), Err(VaultError::Stale)), "the old key opens nothing new");
    }

    #[test]
    fn concurrent_writers_lose_nothing_and_a_failed_change_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let v = vault(dir.path(), "v");
        std::thread::scope(|s| {
            for i in 0..8 {
                let v = &v;
                s.spawn(move || add(v, &format!("n{i}"), "x"));
            }
        });
        assert_eq!(v.secrets().unwrap().len(), 8);
        let before = fs::read(v.path()).unwrap();
        let failed = v.update(|s| -> Result<()> {
            s.clear();
            Err(VaultError::Random)
        });
        assert!(failed.is_err());
        assert_eq!(fs::read(v.path()).unwrap(), before);
    }

    #[test]
    fn a_file_asking_for_absurd_memory_is_refused() {
        let huge = KdfParams { memory_kib: u32::MAX, iterations: 1, lanes: 1 };
        assert!(matches!(crypto::passphrase_key("x", &[0; 16], huge), Err(VaultError::Format(_))));
    }
}
