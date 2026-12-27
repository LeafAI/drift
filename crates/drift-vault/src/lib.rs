//! drift's own secrets (model API keys and the like) in one encrypted file.
//!
//! - The passphrase goes through Argon2id and unwraps a random 32-byte seed, which is the
//!   vault's X-Wing (X25519 + ML-KEM-768) private key. The passphrase is never stored.
//! - Every save encapsulates to the vault's public key and encrypts all secrets, names
//!   included, with XChaCha20-Poly1305. The key also depends on the seed, so nobody can
//!   forge a file knowing only the public key.
//!
//! It does not protect against code running as the same user while drift is unlocked,
//! against a guessable passphrase, or against someone putting back an older copy of the file.

pub mod config_edit;
mod crypto;
mod store;
#[cfg(unix)]
pub mod unlock;

pub use store::{MIN_PASSPHRASE_CHARS, Secrets, Vault, check_passphrase};
pub use zeroize::Zeroizing;

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("no vault at {0}; create one with `drift vault init`")]
    Missing(std::path::PathBuf),
    #[error("a vault already exists at {0}")]
    Exists(std::path::PathBuf),
    /// Deliberately one message: a wrong passphrase and a modified file look the same.
    #[error("wrong passphrase, or the vault file was modified")]
    Unlock,
    #[error("the vault was changed and this process can no longer open it; restart drift")]
    Stale,
    #[error("not a drift vault file: {0}")]
    Format(String),
    #[error("the vault has no secret named `{0}`")]
    NoEntry(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{action} {path}: {source}")]
    Io { action: &'static str, path: std::path::PathBuf, source: std::io::Error },
    #[error("the system random number generator failed")]
    Random,
}

pub type Result<T> = std::result::Result<T, VaultError>;
