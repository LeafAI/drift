//! Environment variables that a session's client gave it: those a process started for the session
//! gets on top of this process's own. They are held in memory only, never written down, and go when
//! the connection that gave them does.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::SessionId;

pub type SessionEnv = Arc<Vec<(String, String)>>;

#[derive(Default)]
pub(crate) struct SessionEnvs(Mutex<HashMap<SessionId, (u64, SessionEnv)>>);

impl SessionEnvs {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, (u64, SessionEnv)>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn set(&self, id: &SessionId, giver: u64, env: Vec<(String, String)>) {
        self.map().insert(id.clone(), (giver, Arc::new(env)));
    }

    pub(crate) fn get(&self, id: &SessionId) -> SessionEnv {
        self.map().get(id).map(|(_, env)| env.clone()).unwrap_or_default()
    }

    /// A session made for another one, such as a delegation, has the same.
    pub(crate) fn inherit(&self, parent: &SessionId, child: &SessionId) {
        let mut map = self.map();
        if let Some(entry) = map.get(parent).cloned() {
            map.insert(child.clone(), entry);
        }
    }

    pub(crate) fn remove(&self, id: &SessionId) {
        self.map().remove(id);
    }

    pub(crate) fn remove_given_by(&self, giver: u64) {
        self.map().retain(|_, (by, _)| *by != giver);
    }
}
