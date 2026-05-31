//! Script signing functionality.
//!
//! Provides functions for signing Drift script files with Ed25519 signatures.
//! Signatures are appended to the end of the file as a comment line.

use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey};
use sha2::{Digest, Sha512};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

use crate::keygen::{load_signing_key, KeyError};

/// The prefix used for signature lines in Drift script files.
pub const SIGNATURE_PREFIX: &str = "# drift-sig:";

/// Errors that can occur during script signing operations.
#[derive(Error, Debug)]
pub enum SignError {
    #[error("Failed to read script file: {0}")]
    ReadFailed(PathBuf, #[source] std::io::Error),

    #[error("Failed to write script file: {0}")]
    WriteFailed(PathBuf, #[source] std::io::Error),

    #[error("Key loading failed: {0}")]
    KeyLoadFailed(#[from] KeyError),

    #[error("Script has no content to sign")]
    EmptyScript,
}

/// Extracts the content to be signed from a script file.
///
/// Removes any existing signature lines and trailing newlines,
/// then normalizes line endings to ensure consistent signing.
pub fn extract_signable_content(content: &str) -> String {
    let lines: Vec<&str> = content
        .lines()
        .filter(|line| !line.starts_with(SIGNATURE_PREFIX))
        .collect();

    let mut result = lines.join("\n");

    if !result.is_empty() && !result.ends_with('\n') {
        result.push('\n');
    }

    result
}

/// Signs content with the given signing key and returns the base64-encoded signature.
pub fn sign_content(signing_key: &SigningKey, content: &str) -> String {
    let mut hasher = Sha512::new();
    hasher.update(content.as_bytes());
    let hash = hasher.finalize();

    let signature: Signature = signing_key.sign(&hash);
    base64_encode(&signature.to_bytes())
}

/// Signs a Drift script file using the default signing key.
///
/// Reads the file, removes any existing signatures, signs the content,
/// and appends the new signature line to the file.
pub fn sign_script(script_path: &Path) -> Result<(), SignError> {
    let signing_key = load_signing_key()?;
    sign_script_with_key(script_path, &signing_key)
}

/// Signs a Drift script file using a specific signing key.
pub fn sign_script_with_key(script_path: &Path, signing_key: &SigningKey) -> Result<(), SignError> {
    let content = fs::read_to_string(script_path)
        .map_err(|e| SignError::ReadFailed(script_path.to_path_buf(), e))?;

    if content.trim().is_empty() {
        return Err(SignError::EmptyScript);
    }

    let signable_content = extract_signable_content(&content);

    if signable_content.trim().is_empty() {
        return Err(SignError::EmptyScript);
    }

    let signature = sign_content(signing_key, &signable_content);

    let mut new_content = signable_content;
    if !new_content.ends_with('\n') {
        new_content.push('\n');
    }
    new_content.push_str(SIGNATURE_PREFIX);
    new_content.push(' ');
    new_content.push_str(&signature);
    new_content.push('\n');

    fs::write(script_path, new_content)
        .map_err(|e| SignError::WriteFailed(script_path.to_path_buf(), e))?;

    Ok(())
}

fn base64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keygen::generate_keypair_at;
    use ed25519_dalek::{SigningKey, Verifier, VerifyingKey};
    use tempfile::tempdir;

    fn create_test_script(dir: &tempfile::TempDir, name: &str, content: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, content).unwrap();
        path
    }

    fn generate_test_keypair(dir: &tempfile::TempDir) -> SigningKey {
        let priv_path = dir.path().join("test_key");
        let pub_path = dir.path().join("test_key.pub");
        generate_keypair_at(&priv_path, &pub_path).unwrap();
        crate::keygen::load_signing_key_from(&priv_path).unwrap()
    }

    #[test]
    fn test_extract_signable_content_removes_signature() {
        let content = "const x = 42;\nconsole.log(x);\n# drift-sig: abc123\n";
        let result = extract_signable_content(content);
        assert!(!result.contains(SIGNATURE_PREFIX));
        assert!(result.contains("const x = 42;"));
        assert!(result.contains("console.log(x);"));
    }

    #[test]
    fn test_extract_signable_content_no_signature() {
        let content = "const x = 42;\nconsole.log(x);\n";
        let result = extract_signable_content(content);
        assert_eq!(result, content);
    }

    #[test]
    fn test_extract_signable_content_multiple_signatures() {
        let content = "const x = 42;\n# drift-sig: first\nconsole.log(x);\n# drift-sig: second\n";
        let result = extract_signable_content(content);
        assert!(!result.contains("first"));
        assert!(!result.contains("second"));
        assert!(result.contains("const x = 42;"));
        assert!(result.contains("console.log(x);"));
    }

    #[test]
    fn test_extract_signable_content_preserves_trailing_newline() {
        let content = "const x = 42;";
        let result = extract_signable_content(content);
        assert!(result.ends_with('\n'));
        assert_eq!(result, "const x = 42;\n");
    }

    #[test]
    fn test_sign_and_verify_content() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir);

        let content = "const x = 42;\nconsole.log(x);\n";
        let signature = sign_content(&signing_key, content);

        assert!(!signature.is_empty());

        let verifying_key = signing_key.verifying_key();
        let mut hasher = Sha512::new();
        hasher.update(content.as_bytes());
        let hash = hasher.finalize();

        let signature_bytes = base64::engine::general_purpose::STANDARD
            .decode(&signature)
            .unwrap();
        let signature_array: [u8; 64] = signature_bytes.try_into().unwrap();
        let sig = Signature::from_bytes(&signature_array);

        assert!(verifying_key.verify(&hash, &sig).is_ok());
    }

    #[test]
    fn test_sign_script_appends_signature() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir);

        let script_path = create_test_script(&dir, "test.drift", "const x = 42;\nconsole.log(x);\n");

        sign_script_with_key(&script_path, &signing_key).unwrap();

        let signed_content = fs::read_to_string(&script_path).unwrap();
        assert!(signed_content.contains(SIGNATURE_PREFIX));
        assert!(signed_content.contains("const x = 42;"));
        assert!(signed_content.contains("console.log(x);"));

        let signature_line = signed_content
            .lines()
            .find(|line| line.starts_with(SIGNATURE_PREFIX))
            .unwrap();
        let signature = signature_line.strip_prefix(SIGNATURE_PREFIX).unwrap();
        assert!(!signature.is_empty());
    }

    #[test]
    fn test_sign_script_replaces_existing_signature() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir);

        let original_sig = "# drift-sig: OLD_SIGNATURE\n";
        let script_content = "const x = 42;\nconsole.log(x);\n".to_string() + original_sig;
        let script_path = create_test_script(&dir, "test.drift", &script_content);

        sign_script_with_key(&script_path, &signing_key).unwrap();

        let signed_content = fs::read_to_string(&script_path).unwrap();
        assert!(!signed_content.contains("OLD_SIGNATURE"));

        let signature_count = signed_content
            .lines()
            .filter(|line| line.starts_with(SIGNATURE_PREFIX))
            .count();
        assert_eq!(signature_count, 1);
    }

    #[test]
    fn test_sign_script_empty_content() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir);

        let script_path = create_test_script(&dir, "empty.drift", "");
        let result = sign_script_with_key(&script_path, &signing_key);
        assert!(matches!(result, Err(SignError::EmptyScript)));
    }

    #[test]
    fn test_sign_script_only_signature_lines() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir);

        let script_path = create_test_script(&dir, "only_sig.drift", "# drift-sig: abc\n");
        let result = sign_script_with_key(&script_path, &signing_key);
        assert!(matches!(result, Err(SignError::EmptyScript)));
    }

    #[test]
    fn test_sign_script_preserves_normalized_newlines() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir);

        let script_path =
            create_test_script(&dir, "test.drift", "const x = 42;\r\nconsole.log(x);\r\n");

        sign_script_with_key(&script_path, &signing_key).unwrap();

        let signed_content = fs::read_to_string(&script_path).unwrap();
        let signable = extract_signable_content(&signed_content);
        let signature = sign_content(&signing_key, &signable);

        assert!(signed_content.contains(&format!("{} {}", SIGNATURE_PREFIX, signature)));
    }

    #[test]
    fn test_sign_different_content_produces_different_signatures() {
        let dir = tempdir().unwrap();
        let signing_key = generate_test_keypair(&dir);

        let sig1 = sign_content(&signing_key, "content one");
        let sig2 = sign_content(&signing_key, "content two");

        assert_ne!(sig1, sig2);
    }

    #[test]
    fn test_extract_signable_content_handles_whitespace_only() {
        let content = "   \n\t\n  \n";
        let result = extract_signable_content(content);
        assert_eq!(result, "   \n\t\n  \n");
    }

    #[test]
    fn test_signature_line_extraction_boundary() {
        let tests = vec![
            ("# drift-sig: abc", true),
            ("#drift-sig: abc", false),
            ("# drift-sig:abc", true),
            ("## drift-sig: abc", false),
            (" # drift-sig: abc", false),
            ("# drift-sig: ", true),
            ("# DRIFT-SIG: abc", false),
            ("# drift-sig:", true),
        ];

        for (input, expected) in tests {
            assert_eq!(
                input.starts_with(SIGNATURE_PREFIX),
                expected,
                "Failed for input: '{}'",
                input
            );
        }
    }
}
