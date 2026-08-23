//! Drift-side implementation of [`drift_tools::ClientToolInvoker`]: bridges
//! client-side tool calls from the tool-calling loop to the live ACP
//! connection.
//!
//! Canonical spec methods (`fs/read_text_file`, `terminal/create`, ...) are
//! sent as their typed requests; `_`-prefixed extension methods are sent as
//! [`ExtRequest`]s (ACP's extensibility mechanism). Both are wrapped in the
//! same [`AgentRequest`] enum, whose `JsonRpcRequest::Response` is raw
//! `serde_json::Value` -- the client's JSON-RPC response *is* its status
//! report: a typed result on success, a standard JSON-RPC error on failure.
//!
//! Requests run on a detached task (mirroring `request_permission_detached`
//! in `acp_permission.rs`): if the turn is cancelled or times out while a
//! request is in flight, the task keeps owning the ACP-level receiver so
//! the client's late response is absorbed instead of surfacing a spurious
//! `-32603 Internal error` on the transport.

use agent_client_protocol::schema::v1::{
    AgentRequest, CreateTerminalRequest, ExtRequest, KillTerminalRequest, ReadTextFileRequest,
    ReleaseTerminalRequest, TerminalId, TerminalOutputRequest, WaitForTerminalExitRequest,
    WriteTextFileRequest,
};
use agent_client_protocol::{Client, ConnectionTo};
use drift_tools::ClientToolInvoker;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Builds the typed [`AgentRequest`] for `wire_method` from the model's tool
/// arguments, injecting `session_id`. Returns a human-readable error for a
/// malformed argument shape (missing/mistyped required field) so the model
/// can self-correct. Free function (not a method) so argument mapping is
/// unit-testable without a live [`ConnectionTo`].
fn build_client_request(
    session_id: &str,
    wire_method: &str,
    params: &serde_json::Value,
) -> Result<AgentRequest, String> {
    let sid = session_id.to_string();
    let str_field = |field: &str| -> Result<String, String> {
        params
            .get(field)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("missing or non-string '{field}'"))
    };
    let terminal_id =
        || -> Result<TerminalId, String> { Ok(TerminalId::from(str_field("terminalId")?)) };
    match wire_method {
        "fs/read_text_file" => {
            let mut req = ReadTextFileRequest::new(sid, str_field("path")?);
            if let Some(line) = params.get("line").and_then(|v| v.as_u64()) {
                req = req.line(line as u32);
            }
            if let Some(limit) = params.get("limit").and_then(|v| v.as_u64()) {
                req = req.limit(limit as u32);
            }
            Ok(AgentRequest::ReadTextFileRequest(req))
        }
        "fs/write_text_file" => Ok(AgentRequest::WriteTextFileRequest(WriteTextFileRequest::new(
            sid,
            str_field("path")?,
            str_field("content")?,
        ))),
        "terminal/create" => {
            let mut req = CreateTerminalRequest::new(sid, str_field("command")?);
            if let Some(args) = params.get("args").and_then(|v| v.as_array()) {
                req = req.args(
                    args.iter().filter_map(|a| a.as_str().map(str::to_string)).collect::<Vec<_>>(),
                );
            }
            if let Some(cwd) = params.get("cwd").and_then(|v| v.as_str()) {
                req = req.cwd(std::path::PathBuf::from(cwd));
            }
            if let Some(limit) = params.get("outputByteLimit").and_then(|v| v.as_u64()) {
                req = req.output_byte_limit(limit);
            }
            Ok(AgentRequest::CreateTerminalRequest(req))
        }
        "terminal/output" => {
            Ok(AgentRequest::TerminalOutputRequest(TerminalOutputRequest::new(sid, terminal_id()?)))
        }
        "terminal/wait_for_exit" => Ok(AgentRequest::WaitForTerminalExitRequest(
            WaitForTerminalExitRequest::new(sid, terminal_id()?),
        )),
        "terminal/kill" => {
            Ok(AgentRequest::KillTerminalRequest(KillTerminalRequest::new(sid, terminal_id()?)))
        }
        "terminal/release" => Ok(AgentRequest::ReleaseTerminalRequest(
            ReleaseTerminalRequest::new(sid, terminal_id()?),
        )),
        ext if ext.starts_with('_') => {
            // Extension tool: params pass through as-is, with sessionId
            // injected so the client can validate the session like it does
            // for canonical methods.
            let mut obj = match params {
                serde_json::Value::Object(map) => map.clone(),
                serde_json::Value::Null => serde_json::Map::new(),
                other => {
                    return Err(format!("extension tool params must be an object, got: {other}"));
                }
            };
            obj.insert("sessionId".to_string(), serde_json::Value::String(sid));
            let raw = serde_json::value::to_raw_value(&serde_json::Value::Object(obj))
                .map_err(|e| format!("failed to serialize extension params: {e}"))?;
            Ok(AgentRequest::ExtMethodRequest(ExtRequest::new(ext.to_string(), raw.into())))
        }
        other => Err(format!("unknown client-side wire method: {other}")),
    }
}

/// [`ClientToolInvoker`] over a live ACP connection, bound to one session.
pub struct AcpClientToolInvoker {
    session_id: String,
    connection: ConnectionTo<Client>,
}

impl AcpClientToolInvoker {
    pub fn new(session_id: String, connection: ConnectionTo<Client>) -> Self {
        Self { session_id, connection }
    }
}

impl ClientToolInvoker for AcpClientToolInvoker {
    fn invoke(
        &self,
        wire_method: &str,
        params: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, String>> + Send + '_>> {
        let request = build_client_request(&self.session_id, wire_method, &params);
        let connection = self.connection.clone();
        let method_owned = wire_method.to_string();
        Box::pin(async move {
            let request = request?;
            // Detached task owns the ACP-level receiver (same rationale as
            // `request_permission_detached`): a turn cancel/timeout dropping
            // this future must not leave the client's eventual response
            // with nowhere to go.
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let _ = tx.send(connection.send_request(request).block_task().await);
            });
            match rx.await {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(e)) => Err(format!("client rejected {method_owned}: {e}")),
                Err(_) => Err(format!("client connection closed before {method_owned} completed")),
            }
        })
    }
}

/// Shared handle passed into the tool-calling loop.
pub type SharedClientToolInvoker = Arc<dyn ClientToolInvoker>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_fs_read_with_optional_line_and_limit() {
        let req = build_client_request(
            "sess-1",
            "fs/read_text_file",
            &serde_json::json!({ "path": "/w/file.rs", "line": 10, "limit": 50 }),
        )
        .unwrap();
        match req {
            AgentRequest::ReadTextFileRequest(r) => {
                assert_eq!(r.session_id.0.as_ref(), "sess-1");
                assert_eq!(r.path, std::path::PathBuf::from("/w/file.rs"));
                assert_eq!(r.line, Some(10));
                assert_eq!(r.limit, Some(50));
            }
            other => panic!("wrong request variant: {other:?}"),
        }
    }

    #[test]
    fn maps_fs_write_and_requires_content() {
        let ok = build_client_request(
            "s",
            "fs/write_text_file",
            &serde_json::json!({ "path": "/w/a.txt", "content": "hi" }),
        );
        assert!(matches!(ok, Ok(AgentRequest::WriteTextFileRequest(_))));

        let missing = build_client_request(
            "s",
            "fs/write_text_file",
            &serde_json::json!({ "path": "/w/a.txt" }),
        );
        assert!(missing.unwrap_err().contains("'content'"));
    }

    #[test]
    fn maps_terminal_create_with_args_cwd_and_limit() {
        let req = build_client_request(
            "s",
            "terminal/create",
            &serde_json::json!({
                "command": "cargo",
                "args": ["build", "--release"],
                "cwd": "/w",
                "outputByteLimit": 4096
            }),
        )
        .unwrap();
        match req {
            AgentRequest::CreateTerminalRequest(r) => {
                assert_eq!(r.command, "cargo");
                assert_eq!(r.args, vec!["build".to_string(), "--release".to_string()]);
                assert_eq!(r.cwd, Some(std::path::PathBuf::from("/w")));
                assert_eq!(r.output_byte_limit, Some(4096));
            }
            other => panic!("wrong request variant: {other:?}"),
        }
    }

    #[test]
    fn maps_terminal_lifecycle_methods_by_terminal_id() {
        for (method, matcher) in [
            ("terminal/output", "TerminalOutputRequest"),
            ("terminal/wait_for_exit", "WaitForTerminalExitRequest"),
            ("terminal/kill", "KillTerminalRequest"),
            ("terminal/release", "ReleaseTerminalRequest"),
        ] {
            let req =
                build_client_request("s", method, &serde_json::json!({ "terminalId": "t-1" }))
                    .unwrap_or_else(|e| panic!("{method}: {e}"));
            let name = format!("{req:?}");
            assert!(name.contains(matcher), "{method} mapped to wrong variant: {name}");
        }
    }

    #[test]
    fn ext_method_injects_session_id_and_passes_params_through() {
        let req =
            build_client_request("sess-9", "_screenshot", &serde_json::json!({ "region": "full" }))
                .unwrap();
        match req {
            AgentRequest::ExtMethodRequest(ext) => {
                assert_eq!(ext.method.as_ref(), "_screenshot");
                let params: serde_json::Value = serde_json::from_str(ext.params.get()).unwrap();
                assert_eq!(params["region"], "full");
                assert_eq!(params["sessionId"], "sess-9");
            }
            other => panic!("wrong request variant: {other:?}"),
        }
    }

    #[test]
    fn rejects_unknown_wire_methods_and_non_object_ext_params() {
        assert!(build_client_request("s", "not/a_method", &serde_json::json!({})).is_err());
        let err =
            build_client_request("s", "_tool", &serde_json::json!("just a string")).unwrap_err();
        assert!(err.contains("must be an object"), "got: {err}");
    }
}
