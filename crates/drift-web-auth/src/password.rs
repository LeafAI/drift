//! Static user table with argon2id password hashes.

use crate::hex;
use argon2::password_hash::PasswordVerifier;
use argon2::{Argon2, PasswordHasher};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

/// Hard cap on accepted password length. Argon2 cost grows with input only
/// weakly, but an unbounded body is still a resource-exhaustion handle.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// Hard cap on username length, for the same reason and to keep audit lines
/// and throttle keys bounded.
pub const MAX_USERNAME_BYTES: usize = 128;

/// Hashes `password` with argon2id (the crate's recommended default
/// parameters) and a fresh random salt, returning a PHC string
/// (`$argon2id$v=19$m=...`) suitable for `web.auth.users` in `config.yaml`.
pub fn hash_password(password: &str) -> Result<String, String> {
    if password.is_empty() {
        return Err("password must not be empty".into());
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(format!("password longer than {MAX_PASSWORD_BYTES} bytes"));
    }
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| format!("failed to hash password: {e}"))
}

/// True when `phc` parses as an argon2 PHC hash. Used to reject a malformed
/// `web.auth.users` entry at startup instead of discovering it at the first
/// login attempt (where it would silently make that user unable to sign in).
pub fn is_valid_password_hash(phc: &str) -> bool {
    phc.starts_with("$argon2")
        && Argon2::default().verify_password(b"", phc).map_or_else(
            // A wrong password is the expected "valid hash" outcome; only a
            // parse/format failure means the stored value is unusable.
            |e| matches!(e, argon2::password_hash::Error::PasswordInvalid),
            |()| true,
        )
}

/// A syntactically valid argon2id hash of a random password nobody knows.
/// Verified against when the requested user does not exist so the unknown-user
/// path performs the same argon2 work as the wrong-password path.
fn decoy_hash() -> &'static str {
    use std::sync::OnceLock;
    static DECOY: OnceLock<String> = OnceLock::new();
    DECOY.get_or_init(|| {
        let mut junk = [0u8; 24];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut junk);
        hash_password(&hex(&junk)).expect("hashing a fixed-length ASCII string cannot fail")
    })
}

/// The static user table: username -> argon2 PHC hash.
#[derive(Debug, Clone, Default)]
pub struct UserTable {
    users: Arc<HashMap<String, String>>,
}

/// A user-table entry that could not be accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UserTableError {
    #[error("web.auth.users: username {0:?} is empty or longer than {MAX_USERNAME_BYTES} bytes")]
    BadUsername(String),
    #[error(
        "web.auth.users: the password hash for {0:?} is not a valid argon2 PHC string; \
         generate one with `drift auth hash-password`"
    )]
    BadHash(String),
}

impl UserTable {
    /// Builds a table, rejecting any entry that could never authenticate so a
    /// typo in the config fails loudly at startup.
    pub fn new<I>(entries: I) -> Result<Self, UserTableError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut users = HashMap::new();
        for (name, hash) in entries {
            if name.is_empty() || name.len() > MAX_USERNAME_BYTES {
                return Err(UserTableError::BadUsername(name));
            }
            if !is_valid_password_hash(&hash) {
                return Err(UserTableError::BadHash(name));
            }
            users.insert(name, hash);
        }
        Ok(Self { users: Arc::new(users) })
    }

    pub fn is_empty(&self) -> bool {
        self.users.is_empty()
    }

    pub fn len(&self) -> usize {
        self.users.len()
    }

    /// Verifies `password` for `username`. Always performs exactly one argon2
    /// verification, whether or not the user exists.
    pub fn verify(&self, username: &str, password: &str) -> bool {
        if password.len() > MAX_PASSWORD_BYTES {
            // Still burn one verification against the decoy so an oversized
            // request is not distinguishable by timing from a normal miss.
            let _ = Argon2::default().verify_password(b"", decoy_hash());
            return false;
        }
        match self.users.get(username) {
            Some(hash) => {
                Argon2::default().verify_password(password.as_bytes(), hash.as_str()).is_ok()
            }
            None => {
                // Same argon2 work as the branch above; the result is
                // discarded and the answer is always "no such user".
                let _ = Argon2::default().verify_password(password.as_bytes(), decoy_hash());
                false
            }
        }
    }
}

/// Why a pooled verification did not produce a yes/no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    /// Every verification slot is busy and the wait queue is full.
    #[error("too many password checks in progress")]
    Busy,
    /// The blocking task failed to complete (panic or runtime shutdown).
    #[error("password check did not complete")]
    Aborted,
}

/// Runs argon2 verifications off the async runtime, a bounded number at a time.
///
/// A verification costs ~100+ ms of CPU. Run inline it stalls every other
/// task on the worker thread (every connected user's WebSocket included);
/// run unbounded on the blocking pool, a burst of logins can still saturate
/// every core. So at most `max_concurrent` run at once, at most `max_queued`
/// more wait their turn, and anything beyond that is refused immediately
/// instead of piling up.
#[derive(Debug, Clone)]
pub struct VerifyPool {
    permits: Arc<Semaphore>,
    queued: Arc<AtomicUsize>,
    max_queued: usize,
}

impl VerifyPool {
    pub fn new(max_concurrent: usize, max_queued: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(max_concurrent.max(1))),
            queued: Arc::new(AtomicUsize::new(0)),
            max_queued,
        }
    }

    /// Sensible defaults: one slot per core up to 4, and a short queue.
    pub fn with_defaults() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self::new(cores.clamp(1, 4), 32)
    }

    /// Checks `password` for `username` on the blocking pool.
    pub async fn verify(
        &self,
        table: &UserTable,
        username: &str,
        password: &str,
    ) -> Result<bool, VerifyError> {
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                if self.queued.fetch_add(1, Ordering::AcqRel) >= self.max_queued {
                    self.queued.fetch_sub(1, Ordering::AcqRel);
                    return Err(VerifyError::Busy);
                }
                let acquired = self.permits.clone().acquire_owned().await;
                self.queued.fetch_sub(1, Ordering::AcqRel);
                acquired.map_err(|_| VerifyError::Aborted)?
            }
        };
        let (table, username, password) =
            (table.clone(), username.to_string(), password.to_string());
        let handle = tokio::task::spawn_blocking(move || {
            // Held until the hash is done, even if the caller stopped waiting:
            // the CPU is spent either way, so the slot must stay taken.
            let _permit = permit;
            table.verify(&username, &password)
        });
        handle.await.map_err(|_| VerifyError::Aborted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn hash_is_argon2id_phc_and_verifies() {
        let h = hash_password("correct horse").unwrap();
        assert!(h.starts_with("$argon2id$"), "got {h}");
        assert!(is_valid_password_hash(&h));
        let table = UserTable::new([("alice".to_string(), h)]).unwrap();
        assert!(table.verify("alice", "correct horse"));
        assert!(!table.verify("alice", "correct horsf"));
    }

    #[test]
    fn two_hashes_of_the_same_password_differ_by_salt() {
        assert_ne!(hash_password("same").unwrap(), hash_password("same").unwrap());
    }

    #[test]
    fn empty_and_oversized_passwords_are_refused_when_hashing() {
        assert!(hash_password("").is_err());
        assert!(hash_password(&"x".repeat(MAX_PASSWORD_BYTES + 1)).is_err());
    }

    #[test]
    fn unknown_user_never_authenticates_even_with_the_decoys_own_password() {
        let table = UserTable::new([("alice".to_string(), hash_password("pw").unwrap())]).unwrap();
        assert!(!table.verify("mallory", "pw"));
        assert!(!table.verify("mallory", ""));
    }

    #[test]
    fn oversized_password_is_rejected_without_error() {
        let table = UserTable::new([("a".to_string(), hash_password("pw").unwrap())]).unwrap();
        assert!(!table.verify("a", &"x".repeat(MAX_PASSWORD_BYTES + 1)));
    }

    #[test]
    fn empty_password_does_not_authenticate_a_real_user() {
        let table = UserTable::new([("a".to_string(), hash_password("pw").unwrap())]).unwrap();
        assert!(!table.verify("a", ""));
    }

    #[test]
    fn user_table_rejects_malformed_hash_and_names_the_user() {
        let err =
            UserTable::new([("bob".to_string(), "plaintext-password".to_string())]).unwrap_err();
        assert_eq!(err, UserTableError::BadHash("bob".into()));
        assert!(err.to_string().contains("drift auth hash-password"));
    }

    #[test]
    fn user_table_rejects_a_plaintext_looking_value_that_starts_like_a_hash() {
        assert!(!is_valid_password_hash("$argon2id$not-really"));
        assert!(!is_valid_password_hash(""));
        assert!(!is_valid_password_hash("$2b$12$bcrypthashnotsupported"));
    }

    #[test]
    fn user_table_rejects_empty_or_overlong_usernames() {
        let h = hash_password("pw").unwrap();
        assert!(matches!(
            UserTable::new([(String::new(), h.clone())]),
            Err(UserTableError::BadUsername(_))
        ));
        assert!(matches!(
            UserTable::new([("u".repeat(MAX_USERNAME_BYTES + 1), h)]),
            Err(UserTableError::BadUsername(_))
        ));
    }

    #[test]
    fn unknown_user_takes_comparable_time_to_a_wrong_password() {
        // Not a precise timing test (those are flaky); it asserts the unknown
        // user path really performs the expensive argon2 work, i.e. is within
        // the same order of magnitude as a genuine verification.
        let table = UserTable::new([("alice".to_string(), hash_password("pw").unwrap())]).unwrap();
        let time = |user: &str| {
            let s = Instant::now();
            let _ = table.verify(user, "wrong");
            s.elapsed()
        };
        let known = time("alice");
        let unknown = time("nobody");
        assert!(
            unknown * 4 > known,
            "unknown-user path ({unknown:?}) is suspiciously cheaper than known ({known:?})"
        );
    }

    // ---- verification pool ----------------------------------------------

    fn table() -> UserTable {
        UserTable::new([("alice".to_string(), hash_password("pw-alice").unwrap())]).unwrap()
    }

    #[tokio::test]
    async fn pool_gives_the_same_answers_as_a_direct_check() {
        let pool = VerifyPool::new(2, 4);
        let t = table();
        assert_eq!(pool.verify(&t, "alice", "pw-alice").await, Ok(true));
        assert_eq!(pool.verify(&t, "alice", "nope").await, Ok(false));
        assert_eq!(pool.verify(&t, "ghost", "pw-alice").await, Ok(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn verification_does_not_block_the_async_runtime() {
        let pool = VerifyPool::new(1, 1);
        let t = table();
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticker = {
            let ticks = Arc::clone(&ticks);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        let started = Instant::now();
        assert_eq!(pool.verify(&t, "alice", "pw-alice").await, Ok(true));
        let took = started.elapsed();
        ticker.abort();
        // One thread, one long hash: if the hash ran on the runtime's own
        // thread the ticker could not have run at all while it did.
        assert!(
            ticks.load(Ordering::Relaxed) >= 3 || took < std::time::Duration::from_millis(20),
            "the runtime was starved for {took:?}: only {} ticks",
            ticks.load(Ordering::Relaxed)
        );
    }

    #[tokio::test]
    async fn a_full_queue_refuses_immediately_instead_of_piling_up() {
        let pool = VerifyPool::new(1, 1);
        let t = table();
        let held = pool.permits.clone().try_acquire_owned().unwrap();

        let waiting = {
            let (pool, t) = (pool.clone(), t.clone());
            tokio::spawn(async move { pool.verify(&t, "alice", "pw-alice").await })
        };
        while pool.queued.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(pool.verify(&t, "alice", "pw-alice").await, Err(VerifyError::Busy));

        drop(held);
        assert_eq!(waiting.await.unwrap(), Ok(true), "the queued check still completes");
        assert_eq!(pool.queued.load(Ordering::Acquire), 0, "queue accounting must return to 0");
    }

    #[tokio::test]
    async fn a_pool_with_no_queue_refuses_when_every_slot_is_busy() {
        let pool = VerifyPool::new(1, 0);
        let _held = pool.permits.clone().try_acquire_owned().unwrap();
        assert_eq!(pool.verify(&table(), "alice", "x").await, Err(VerifyError::Busy));
    }

    #[tokio::test]
    async fn the_slot_comes_back_after_a_check() {
        let pool = VerifyPool::new(1, 0);
        let t = table();
        for _ in 0..3 {
            assert_eq!(pool.verify(&t, "alice", "pw-alice").await, Ok(true));
        }
    }
}
