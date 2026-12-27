//! The only module that touches cryptographic primitives. It composes published
//! constructions and defines none of its own.

use crate::{Result, VaultError};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use x_wing::{
    Ciphertext, Decapsulate, DecapsulationKey, Decapsulator, Encapsulate, EncapsulationKey,
    KeyExport,
};
use zeroize::Zeroizing;

pub(crate) type Key = Zeroizing<[u8; 32]>;

/// Limits on what a file may ask for, so a hostile one cannot exhaust memory.
const MAX_MEMORY_KIB: u32 = 1024 * 1024;
const MAX_ITERATIONS: u32 = 16;
const MAX_LANES: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KdfParams {
    pub memory_kib: u32,
    pub iterations: u32,
    pub lanes: u32,
}

impl KdfParams {
    pub const STANDARD: Self = Self { memory_kib: 256 * 1024, iterations: 3, lanes: 4 };
}

/// Bytes stored as base64 text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Blob(pub Vec<u8>);

impl Serialize for Blob {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&B64.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        B64.decode(text).map(Self).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Sealed {
    pub nonce: Blob,
    pub data: Blob,
}

/// [`Sealed`] under a key that only the holder of an X-Wing private key can recover.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Enveloped {
    pub kem: Blob,
    #[serde(flatten)]
    pub sealed: Sealed,
}

pub(crate) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).map_err(|_| VaultError::Random)?;
    Ok(out)
}

pub(crate) fn passphrase_key(passphrase: &str, salt: &[u8], p: KdfParams) -> Result<Key> {
    if p.memory_kib > MAX_MEMORY_KIB || p.iterations > MAX_ITERATIONS || p.lanes > MAX_LANES {
        return Err(VaultError::Format("key derivation settings are out of range".into()));
    }
    let bad = |e: argon2::Error| VaultError::Format(format!("key derivation settings: {e}"));
    let params = argon2::Params::new(p.memory_kib, p.iterations, p.lanes, Some(32)).map_err(bad)?;
    let argon = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut key = Key::default();
    argon.hash_password_into(passphrase.as_bytes(), salt, key.as_mut_slice()).map_err(bad)?;
    Ok(key)
}

/// An independent key for each `purpose`.
pub(crate) fn derive(input: &[u8], purpose: &str) -> Key {
    let mut key = Key::default();
    Hkdf::<Sha256>::new(None, input)
        .expand(purpose.as_bytes(), key.as_mut_slice())
        .expect("32 bytes is a valid HKDF-SHA256 output length");
    key
}

pub(crate) fn seal(key: &Key, plain: &[u8], context: &[u8]) -> Result<Sealed> {
    let nonce: [u8; 24] = random()?;
    let data = XChaCha20Poly1305::new((&**key).into())
        .encrypt(&XNonce::from(nonce), Payload { msg: plain, aad: context })
        .map_err(|_| VaultError::Invalid("too much data to encrypt".into()))?;
    Ok(Sealed { nonce: Blob(nonce.to_vec()), data: Blob(data) })
}

/// `None` when the key is wrong or anything was modified.
pub(crate) fn open(key: &Key, sealed: &Sealed, context: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let nonce: [u8; 24] = sealed.nonce.0.as_slice().try_into().ok()?;
    XChaCha20Poly1305::new((&**key).into())
        .decrypt(&XNonce::from(nonce), Payload { msg: &sealed.data.0, aad: context })
        .ok()
        .map(Zeroizing::new)
}

pub(crate) fn public_key(seed: &Key) -> Vec<u8> {
    DecapsulationKey::from(**seed).encapsulation_key().to_bytes().to_vec()
}

/// The envelope key: the shared secret, plus `extra` when only its holder may write.
fn envelope_key(shared: &[u8], kem: &[u8], extra: &[u8], purpose: &str) -> Key {
    let mut input = Zeroizing::new(Vec::with_capacity(64 + kem.len()));
    input.extend_from_slice(shared);
    input.extend_from_slice(extra);
    input.extend_from_slice(kem);
    derive(&input, purpose)
}

pub(crate) fn seal_to(
    public: &[u8],
    extra: &[u8],
    plain: &[u8],
    context: &[u8],
    purpose: &str,
) -> Result<Enveloped> {
    let public = EncapsulationKey::try_from(public)
        .map_err(|_| VaultError::Invalid("not a valid vault public key".into()))?;
    let (kem, shared) = public.encapsulate();
    let shared = Zeroizing::new(<[u8; 32]>::from(shared));
    let key = envelope_key(&*shared, &kem, extra, purpose);
    Ok(Enveloped { kem: Blob(kem.to_vec()), sealed: seal(&key, plain, context)? })
}

pub(crate) fn open_with(
    seed: &Key,
    extra: &[u8],
    envelope: &Enveloped,
    context: &[u8],
    purpose: &str,
) -> Option<Zeroizing<Vec<u8>>> {
    let kem = Ciphertext::try_from(envelope.kem.0.as_slice()).ok()?;
    let shared = Zeroizing::new(<[u8; 32]>::from(DecapsulationKey::from(**seed).decapsulate(&kem)));
    open(&envelope_key(&*shared, &kem, extra, purpose), &envelope.sealed, context)
}
