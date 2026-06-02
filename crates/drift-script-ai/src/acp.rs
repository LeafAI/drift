//! ACP (Agent Client Protocol) bindings for Drift Script.
//!
//! Provides script access to ACP server functionality including session
//! management and bidirectional message passing via `acp.send()` and
//! `acp.receive()`.

use std::collections::HashMap;
use std::sync::Arc;

use drift_core::SessionManager;
use drift_script::{BindingProvider, Environment};
use drift_script::value::{DriftValue, NativeFn};
use tokio::sync::{Mutex, mpsc};

/// ACP binding provider that wraps session management and channel IO.
#[derive(Clone)]
pub struct AcpBinding {
    session_manager: Arc<SessionManager>,
    /// Channel sender for `acp.send()` — pushed to by scripts, consumed by
    /// the ACP server's notification loop.  `None` when not inside a
    /// request-handler context.
    outbox: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    /// The text of the current user prompt, set before script execution
    /// and cleared afterwards.  Used by `acp.receive()`.
    inbox: Arc<Mutex<Option<String>>>,
}

impl AcpBinding {
    /// Creates a new AcpBinding with the given session manager.
    pub fn new(session_manager: SessionManager) -> Self {
        Self {
            session_manager: Arc::new(session_manager),
            outbox: Arc::new(Mutex::new(None)),
            inbox: Arc::new(Mutex::new(None)),
        }
    }

    /// Creates a new AcpBinding with a shared session manager.
    pub fn with_shared(session_manager: Arc<SessionManager>) -> Self {
        Self {
            session_manager,
            outbox: Arc::new(Mutex::new(None)),
            inbox: Arc::new(Mutex::new(None)),
        }
    }

    /// Set the per-request channel for outgoing messages and the current
    /// user-prompt text.  Call before running a script inside an ACP
    /// request handler.
    pub async fn set_session_context(&self, sender: mpsc::UnboundedSender<String>, input: String) {
        *self.outbox.lock().await = Some(sender);
        *self.inbox.lock().await = Some(input);
    }

    /// Clear per-request state.  Call after the script / tool-calling
    /// loop finishes.
    pub async fn clear_session_context(&self) {
        *self.outbox.lock().await = None;
        *self.inbox.lock().await = None;
    }

    /// Creates a `create` native function that creates a new session.
    fn create_fn(&self) -> NativeFn {
        let session_manager = Arc::clone(&self.session_manager);
        Arc::new(move |args| {
            let session_manager = Arc::clone(&session_manager);
            Box::pin(async move {
                let name = args
                    .first()
                    .and_then(|v| match v {
                        DriftValue::String(s) => Some(s.as_ref().clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| "Unnamed Session".to_string());

                let session = session_manager.create_session(name).await;

                let mut obj = HashMap::new();
                obj.insert(
                    "id".to_string(),
                    DriftValue::String(Arc::new(session.id.0)),
                );
                obj.insert(
                    "name".to_string(),
                    DriftValue::String(Arc::new(session.name)),
                );
                obj.insert(
                    "created_at".to_string(),
                    DriftValue::Number(session.created_at as f64),
                );
                obj.insert("success".to_string(), DriftValue::Bool(true));

                DriftValue::Object(obj)
            })
        })
    }

    /// Creates a `listSessions` native function that lists all active sessions.
    fn list_sessions_fn(&self) -> NativeFn {
        let session_manager = Arc::clone(&self.session_manager);
        Arc::new(move |_args| {
            let session_manager = Arc::clone(&session_manager);
            Box::pin(async move {
                let sessions = session_manager.list_sessions().await;

                let result: Vec<DriftValue> = sessions
                    .into_iter()
                    .map(|session| {
                        let mut obj = HashMap::new();
                        obj.insert(
                            "id".to_string(),
                            DriftValue::String(Arc::new(session.id.0)),
                        );
                        obj.insert(
                            "name".to_string(),
                            DriftValue::String(Arc::new(session.name)),
                        );
                        obj.insert(
                            "created_at".to_string(),
                            DriftValue::Number(session.created_at as f64),
                        );
                        DriftValue::Object(obj)
                    })
                    .collect();

                DriftValue::Array(result)
            })
        })
    }

    /// Creates a `closeAll` native function that closes all active sessions.
    fn close_all_fn(&self) -> NativeFn {
        let session_manager = Arc::clone(&self.session_manager);
        Arc::new(move |_args| {
            let session_manager = Arc::clone(&session_manager);
            Box::pin(async move {
                let sessions = session_manager.list_sessions().await;
                let mut count = 0;

                for session in &sessions {
                    if session_manager.delete_session(&session.id).await.is_ok() {
                        count += 1;
                    }
                }

                let mut obj = HashMap::new();
                obj.insert("closed".to_string(), DriftValue::Number(count as f64));
                obj.insert(
                    "total".to_string(),
                    DriftValue::Number(sessions.len() as f64),
                );
                obj.insert("success".to_string(), DriftValue::Bool(true));
                DriftValue::Object(obj)
            })
        })
    }

    /// Creates a `send` native function that sends a message to the ACP client.
    fn send_fn(&self) -> NativeFn {
        let outbox = Arc::clone(&self.outbox);
        Arc::new(move |args| {
            let outbox = Arc::clone(&outbox);
            Box::pin(async move {
                let text = args
                    .first()
                    .and_then(|v| match v {
                        DriftValue::String(s) => Some(s.as_ref().clone()),
                        _ => None,
                    })
                    .unwrap_or_default();

                let mut result = HashMap::new();
                if let Some(sender) = outbox.lock().await.as_ref() {
                    match sender.send(text) {
                        Ok(()) => {
                            result.insert("success".to_string(), DriftValue::Bool(true));
                        }
                        Err(_) => {
                            result.insert("success".to_string(), DriftValue::Bool(false));
                            result.insert(
                                "error".to_string(),
                                DriftValue::String(Arc::new("channel closed".to_string())),
                            );
                        }
                    }
                } else {
                    result.insert("success".to_string(), DriftValue::Bool(false));
                    result.insert(
                        "error".to_string(),
                        DriftValue::String(Arc::new(
                            "not connected to ACP channel".to_string(),
                        )),
                    );
                }
                DriftValue::Object(result)
            })
        })
    }

    /// Creates a `receive` native function that returns the current user
    /// prompt text (what the user sent to trigger this execution).
    fn receive_fn(&self) -> NativeFn {
        let inbox = Arc::clone(&self.inbox);
        Arc::new(move |_args| {
            let inbox = Arc::clone(&inbox);
            Box::pin(async move {
                let mut result = HashMap::new();
                let text = inbox.lock().await.clone().unwrap_or_default();
                result.insert(
                    "text".to_string(),
                    DriftValue::String(Arc::new(text)),
                );
                DriftValue::Object(result)
            })
        })
    }
}

impl BindingProvider for AcpBinding {
    fn name(&self) -> &str {
        "acp"
    }

    fn inject(&self, env: &Arc<Environment>) {
        let mut acp_obj = HashMap::new();
        acp_obj.insert("create".to_string(), DriftValue::NativeFunction(self.create_fn()));
        acp_obj.insert(
            "listSessions".to_string(),
            DriftValue::NativeFunction(self.list_sessions_fn()),
        );
        acp_obj.insert(
            "closeAll".to_string(),
            DriftValue::NativeFunction(self.close_all_fn()),
        );
        acp_obj.insert("send".to_string(), DriftValue::NativeFunction(self.send_fn()));
        acp_obj.insert("receive".to_string(), DriftValue::NativeFunction(self.receive_fn()));
        env.define_const("acp".to_string(), DriftValue::Object(acp_obj));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_acp_create_session() {
        let session_manager = SessionManager::new();
        let binding = AcpBinding::new(session_manager);

        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let create_fn = env.get("acp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("create").cloned(),
            _ => None,
        });

        assert!(create_fn.is_some());

        if let DriftValue::NativeFunction(f) = create_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Test Session".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    assert!(obj.contains_key("id"));
                    assert!(obj.contains_key("name"));
                    assert!(obj.contains_key("created_at"));
                    if let DriftValue::String(name) = obj.get("name").unwrap() {
                        assert_eq!(name.as_ref(), "Test Session");
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_acp_list_sessions_empty() {
        let session_manager = SessionManager::new();
        let binding = AcpBinding::new(session_manager);

        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let list_fn = env.get("acp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("listSessions").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = list_fn.unwrap() {
            let result = f(vec![]).await;
            match result {
                DriftValue::Array(arr) => {
                    assert_eq!(arr.len(), 0);
                }
                _ => panic!("Expected Array result"),
            }
        }
    }

    #[tokio::test]
    async fn test_acp_list_sessions_with_data() {
        let session_manager = SessionManager::new();
        session_manager.create_session("Session 1".to_string()).await;
        session_manager.create_session("Session 2".to_string()).await;

        let binding = AcpBinding::new(session_manager);

        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let list_fn = env.get("acp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("listSessions").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = list_fn.unwrap() {
            let result = f(vec![]).await;
            match result {
                DriftValue::Array(arr) => {
                    assert_eq!(arr.len(), 2);
                }
                _ => panic!("Expected Array result"),
            }
        }
    }

    #[tokio::test]
    async fn test_acp_close_all() {
        let session_manager = SessionManager::new();
        session_manager.create_session("Session 1".to_string()).await;
        session_manager.create_session("Session 2".to_string()).await;

        let binding = AcpBinding::new(session_manager);

        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let close_fn = env.get("acp").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("closeAll").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = close_fn.unwrap() {
            let result = f(vec![]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Number(closed) = obj.get("closed").unwrap() {
                        assert_eq!(*closed, 2.0);
                    }
                    if let DriftValue::Number(total) = obj.get("total").unwrap() {
                        assert_eq!(*total, 2.0);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_acp_binding_provider_name() {
        let binding = AcpBinding::new(SessionManager::new());
        assert_eq!(binding.name(), "acp");
    }

    #[tokio::test]
    async fn test_acp_inject_creates_binding() {
        let binding = AcpBinding::new(SessionManager::new());
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let acp = env.get("acp");
        assert!(acp.is_some());
        assert!(matches!(acp.unwrap(), DriftValue::Object(_)));
    }
}
