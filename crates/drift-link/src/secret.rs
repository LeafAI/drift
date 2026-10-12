//! Worker secrets: how a worker proves it is *its user's* worker.
//!
//! The supervisor mints a secret when it provisions a worker and keeps only its SHA-256 digest, so
//! a leaked registry yields nothing a worker can present. A presented secret is compared in
//! constant time. The secret travels in an `Authorization: Bearer` header, never in a URL (URLs
//! end up in logs and proxies).

use constant_time_eq::constant_time_eq;
use rand::RngCore;
use sha2::{Digest, Sha256};

/// 256 random bits as 64 lower-case hex digits.
const SECRET_HEX_LEN: usize = 64;

/// A worker's secret. Printing it never shows the value.
#[derive(Clone)]
pub struct WorkerSecret(String);

impl WorkerSecret {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        Self(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// Reads a secret as written by [`Self::as_str`] (for example from the file a worker is given).
    /// Surrounding whitespace, such as the file's trailing newline, is ignored.
    pub fn parse(text: &str) -> Result<Self, SecretError> {
        let t = text.trim();
        let ok =
            t.len() == SECRET_HEX_LEN && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        ok.then(|| Self(t.to_string())).ok_or(SecretError::Malformed)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn digest(&self) -> SecretDigest {
        SecretDigest::of(&self.0)
    }

    /// The `Authorization` header value a worker sends.
    pub fn bearer_header(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl std::fmt::Debug for WorkerSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WorkerSecret(<redacted>)")
    }
}

/// What the supervisor stores in place of a secret.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretDigest([u8; 32]);

impl SecretDigest {
    fn of(secret: &str) -> Self {
        Self(Sha256::digest(secret.as_bytes()).into())
    }

    /// The digest of the secret in a raw `Authorization` header value (`Bearer <secret>`), or `None`
    /// when the header is not a bearer credential. Computed once per request, so the supervisor can
    /// compare it against every registered worker without hashing again for each.
    pub fn from_header(presented: Option<&str>) -> Option<Self> {
        presented.and_then(|h| h.strip_prefix("Bearer ")).map(Self::of)
    }

    /// Constant-time equality.
    pub fn ct_eq(&self, other: &Self) -> bool {
        constant_time_eq(&self.0, &other.0)
    }

    /// Whether `presented` (the raw header value, `Bearer <secret>`) matches. Constant-time in the
    /// digest comparison; a header that is not a well-formed bearer secret never matches.
    pub fn matches_header(&self, presented: Option<&str>) -> bool {
        Self::from_header(presented).is_some_and(|theirs| self.ct_eq(&theirs))
    }

    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Reads a digest written by [`Self::to_hex`] (64 lower-case hex digits). This is how a
    /// registry file stores a worker's credential: the digest, never the secret.
    pub fn from_hex(text: &str) -> Result<Self, SecretError> {
        let t = text.trim();
        if t.len() != 64 || !t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(SecretError::Malformed);
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte =
                u8::from_str_radix(&t[2 * i..2 * i + 2], 16).map_err(|_| SecretError::Malformed)?;
        }
        Ok(Self(out))
    }
}

impl std::fmt::Debug for SecretDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SecretDigest({}…)", &self.to_hex()[..8])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    #[error("not a worker secret (expected 64 lower-case hex digits)")]
    Malformed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_secrets_are_256_bit_random_and_distinct() {
        let a = WorkerSecret::generate();
        let b = WorkerSecret::generate();
        assert_ne!(a.as_str(), b.as_str());
        assert_eq!(a.as_str().len(), 64);
    }

    #[test]
    fn a_secret_read_from_a_file_with_a_trailing_newline_still_parses() {
        let s = WorkerSecret::generate();
        let parsed = WorkerSecret::parse(&format!("{}\n", s.as_str())).unwrap();
        assert_eq!(parsed.as_str(), s.as_str());
        for bad in ["", "short", &"g".repeat(64), &"A".repeat(64), &"a".repeat(63)] {
            assert!(WorkerSecret::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_right_secret_matches_and_everything_else_does_not() {
        let s = WorkerSecret::generate();
        let d = s.digest();
        assert!(d.matches_header(Some(&s.bearer_header())));
        let other = WorkerSecret::generate();
        assert!(!d.matches_header(Some(&other.bearer_header())), "another worker's secret");
        for bad in [
            None,
            Some(""),
            Some("Bearer "),
            Some(s.as_str()),                         // missing scheme
            Some("bearer x"),                         // scheme is case-sensitive here
            Some(&format!("Basic {}", s.as_str())),   // wrong scheme
            Some(&format!("Bearer {} ", s.as_str())), // trailing space is a different string
            Some(&format!("Bearer  {}", s.as_str())),
        ] {
            assert!(!d.matches_header(bad), "{bad:?} must not match");
        }
    }

    #[test]
    fn the_digest_does_not_contain_the_secret_and_nothing_prints_it() {
        let s = WorkerSecret::generate();
        assert!(!s.digest().to_hex().contains(s.as_str()));
        assert!(!format!("{s:?}").contains(s.as_str()));
        assert!(!format!("{:?}", s.digest()).contains(&s.digest().to_hex()));
    }

    #[test]
    fn a_digest_round_trips_through_hex() {
        let d = WorkerSecret::generate().digest();
        assert_eq!(SecretDigest::from_hex(&d.to_hex()).unwrap(), d);
        assert_eq!(SecretDigest::from_hex(&format!("{}\n", d.to_hex())).unwrap(), d);
    }

    #[test]
    fn a_malformed_digest_is_refused() {
        let good = WorkerSecret::generate().digest().to_hex();
        for bad in [
            "".to_string(),
            "abc".to_string(),
            good[..63].to_string(),
            format!("{good}0"),
            good.to_uppercase(),
            format!("{}g", &good[..63]),
        ] {
            assert_eq!(SecretDigest::from_hex(&bad), Err(SecretError::Malformed), "{bad:?}");
        }
    }

    #[test]
    fn different_secrets_give_different_digests_and_a_digest_is_not_the_secret() {
        let (a, b) = (WorkerSecret::generate(), WorkerSecret::generate());
        assert_ne!(a.digest(), b.digest());
        assert_ne!(a.digest().to_hex(), a.as_str());
    }
}
