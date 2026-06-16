//! Ed25519 key pair generation and management.
//!
//! Provides functions for generating, storing, and loading Ed25519 key pairs
//! used for signing and verifying Drift scripts.

use base64::Engine;
use ed25519_dalek::{SigningKey, VerifyingKey, PUBLIC_KEY_LENGTH, SECRET_KEY_LENGTH};
use rand::rngs::OsRng;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Errors that can occur during key generation and loading operations.
#[derive(Error, Debug)]
pub enum KeyError {
    #[error("Key pair already exists at {0}")]
    KeyAlreadyExists(PathBuf),

    #[error("Failed to create directory: {0}")]
    DirectoryCreationFailed(PathBuf, #[source] std::io::Error),

    #[error("Failed to write key file: {0}")]
    WriteFailed(PathBuf, #[source] std::io::Error),

    #[error("Failed to read key file: {0}")]
    ReadFailed(PathBuf, #[source] std::io::Error),

    #[error("Invalid private key format: {0}")]
    InvalidPrivateKey(String),

    #[error("Invalid public key format: {0}")]
    InvalidPublicKey(String),

    #[error("Home directory not found")]
    HomeDirNotFound,
}

/// Returns the default Drift keys directory: `~/.drift/keys/`.
pub fn default_keys_dir() -> Result<PathBuf, KeyError> {
    dirs::home_dir().ok_or(KeyError::HomeDirNotFound).map(|home| home.join(".drift").join("keys"))
}

/// Returns the default trusted keys directory: `~/.drift/keys/trusted/`.
pub fn default_trusted_dir() -> Result<PathBuf, KeyError> {
    default_keys_dir().map(|dir| dir.join("trusted"))
}

/// Returns the default private key path: `~/.drift/keys/drift_ed25519`.
pub fn default_private_key_path() -> Result<PathBuf, KeyError> {
    default_keys_dir().map(|dir| dir.join("drift_ed25519"))
}

/// Returns the default public key path: `~/.drift/keys/drift_ed25519.pub`.
pub fn default_public_key_path() -> Result<PathBuf, KeyError> {
    default_keys_dir().map(|dir| dir.join("drift_ed25519.pub"))
}

/// Generates a new Ed25519 key pair and saves it to the default location.
///
/// Returns the paths to the generated private and public keys.
pub fn generate_keypair() -> Result<(PathBuf, PathBuf), KeyError> {
    let keys_dir = default_keys_dir()?;
    let private_key_path = default_private_key_path()?;
    let public_key_path = default_public_key_path()?;

    if private_key_path.exists() || public_key_path.exists() {
        return Err(KeyError::KeyAlreadyExists(keys_dir));
    }

    fs::create_dir_all(&keys_dir)
        .map_err(|e| KeyError::DirectoryCreationFailed(keys_dir.clone(), e))?;

    let mut csprng = OsRng;
    let signing_key = SigningKey::generate(&mut csprng);
    let verifying_key = signing_key.verifying_key();

    fs::write(&private_key_path, signing_key.to_bytes())
        .map_err(|e| KeyError::WriteFailed(private_key_path.clone(), e))?;
    set_private_key_permissions(&private_key_path)?;

    let public_key_bytes = verifying_key.to_bytes();
    let public_key_base64 = base64_encode(&public_key_bytes);
    let mut file = fs::File::create(&public_key_path)
        .map_err(|e| KeyError::WriteFailed(public_key_path.clone(), e))?;
    writeln!(file, "{}", public_key_base64)
        .map_err(|e| KeyError::WriteFailed(public_key_path.clone(), e))?;

    Ok((private_key_path, public_key_path))
}

/// Generates a key pair at a custom location.
pub fn generate_keypair_at(
    private_key_path: &Path,
    public_key_path: &Path,
) -> Result<(), KeyError> {
    if private_key_path.exists() || public_key_path.exists() {
        return Err(KeyError::KeyAlreadyExists(private_key_path.to_path_buf()));
    }

    if let Some(parent) = private_key_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| KeyError::DirectoryCreationFailed(parent.to_path_buf(), e))?;
        }
    }

    if let Some(parent) = public_key_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| KeyError::DirectoryCreationFailed(parent.to_path_buf(), e))?;
        }
    }

    let mut csprng = OsRng;
    let signing_key = SigningKey::generate(&mut csprng);
    let verifying_key = signing_key.verifying_key();

    fs::write(private_key_path, signing_key.to_bytes())
        .map_err(|e| KeyError::WriteFailed(private_key_path.to_path_buf(), e))?;
    set_private_key_permissions(private_key_path)?;

    let public_key_bytes = verifying_key.to_bytes();
    let public_key_base64 = base64_encode(&public_key_bytes);
    let mut file = fs::File::create(public_key_path)
        .map_err(|e| KeyError::WriteFailed(public_key_path.to_path_buf(), e))?;
    writeln!(file, "{}", public_key_base64)
        .map_err(|e| KeyError::WriteFailed(public_key_path.to_path_buf(), e))?;

    Ok(())
}

/// Loads the signing key from the default path.
pub fn load_signing_key() -> Result<SigningKey, KeyError> {
    let path = default_private_key_path()?;
    load_signing_key_from(&path)
}

/// Loads a signing key from a specific path.
pub fn load_signing_key_from(path: &Path) -> Result<SigningKey, KeyError> {
    let bytes = fs::read(path).map_err(|e| KeyError::ReadFailed(path.to_path_buf(), e))?;

    if bytes.len() != SECRET_KEY_LENGTH {
        return Err(KeyError::InvalidPrivateKey(format!(
            "Expected {} bytes, got {}",
            SECRET_KEY_LENGTH,
            bytes.len()
        )));
    }

    let mut key_bytes = [0u8; SECRET_KEY_LENGTH];
    key_bytes.copy_from_slice(&bytes);
    Ok(SigningKey::from_bytes(&key_bytes))
}

/// Loads the verifying key from the default path.
pub fn load_verifying_key() -> Result<VerifyingKey, KeyError> {
    let path = default_public_key_path()?;
    load_verifying_key_from(&path)
}

/// Loads a verifying key from a specific path.
pub fn load_verifying_key_from(path: &Path) -> Result<VerifyingKey, KeyError> {
    let content =
        fs::read_to_string(path).map_err(|e| KeyError::ReadFailed(path.to_path_buf(), e))?;
    let trimmed = content.trim();

    let bytes = base64_decode(trimmed)
        .map_err(|e| KeyError::InvalidPublicKey(format!("Base64 decode failed: {}", e)))?;

    if bytes.len() != PUBLIC_KEY_LENGTH {
        return Err(KeyError::InvalidPublicKey(format!(
            "Expected {} bytes, got {}",
            PUBLIC_KEY_LENGTH,
            bytes.len()
        )));
    }

    let mut key_bytes = [0u8; PUBLIC_KEY_LENGTH];
    key_bytes.copy_from_slice(&bytes);
    VerifyingKey::from_bytes(&key_bytes)
        .map_err(|e| KeyError::InvalidPublicKey(format!("Invalid key: {}", e)))
}

/// Loads all trusted public keys from the trusted keys directory.
///
/// Returns a vector of verifying keys. Returns an empty vector if the
/// directory doesn't exist or contains no valid keys.
pub fn load_trusted_keys() -> Result<Vec<VerifyingKey>, KeyError> {
    let trusted_dir = default_trusted_dir()?;
    load_trusted_keys_from(&trusted_dir)
}

/// Loads all trusted public keys from a specific directory.
pub fn load_trusted_keys_from(trusted_dir: &Path) -> Result<Vec<VerifyingKey>, KeyError> {
    let mut keys = Vec::new();

    if !trusted_dir.exists() {
        return Ok(keys);
    }

    for entry in
        fs::read_dir(trusted_dir).map_err(|e| KeyError::ReadFailed(trusted_dir.to_path_buf(), e))?
    {
        let entry = entry.map_err(|e| KeyError::ReadFailed(trusted_dir.to_path_buf(), e))?;
        let path = entry.path();

        if path.is_file() {
            match load_verifying_key_from(&path) {
                Ok(key) => keys.push(key),
                Err(e) => {
                    tracing::warn!("Failed to load trusted key from {:?}: {}", path, e);
                }
            }
        }
    }

    Ok(keys)
}

/// Restricts a private key file to owner-only read/write (`0o600`) on Unix.
///
/// Ed25519 private keys must not be world- or group-readable; the default umask
/// would otherwise leave them at `0o644`. No-op on non-Unix platforms.
fn set_private_key_permissions(path: &Path) -> Result<(), KeyError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| KeyError::WriteFailed(path.to_path_buf(), e))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn base64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD.decode(s).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_generate_and_load_keypair() {
        let dir = tempdir().unwrap();
        let private_path = dir.path().join("test_key");
        let public_path = dir.path().join("test_key.pub");

        generate_keypair_at(&private_path, &public_path).unwrap();

        assert!(private_path.exists());
        assert!(public_path.exists());

        let signing_key = load_signing_key_from(&private_path).unwrap();
        let verifying_key = load_verifying_key_from(&public_path).unwrap();

        assert_eq!(signing_key.verifying_key(), verifying_key);
    }

    #[cfg(unix)]
    #[test]
    fn test_generated_private_key_has_restrictive_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let private_path = dir.path().join("test_key");
        let public_path = dir.path().join("test_key.pub");

        generate_keypair_at(&private_path, &public_path).unwrap();

        let mode = fs::metadata(&private_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "private key must be owner-only rw");
    }

    #[test]
    fn test_generate_keypair_already_exists() {
        let dir = tempdir().unwrap();
        let private_path = dir.path().join("test_key");
        let public_path = dir.path().join("test_key.pub");

        generate_keypair_at(&private_path, &public_path).unwrap();

        let result = generate_keypair_at(&private_path, &public_path);
        assert!(matches!(result, Err(KeyError::KeyAlreadyExists(_))));
    }

    #[test]
    fn test_load_signing_key_invalid_length() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join("bad_key");
        fs::write(&key_path, b"too short").unwrap();

        let result = load_signing_key_from(&key_path);
        assert!(matches!(result, Err(KeyError::InvalidPrivateKey(_))));
    }

    #[test]
    fn test_load_verifying_key_invalid_base64() {
        let dir = tempdir().unwrap();
        let key_path = dir.path().join("bad_key.pub");
        fs::write(&key_path, "not-valid-base64!!!").unwrap();

        let result = load_verifying_key_from(&key_path);
        assert!(matches!(result, Err(KeyError::InvalidPublicKey(_))));
    }

    #[test]
    fn test_load_trusted_keys_multiple() {
        let dir = tempdir().unwrap();
        let trusted_dir = dir.path().join("trusted");
        fs::create_dir_all(&trusted_dir).unwrap();

        for i in 0..3 {
            let priv_path = dir.path().join(format!("key{}", i));
            let pub_path = trusted_dir.join(format!("key{}.pub", i));
            generate_keypair_at(&priv_path, &pub_path).unwrap();
        }

        let keys = load_trusted_keys_from(&trusted_dir).unwrap();
        assert_eq!(keys.len(), 3);
    }

    #[test]
    fn test_load_trusted_keys_empty_dir() {
        let dir = tempdir().unwrap();
        let keys = load_trusted_keys_from(dir.path()).unwrap();
        assert!(keys.is_empty());
    }

    #[test]
    fn test_load_trusted_keys_nonexistent_dir() {
        let dir = tempdir().unwrap();
        let nonexistent = dir.path().join("does_not_exist");
        let keys = load_trusted_keys_from(&nonexistent).unwrap();
        assert!(keys.is_empty());
    }

    #[test]
    fn test_load_trusted_keys_skips_invalid() {
        let dir = tempdir().unwrap();
        let trusted_dir = dir.path().join("trusted");
        fs::create_dir_all(&trusted_dir).unwrap();

        let valid_priv = dir.path().join("valid_key");
        let valid_pub = trusted_dir.join("valid.pub");
        generate_keypair_at(&valid_priv, &valid_pub).unwrap();

        fs::write(trusted_dir.join("invalid.pub"), "not valid").unwrap();

        let keys = load_trusted_keys_from(&trusted_dir).unwrap();
        assert_eq!(keys.len(), 1);
    }

    #[test]
    fn test_default_paths_have_correct_structure() {
        let keys_dir = default_keys_dir().unwrap();
        assert!(keys_dir.ends_with(".drift/keys"));

        let trusted_dir = default_trusted_dir().unwrap();
        assert!(trusted_dir.ends_with(".drift/keys/trusted"));

        let priv_path = default_private_key_path().unwrap();
        assert!(priv_path.ends_with(".drift/keys/drift_ed25519"));

        let pub_path = default_public_key_path().unwrap();
        assert!(pub_path.ends_with(".drift/keys/drift_ed25519.pub"));
    }
}
