//! Promise implementation for Drift Script interpreter

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;

use crate::value::DriftValue;

type PromiseCallback = Box<dyn FnOnce(DriftValue) -> DriftValue + Send>;

enum PromiseState {
    Pending(VecDeque<PromiseCallback>),
    Resolved(DriftValue),
    Rejected(DriftValue),
}

#[derive(Clone)]
pub struct PromiseHandle {
    state: Arc<Mutex<PromiseState>>,
}

impl fmt::Debug for PromiseHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock().unwrap();
        match &*state {
            PromiseState::Pending(_) => write!(f, "Promise(Pending)"),
            PromiseState::Resolved(v) => write!(f, "Promise(Resolved({:?}))", v),
            PromiseState::Rejected(v) => write!(f, "Promise(Rejected({:?}))", v),
        }
    }
}

impl PromiseHandle {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(PromiseState::Pending(VecDeque::new()))),
        }
    }

    pub fn resolve(&self, value: DriftValue) {
        let mut state = self.state.lock().unwrap();
        let callbacks = match std::mem::replace(&mut *state, PromiseState::Resolved(value.clone())) {
            PromiseState::Pending(callbacks) => callbacks,
            _ => return,
        };
        drop(state);

        for callback in callbacks {
            callback(value.clone());
        }
    }

    pub fn reject(&self, reason: DriftValue) {
        let mut state = self.state.lock().unwrap();
        let callbacks = match std::mem::replace(&mut *state, PromiseState::Rejected(reason.clone())) {
            PromiseState::Pending(callbacks) => callbacks,
            _ => return,
        };
        drop(state);

        for callback in callbacks {
            callback(reason.clone());
        }
    }

    pub fn then(&self, callback: PromiseCallback) {
        let mut state = self.state.lock().unwrap();
        match &mut *state {
            PromiseState::Pending(callbacks) => {
                callbacks.push_back(callback);
            }
            PromiseState::Resolved(value) => {
                let value = value.clone();
                drop(state);
                callback(value);
            }
            PromiseState::Rejected(reason) => {
                let reason = reason.clone();
                drop(state);
                callback(reason);
            }
        }
    }

    pub fn is_pending(&self) -> bool {
        matches!(*self.state.lock().unwrap(), PromiseState::Pending(_))
    }

    pub fn is_resolved(&self) -> bool {
        matches!(*self.state.lock().unwrap(), PromiseState::Resolved(_))
    }

    pub fn is_rejected(&self) -> bool {
        matches!(*self.state.lock().unwrap(), PromiseState::Rejected(_))
    }

    pub fn get_value(&self) -> Option<DriftValue> {
        match &*self.state.lock().unwrap() {
            PromiseState::Resolved(v) => Some(v.clone()),
            PromiseState::Rejected(v) => Some(v.clone()),
            _ => None,
        }
    }

    pub fn get_result(&self) -> Option<Result<DriftValue, DriftValue>> {
        match &*self.state.lock().unwrap() {
            PromiseState::Resolved(v) => Some(Ok(v.clone())),
            PromiseState::Rejected(v) => Some(Err(v.clone())),
            _ => None,
        }
    }
}

impl Default for PromiseHandle {
    fn default() -> Self {
        Self::new()
    }
}

pub async fn promise_all(promises: Vec<PromiseHandle>) -> DriftValue {
    let mut results = Vec::with_capacity(promises.len());
    for promise in promises {
        let value = wait_for_promise(promise).await;
        results.push(value);
    }
    DriftValue::Array(results)
}

pub async fn promise_race(promises: Vec<PromiseHandle>) -> DriftValue {
    use futures::future::select_all;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct PromiseFuture {
        handle: PromiseHandle,
    }

    impl Future for PromiseFuture {
        type Output = DriftValue;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            if let Some(value) = self.handle.get_value() {
                Poll::Ready(value)
            } else {
                let waker = cx.waker().clone();
                let handle = self.handle.clone();
                handle.then(Box::new(move |v| {
                    waker.wake_by_ref();
                    v
                }));
                Poll::Pending
            }
        }
    }

    let futures: Vec<_> = promises
        .into_iter()
        .map(|p| Box::pin(PromiseFuture { handle: p }))
        .collect();

    let (result, _, _) = select_all(futures).await;
    result
}

async fn wait_for_promise(handle: PromiseHandle) -> DriftValue {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct PromiseFuture {
        handle: PromiseHandle,
    }

    impl Future for PromiseFuture {
        type Output = DriftValue;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            if let Some(value) = self.handle.get_value() {
                Poll::Ready(value)
            } else {
                let waker = cx.waker().clone();
                let handle = self.handle.clone();
                handle.then(Box::new(move |v| {
                    waker.wake_by_ref();
                    v
                }));
                Poll::Pending
            }
        }
    }

    PromiseFuture { handle }.await
}
