//! Drift Script Signing
//!
//! Ed25519-based script signing and verification for the Drift AI agent framework.
//!
//! This crate provides functionality to:
//! - Generate and manage Ed25519 key pairs
//! - Sign Drift script files (.drift) with cryptographic signatures
//! - Verify script signatures against trusted public keys
//!
//! # Example
//!
//! ```no_run
//! use drift_script_signing::*;
//! use std::path::Path;
//!
//! // Generate a key pair
//! generate_keypair().unwrap();
//!
//! // Sign a script
//! let script_path = Path::new("example.drift");
//! sign_script(script_path).unwrap();
//!
//! // Verify the signature
//! match verify_script_any(script_path) {
//!     Ok(()) => println!("Script signature verified!"),
//!     Err(e) => eprintln!("Verification failed: {}", e),
//! }
//! ```

pub mod keygen;
pub mod sign;
pub mod verify;

pub use keygen::{
    default_keys_dir, default_private_key_path, default_public_key_path, default_trusted_dir,
    generate_keypair, generate_keypair_at, load_signing_key, load_signing_key_from,
    load_trusted_keys, load_trusted_keys_from, load_verifying_key, load_verifying_key_from,
    KeyError,
};

pub use sign::{
    extract_signable_content, sign_content, sign_script, sign_script_with_key, SignError,
    SIGNATURE_PREFIX,
};

pub use verify::{
    extract_content_and_signature, extract_signature, verify_content_with_key,
    verify_content_with_trusted_keys, verify_script, verify_script_any, verify_script_with_key,
    verify_script_with_trusted_dir, verify_script_with_trusted_keys,
    verify_script_with_trusted_keys_from, VerifyError,
};
