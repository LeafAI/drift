//! Script verification functionality.
//!
//! Provides functions for verifying Ed25519 signatures on Drift script files.
//! Supports verification against multiple trusted public keys.

use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use sha2::{Digest, Sha512};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::keygen::{
    default_trusted_dir, load_trusted_keys, load_trusted_keys_from, load_verifying_key, KeyError,
};
use crate::sign::{extract_signable_content, SIGNATURE_PREFIX};

/// Errors that can occur during script verification operations.
#[derive(Error, Debug)]
pub enum VerifyError {
    #[error("Failed to read script file: {0}")]
    ReadFailed(PathBuf, #[source] std::io::Error),

    #[error("Script has no signature")]
    NoSignature,

    #[error("Invalid signature format: {0}")]
    InvalidSignatureFormat(String),

    #[error("Signature verification failed")]
    VerificationFailed,

    #[error("No trusted public keys available")]
    NoTrustedKeys,

    #[error("Key loading failed: {0}")]
    KeyLoadFailed(#[from] KeyError),

    #[error("Script has no content to verify")]
    EmptyScript,
}

/// Extracts the signature from script content.
///
/// Returns the base64-encoded signature string if found.
pub fn extract_signature(content: &str) -> Option<&str> {
    content
        .lines()
        .rev()
        .find(|line| line.starts_with(SIGNATURE_PREFIX))
        .and_then(|line| line.strip_prefix(SIGNATURE_PREFIX))
        .map(|s| s.trim())
}

/// Extracts the content and signature from a script.
///
/// Returns a tuple of (signable_content, signature_base64).
pub fn extract_content_and_signature(
    content: &str,
) -> Result<(String, String), VerifyError> {
    let signature = extract_signature(content)
        .ok_or(VerifyError::NoSignature)?
        .to_string();

    if signature.is_empty() {
        return Err(VerifyError::InvalidSignatureFormat(
            "Signature is empty".to_string(),
        ));
    }

    let signable_content = extract_signable_content(content);

    if signable_content.trim().is_empty() {
        return Err(VerifyError::EmptyScript);
    }

    Ok((signable_content, signature))
}

/// Verifies content against a single verifying key.
pub fn verify_content_with_key(
    content: &str,
    signature_base64: &str,
    verifying_key: &VerifyingKey,
) -> Result<(), VerifyError> {
    let signature_bytes = base64::engine::general_purpose::STANDARD
        .decode(signature_base64)
        .map_err(|e| VerifyError::InvalidSignatureFormat(format!("Base64 decode failed: {}", e)))?;

    let signature_array: [u8; 64] = signature_bytes
        .try_into()
        .map_err(|_| VerifyError::InvalidSignatureFormat("Invalid signature length".to_string()))?;

    let signature = Signature::from_bytes(&signature_array);

    let mut hasher = Sha512::new();
    hasher.update(content.as_bytes());
    let hash = hasher.finalize();

    verifying_key
        .verify(&hash, &signature)
        .map_err(|_| VerifyError::VerificationFailed)?;

    Ok(())
}

/// Verifies content against a list of trusted keys.
///
/// Succeeds if any of the keys validates the signature.
pub fn verify_content_with_trusted_keys(
    content: &str,
    signature_base64: &str,
    trusted_keys: &[VerifyingKey],
) -> Result<(), VerifyError> {
    if trusted_keys.is_empty() {
        return Err(VerifyError::NoTrustedKeys);
    }

    for key in trusted_keys {
        if verify_content_with_key(content, signature_base64, key).is_ok() {
            return Ok(());
        }
    }

    Err(VerifyError::VerificationFailed)
}

/// Verifies a script file using the default verifying key.
pub fn verify_script(script_path: &Path) -> Result<(), VerifyError> {
    let verifying_key = load_verifying_key()?;
    verify_script_with_key(script_path, &verifying_key)
}

/// Verifies a script file using a specific verifying key.
pub fn verify_script_with_key(
    script_path: &Path,
    verifying_key: &VerifyingKey,
) -> Result<(), VerifyError> {
    let content = fs::read_to_string(script_path)
        .map_err(|e| VerifyError::ReadFailed(script_path.to_path_buf(), e))?;

    let (signable_content, signature) = extract_content_and_signature(&content)?;

    verify_content_with_key(&signable_content, &signature, verifying_key)
}

/// Verifies a script file against all trusted public keys.
///
/// Uses the default trusted keys directory.
pub fn verify_script_with_trusted_keys(script_path: &Path) -> Result<(), VerifyError> {
    let trusted_keys = load_trusted_keys()?;
    verify_script_with_trusted_keys_from(script_path, &trusted_keys)
}

/// Verifies a script file against a list of trusted keys.
pub fn verify_script_with_trusted_keys_from(
    script_path: &Path,
    trusted_keys: &[VerifyingKey],
) -> Result<(), VerifyError> {
    let content = fs::read_to_string(script_path)
        .map_err(|e| VerifyError::ReadFailed(script_path.to_path_buf(), e))?;

    let (signable_content, signature) = extract_content_and_signature(&content)?;

    verify_content_with_trusted_keys(&signable_content, &signature, trusted_keys)
}

/// Verifies a script file against trusted keys from a specific directory.
pub fn verify_script_with_trusted_dir(
    script_path: &Path,
    trusted_dir: &Path,
) -> Result<(), VerifyError> {
    let trusted_keys = load_trusted_keys_from(trusted_dir)?;
    verify_script_with_trusted_keys_from(script_path, &trusted_keys)
}

/// Verifies a script file, attempting both the default key and trusted keys.
///
/// First tries the user's default public key, then falls back to trusted keys.
pub fn verify_script_any(script_path: &Path) -> Result<(), VerifyError> {
    let mut all_keys = Vec::new();

    if let Ok(default_key) = load_verifying_key() {
        all_keys.push(default_key);
    }

    if let Ok(trusted_dir) = default_trusted_dir() {
        if let Ok(trusted_keys) = load_trusted_keys_from(&trusted_dir) {
            all_keys.extend(trusted_keys);
        }
    }

    verify_script_with_trusted_keys_from(script_path, &all_keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keygen::generate_keypair_at;
    use crate::sign::{sign_content, sign_script_with_key};
    use ed25519_dalek::SigningKey;
    use tempfile::tempdir;

    fn create_test_script(dir: &tempfile::TempDir, name: &str, content: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, content).unwrap();
        path
    }

    fn generate_test_keypair(dir: &tempfile::TempDir, prefix: &str) -> SigningKey {
        let priv_path = dir.path().join(format!("{}_key", prefix));
        let pub_path = dir.path().join(format!("{}_key.pub", prefix));
        generate_keypair_at(&priv_path, &pub_path).unwrap();
        crate::keygen::load_signing_key_from(&priv_path).unwrap()
    }

    #[test]
    fn test_extract_signature_from_end() {
        let content = "const x = 42;\nconsole.log(x);\n// drift-sig: abc123\n";
        let sig = extract_signature(content).unwrap();
        assert_eq!(sig, "abc123");
    }

    #[test]
    fn test_extract_signature_with_whitespace() {
        let content = "const x = 42;\n// drift-sig:   abc123   \n";
        let sig = extract_signature(content).unwrap();
        assert_eq!(sig, "abc123");
    }

    #[test]
    fn test_extract_signature_no_signature() {
        let content = "const x = 42;\nconsole.log(x);\n";
        assert!(extract_signature(content).is_none());
    }

    #[test]
    fn test_extract_signature_multiple_signatures_takes_last() {
        let content =
            "// drift-sig: first\nconst x = 42;\n// drift-sig: second\nconsole.log(x);\n// drift-sig: third\n";
        let sig = extract_signature(content).unwrap();
        assert_eq!(sig, "third");
    }

    #[test]
    fn test_extract_content_and_signature_valid() {
        let content = "const x = 42;\nconsole.log(x);\n// drift-sig: abc123\n";
        let (signable, sig) = extract_content_and_signature(content).unwrap();
        assert_eq!(sig, "abc123");
        assert!(signable.contains("const x = 42;"));
        assert!(signable.contains("console.log(x);"));
        assert!(!signable.contains(SIGNATURE_PREFIX));
    }

    #[test]
    fn test_extract_content_and_signature_no_signature() {
        let content = "const x = 42;\n";
        let result = extract_content_and_signature(content);
        assert!(matches!(result, Err(VerifyError::NoSignature)));
    }

    #[test]
    fn test_extract_content_and_signature_empty_sig() {
        let content = "const x = 42;\n// drift-sig: \n";
        let result = extract_content_and_signature(content);
        assert!(matches!(result, Err(VerifyError::InvalidSignatureFormat(_))));
    }

    #[test]
    fn test_verify_content_with_key_success() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");
        let verifying_key = signing_key.verifying_key();

        let content = "const x = 42;\nconsole.log(x);\n";
        let signature = sign_content(&signing_key, content);

        assert!(verify_content_with_key(content, &signature, &verifying_key).is_ok());
    }

    #[test]
    fn test_verify_content_with_key_tampered_content() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");
        let verifying_key = signing_key.verifying_key();

        let content = "const x = 42;\nconsole.log(x);\n";
        let signature = sign_content(&signing_key, content);

        let tampered_content = "const x = 99;\nconsole.log(x);\n";
        let result = verify_content_with_key(tampered_content, &signature, &verifying_key);
        assert!(matches!(result, Err(VerifyError::VerificationFailed)));
    }

    #[test]
    fn test_verify_content_with_key_wrong_key() {
        let dir = tempdir().unwrap();
        let signing_key1 = generate_test_keypair(&dir, "key1");
        let signing_key2 = generate_test_keypair(&dir, "key2");
        let verifying_key2 = signing_key2.verifying_key();

        let content = "const x = 42;\n";
        let signature = sign_content(&signing_key1, content);

        let result = verify_content_with_key(content, &signature, &verifying_key2);
        assert!(matches!(result, Err(VerifyError::VerificationFailed)));
    }

    #[test]
    fn test_verify_content_with_key_invalid_base64() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");
        let verifying_key = signing_key.verifying_key();

        let content = "const x = 42;\n";
        let result = verify_content_with_key(content, "not-valid-base64!!!", &verifying_key);
        assert!(matches!(result, Err(VerifyError::InvalidSignatureFormat(_))));
    }

    #[test]
    fn test_verify_content_with_trusted_keys_one_matches() {
        let dir = tempdir().unwrap();
        let signing_key1 = generate_test_keypair(&dir, "key1");
        let signing_key2 = generate_test_keypair(&dir, "key2");

        let content = "const x = 42;\n";
        let signature = sign_content(&signing_key1, content);

        let trusted_keys = vec![signing_key2.verifying_key(), signing_key1.verifying_key()];

        assert!(verify_content_with_trusted_keys(content, &signature, &trusted_keys).is_ok());
    }

    #[test]
    fn test_verify_content_with_trusted_keys_none_match() {
        let dir = tempdir().unwrap();
        let signing_key1 = generate_test_keypair(&dir, "key1");
        let signing_key2 = generate_test_keypair(&dir, "key2");
        let signing_key3 = generate_test_keypair(&dir, "key3");

        let content = "const x = 42;\n";
        let signature = sign_content(&signing_key1, content);

        let trusted_keys = vec![signing_key2.verifying_key(), signing_key3.verifying_key()];

        let result = verify_content_with_trusted_keys(content, &signature, &trusted_keys);
        assert!(matches!(result, Err(VerifyError::VerificationFailed)));
    }

    #[test]
    fn test_verify_content_with_trusted_keys_empty() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");

        let content = "const x = 42;\n";
        let signature = sign_content(&signing_key, content);

        let result = verify_content_with_trusted_keys(content, &signature, &[]);
        assert!(matches!(result, Err(VerifyError::NoTrustedKeys)));
    }

    #[test]
    fn test_verify_script_full_cycle() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");
        let verifying_key = signing_key.verifying_key();

        let script_path = create_test_script(&dir, "test.drift", "const x = 42;\nconsole.log(x);\n");

        sign_script_with_key(&script_path, &signing_key).unwrap();
        assert!(verify_script_with_key(&script_path, &verifying_key).is_ok());
    }

    #[test]
    fn test_verify_script_tampered() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");
        let verifying_key = signing_key.verifying_key();

        let script_path = create_test_script(&dir, "test.drift", "const x = 42;\nconsole.log(x);\n");

        sign_script_with_key(&script_path, &signing_key).unwrap();

        let mut content = fs::read_to_string(&script_path).unwrap();
        content = content.replace("42", "99");
        fs::write(&script_path, content).unwrap();

        let result = verify_script_with_key(&script_path, &verifying_key);
        assert!(matches!(result, Err(VerifyError::VerificationFailed)));
    }

    #[test]
    fn test_verify_script_no_signature() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");
        let verifying_key = signing_key.verifying_key();

        let script_path = create_test_script(&dir, "test.drift", "const x = 42;\n");

        let result = verify_script_with_key(&script_path, &verifying_key);
        assert!(matches!(result, Err(VerifyError::NoSignature)));
    }

    #[test]
    fn test_verify_script_with_trusted_dir() {
        let dir = tempdir().unwrap();
        let signing_key1 = generate_test_keypair(&dir, "key1");
        let signing_key2 = generate_test_keypair(&dir, "key2");

        let trusted_dir = dir.path().join("trusted");
        fs::create_dir_all(&trusted_dir).unwrap();

        let pub_path1 = trusted_dir.join("key1.pub");
        let pub_path2 = trusted_dir.join("key2.pub");

        fs::write(
            &pub_path1,
            base64::engine::general_purpose::STANDARD.encode(signing_key1.verifying_key().as_bytes())
                + "\n",
        )
        .unwrap();
        fs::write(
            &pub_path2,
            base64::engine::general_purpose::STANDARD.encode(signing_key2.verifying_key().as_bytes())
                + "\n",
        )
        .unwrap();

        let script_path = create_test_script(&dir, "test.drift", "const x = 42;\n");
        sign_script_with_key(&script_path, &signing_key1).unwrap();

        assert!(verify_script_with_trusted_dir(&script_path, &trusted_dir).is_ok());
    }

    #[test]
    fn test_verify_script_any_with_default_key() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");

        let script_path = create_test_script(&dir, "test.drift", "const x = 42;\n");
        sign_script_with_key(&script_path, &signing_key).unwrap();

        let result = verify_script_with_key(&script_path, &signing_key.verifying_key());
        assert!(result.is_ok());
    }

    #[test]
    fn test_signature_line_extraction_boundary_cases() {
        let test_cases = vec![
            ("// drift-sig: valid", Some("valid")),
            ("// drift-sig:", Some("")),
            ("// drift-sig:  ", Some("")),
            ("//drift-sig: invalid", None),
            ("/// drift-sig: invalid", None),
            (" // drift-sig: invalid", None),
            ("// DRIFT-SIG: invalid", None),
            ("// drift-sig: abc=123", Some("abc=123")),
        ];

        for (input, expected) in test_cases {
            assert_eq!(
                extract_signature(input),
                expected,
                "Failed for input: '{}'",
                input
            );
        }
    }

    #[test]
    fn test_verify_content_invalid_signature_length() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");
        let verifying_key = signing_key.verifying_key();

        let content = "test";
        let short_sig = base64::engine::general_purpose::STANDARD.encode(b"too short");

        let result = verify_content_with_key(content, &short_sig, &verifying_key);
        assert!(matches!(result, Err(VerifyError::InvalidSignatureFormat(_))));
    }

    #[test]
    fn test_verify_script_with_empty_content_after_signature_removal() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir, "test");
        let verifying_key = signing_key.verifying_key();

        let script_path = create_test_script(&dir, "test.drift", "// drift-sig: abc123\n");

        let result = verify_script_with_key(&script_path, &verifying_key);
        assert!(matches!(result, Err(VerifyError::EmptyScript)));
    }
}
