//! Lets a tool that blocks a thread notice that the call it belongs to was abandoned.
//!
//! Tools are synchronous and run on a blocking thread. When a turn is cancelled, or a call times
//! out, the future awaiting that thread is dropped, but the thread keeps going: a `shell_exec` that
//! was sleeping would still finish and take effect. The executor raises a flag when it drops the
//! future, and a long-running tool polls [`is_cancelled`] and stops.
//!
//! The flag is carried in a thread-local, not in the tool's arguments, so no tool signature changes
//! and a tool that never looks at it behaves exactly as before.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

thread_local! {
    static CURRENT: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Makes `flag` the cancellation flag of the calling thread until the returned guard is dropped.
#[must_use = "the flag applies only while the guard is alive"]
pub fn enter(flag: Arc<AtomicBool>) -> Scope {
    let previous = CURRENT.with(|c| c.replace(Some(flag)));
    Scope { previous }
}

pub struct Scope {
    previous: Option<Arc<AtomicBool>>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = self.previous.take());
    }
}

/// Whether the call running on this thread has been abandoned. `false` outside any scope.
pub fn is_cancelled() -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(|f| f.load(Ordering::SeqCst)))
}

/// The flag of the call running on this thread, if there is one, for code that has to watch it from
/// another thread.
pub fn current() -> Option<Arc<AtomicBool>> {
    CURRENT.with(|c| c.borrow().clone())
}

/// Whether `flag` (from [`current`]) has been raised. `false` for no flag.
pub fn is_cancelled_flag(flag: &Option<Arc<AtomicBool>>) -> bool {
    flag.as_ref().is_some_and(|f| f.load(Ordering::SeqCst))
}

/// Raises a flag when dropped. Hold one across the `await` of a blocking call: if the awaiting
/// future is dropped (cancel) or abandoned (timeout), the blocking thread is told to stop.
pub struct RaiseOnDrop(pub Arc<AtomicBool>);

impl Drop for RaiseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_a_scope_nothing_is_cancelled() {
        assert!(!is_cancelled());
    }

    #[test]
    fn the_flag_is_seen_only_inside_its_scope_and_only_on_its_thread() {
        let flag = Arc::new(AtomicBool::new(false));
        let guard = enter(flag.clone());
        assert!(!is_cancelled());
        flag.store(true, Ordering::SeqCst);
        assert!(is_cancelled());
        assert!(!std::thread::spawn(is_cancelled).join().unwrap(), "another thread is unaffected");
        drop(guard);
        assert!(!is_cancelled(), "after the scope ends the flag no longer applies");
    }

    #[test]
    fn scopes_nest_and_restore_the_outer_flag() {
        let outer = Arc::new(AtomicBool::new(true));
        let inner = Arc::new(AtomicBool::new(false));
        let _o = enter(outer);
        {
            let _i = enter(inner);
            assert!(!is_cancelled());
        }
        assert!(is_cancelled());
    }

    #[test]
    fn dropping_the_raiser_sets_the_flag() {
        let flag = Arc::new(AtomicBool::new(false));
        drop(RaiseOnDrop(flag.clone()));
        assert!(flag.load(Ordering::SeqCst));
    }
}
