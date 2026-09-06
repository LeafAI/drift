//! Cross-process advisory locking for serializing concurrent requests
//! against the same underlying provider credential (account/token).
//!
//! Some providers (observed concretely with Anthropic's OAuth/Claude
//! subscription bearer tokens -- see `AnthropicNativeClient`) reject
//! requests sharing the same underlying account when too many land within
//! a short window of each other, even though the account is far from
//! saturated overall. An in-process `tokio::sync::Mutex`/`Semaphore` cannot
//! fix this on its own: multiple independent `drift` processes on the same
//! machine (one resident `drift acp` server plus any number of
//! delegations, chat sessions, or separately-spawned processes) each hold
//! their own, entirely separate state, so nothing serializes their
//! requests against each other.
//!
//! This module implements a genuinely cross-process N-slot semaphore using
//! OS-level advisory file locks (`std::fs::File::try_lock`, stabilized in
//! Rust 1.89), which are kernel-enforced: any number of `drift` processes
//! on one machine, locking the same set of paths, are serialized against
//! each other with no additional coordination (no daemon, no shared
//! memory, no named OS semaphore) needed. A credential configured with
//! `max_concurrency: N` gets `N` slot files
//! (`~/.drift/locks/<key>/slot-0.lock` .. `slot-(N-1).lock`); acquiring the
//! semaphore means holding an advisory lock on any *one* of them, so up to
//! `N` holders can proceed concurrently while any `(N+1)`th caller blocks
//! until one of the current holders releases.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// Base retry interval when every slot is currently held. Deliberately
/// short (this is a request-serialization primitive, not a long-poll) but
/// non-zero, so a caller blocked on a saturated semaphore doesn't spin the
/// CPU. Jittered by up to the same amount again so several waiters
/// contending for the same freed slot don't all wake and race at the exact
/// same instant.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Returns the directory holding this credential's slot lock files,
/// creating it (and its `~/.drift/locks/` parent) if it doesn't exist yet.
/// Sanitizes `credential_key` to a safe directory-name component
/// (alphanumeric, `-`, `_` only; anything else becomes `_`) so an
/// arbitrary user-supplied credential name in `config.yaml` can never
/// escape the locks directory or collide with path-special characters.
fn slots_dir(credential_key: &str) -> io::Result<PathBuf> {
    let home = dirs::home_dir()
        .ok_or_else(|| io::Error::other("could not determine home directory for lock file"))?;
    let safe_name: String = credential_key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let dir = home.join(".drift").join("locks").join(safe_name);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// One acquired slot of a cross-process N-slot semaphore. Dropping this
/// releases the slot (the OS releases an advisory lock automatically when
/// the holding file descriptor closes, which happens when `File` is
/// dropped) -- callers don't need to call anything explicit; just let the
/// guard go out of scope once the HTTP round-trip it protects has
/// completed.
pub(crate) struct ConcurrencyGuard {
    #[allow(dead_code)] // held only for its Drop impl (releases the OS lock on close)
    file: File,
}

/// Blockingly acquires one of `max_concurrency` slots for `credential_key`,
/// waiting (polling every [`POLL_INTERVAL`] with jitter) for a slot to
/// free up if all are currently held by other processes/tasks. Run via
/// `tokio::task::spawn_blocking` by callers, since the underlying
/// `try_lock` syscall has no async equivalent in std.
///
/// `max_concurrency` of `0` is treated the same as `1` (a single-slot
/// mutex) rather than "no limit" -- callers that want no serialization at
/// all should skip calling this entirely (see
/// `AnthropicNativeClient::acquire_concurrency_lock`, which only calls
/// this when a credential's `max_concurrency` is actually configured).
///
/// Returns an `io::Error` only for filesystem-level failures (can't create
/// `~/.drift/locks/<key>/`, can't open/create a slot file) -- never for
/// "every slot is currently held", which just polls until one frees,
/// exactly like a normal semaphore's blocking acquire.
pub(crate) fn acquire_blocking(
    credential_key: &str,
    max_concurrency: u32,
) -> io::Result<ConcurrencyGuard> {
    let slots = max_concurrency.max(1);
    let dir = slots_dir(credential_key)?;
    // Random starting offset so waiters across many processes don't all
    // probe slot 0 first (which would otherwise make slot 0 a hotspot and
    // starve fairness across the other slots under sustained contention).
    let start = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos())
        % slots;
    loop {
        for offset in 0..slots {
            let slot = (start + offset) % slots;
            let path = dir.join(format!("slot-{slot}.lock"));
            let file = OpenOptions::new().create(true).write(true).truncate(false).open(&path)?;
            match file.try_lock() {
                Ok(()) => return Ok(ConcurrencyGuard { file }),
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        // Every slot was held at the moment we checked it -- wait and
        // retry rather than busy-spinning. A small jitter (0..=one more
        // interval) spreads out simultaneous waiters so they don't all
        // re-probe in lockstep.
        let jitter_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos()
            % (POLL_INTERVAL.as_nanos() as u32).max(1);
        std::thread::sleep(POLL_INTERVAL + Duration::from_nanos(jitter_nanos as u64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Barrier};

    #[test]
    fn acquire_blocking_with_one_slot_serializes_concurrent_threads() {
        // Give this test its own key so it can't collide with a lock
        // directory another concurrently-running test (or a real drift
        // process on this machine) happens to be using at the same moment.
        let key = format!("test-serialize-{}", uuid::Uuid::new_v4());
        let concurrent = Arc::new(AtomicU32::new(0));
        let max_concurrent = Arc::new(AtomicU32::new(0));
        let barrier = Arc::new(Barrier::new(4));

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let key = key.clone();
                let concurrent = Arc::clone(&concurrent);
                let max_concurrent = Arc::clone(&max_concurrent);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait(); // all four threads race to acquire together
                    let _guard = acquire_blocking(&key, 1).unwrap();
                    let now = concurrent.fetch_add(1, Ordering::SeqCst) + 1;
                    max_concurrent.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    concurrent.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(
            max_concurrent.load(Ordering::SeqCst),
            1,
            "at most one thread must hold a 1-slot semaphore at a time"
        );
    }

    #[test]
    fn acquire_blocking_with_n_slots_allows_up_to_n_concurrent_holders() {
        // 6 threads contending for a 2-slot semaphore: at most 2 must ever
        // hold it simultaneously, but (unlike the 1-slot case) more than 1
        // legitimately can.
        let key = format!("test-n-slot-{}", uuid::Uuid::new_v4());
        let concurrent = Arc::new(AtomicU32::new(0));
        let max_concurrent = Arc::new(AtomicU32::new(0));
        let barrier = Arc::new(Barrier::new(6));

        let handles: Vec<_> = (0..6)
            .map(|_| {
                let key = key.clone();
                let concurrent = Arc::clone(&concurrent);
                let max_concurrent = Arc::clone(&max_concurrent);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let _guard = acquire_blocking(&key, 2).unwrap();
                    let now = concurrent.fetch_add(1, Ordering::SeqCst) + 1;
                    max_concurrent.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    concurrent.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        assert!(
            max_concurrent.load(Ordering::SeqCst) <= 2,
            "at most 2 threads must hold a 2-slot semaphore at a time, got {}",
            max_concurrent.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn acquire_blocking_with_different_keys_does_not_serialize() {
        // Two distinct credential keys must not contend with each other at
        // all -- proven by both being acquirable simultaneously without
        // either blocking on the other.
        let key_a = format!("test-independent-a-{}", uuid::Uuid::new_v4());
        let key_b = format!("test-independent-b-{}", uuid::Uuid::new_v4());
        let _guard_a = acquire_blocking(&key_a, 1).unwrap();
        let _guard_b = acquire_blocking(&key_b, 1).unwrap();
        // Reaching here without hanging proves independence.
    }

    #[test]
    fn acquire_blocking_releases_on_drop() {
        let key = format!("test-release-{}", uuid::Uuid::new_v4());
        {
            let _guard = acquire_blocking(&key, 1).unwrap();
        } // guard dropped here, releasing the slot
        // A second acquire must succeed immediately (not hang) now that the
        // first guard has been dropped.
        let _guard2 = acquire_blocking(&key, 1).unwrap();
    }

    #[test]
    fn acquire_blocking_zero_concurrency_behaves_as_a_single_slot() {
        let key = format!("test-zero-{}", uuid::Uuid::new_v4());
        let guard1 = acquire_blocking(&key, 0).unwrap();
        // A second acquire with the same key must NOT succeed while the
        // first is held -- proven here by trying on a background thread
        // with a short timeout via a channel, since `acquire_blocking`
        // itself has no non-blocking variant to call directly.
        let (tx, rx) = std::sync::mpsc::channel();
        let key2 = key.clone();
        std::thread::spawn(move || {
            let _guard2 = acquire_blocking(&key2, 0).unwrap();
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(),
            "a zero/one-slot semaphore must not grant a second concurrent holder"
        );
        drop(guard1);
        // Now that the first holder released, the second must succeed
        // (within a generous timeout that accounts for the poll interval).
        assert!(rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok());
    }

    #[test]
    fn slots_dir_sanitizes_unsafe_characters() {
        let dir = slots_dir("../../etc/passwd").unwrap();
        let name = dir.file_name().unwrap().to_str().unwrap();
        assert!(!name.contains(".."), "sanitized name must not contain path traversal: {name}");
        assert!(!name.contains('/'), "sanitized name must not contain a path separator: {name}");
    }
}
