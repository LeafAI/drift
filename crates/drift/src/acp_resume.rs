//! `--session <id>`: the client's first `session/new` resumes that session.
//!
//! A client starts by asking for a new session and has no way to be told of another one. So its
//! first `session/new` is passed on as `session/load` of the named session, and the answer is given
//! the shape of the one it asked for. The history follows as `session/update` notifications. This
//! works on the lines of the protocol, so that it is the same whether the agent is in this process
//! or a daemon (`--attach`).

use std::borrow::Cow;
use std::sync::Mutex;

use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Default)]
pub(crate) struct Resume {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The session to resume, until it has been.
    session: Option<String>,
    /// The id of the request that is resuming it.
    asked: Option<Value>,
}

impl Resume {
    pub(crate) fn new(session: Option<String>) -> Self {
        Self { state: Mutex::new(State { session, asked: None }) }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A line of the client, as the agent is to get it.
    pub(crate) fn to_agent<'a>(&self, line: &'a str) -> Cow<'a, str> {
        let mut state = self.state();
        let (Some(session), None) = (state.session.clone(), &state.asked) else {
            return line.into();
        };
        let Ok(mut request) = serde_json::from_str::<Value>(line) else { return line.into() };
        if request["method"] != "session/new" || request.get("id").is_none() {
            return line.into();
        }
        state.asked = Some(request["id"].clone());
        request["method"] = json!("session/load");
        request["params"]["sessionId"] = json!(session);
        request.to_string().into()
    }

    /// A line of the agent, as the client is to get it.
    pub(crate) fn to_client<'a>(&self, line: &'a str) -> Cow<'a, str> {
        let mut state = self.state();
        let Some(asked) = state.asked.clone() else { return line.into() };
        let Ok(mut answer) = serde_json::from_str::<Value>(line) else { return line.into() };
        // A request of the agent may carry the same id; an answer has no method.
        if answer.get("method").is_some() || answer["id"] != asked {
            return line.into();
        }
        state.asked = None;
        if answer.get("error").is_some() {
            return line.into(); // the next `session/new` tries again: it must not start another
        }
        answer["result"]["sessionId"] = json!(state.session.take());
        answer.to_string().into()
    }

    /// Relays between a client and an agent of this process until the agent has closed its output.
    /// The end of the client's input closes the agent's.
    pub(crate) async fn relay(
        &self,
        client_in: impl AsyncBufRead + Unpin,
        mut client_out: impl AsyncWrite + Unpin,
        mut agent_in: impl AsyncWrite + Unpin,
        agent_out: impl AsyncBufRead + Unpin,
    ) -> std::io::Result<()> {
        let up = async {
            let mut lines = client_in.lines();
            while let Some(line) = lines.next_line().await? {
                write_line(&mut agent_in, &self.to_agent(&line)).await?;
            }
            drop(agent_in);
            std::io::Result::Ok(())
        };
        let down = async {
            let mut lines = agent_out.lines();
            while let Some(line) = lines.next_line().await? {
                write_line(&mut client_out, &self.to_client(&line)).await?;
            }
            std::io::Result::Ok(())
        };
        tokio::pin!(up, down);
        tokio::select! {
            sent = &mut up => {
                sent?;
                down.await
            }
            received = &mut down => received,
        }
    }
}

pub(crate) async fn write_line(
    out: &mut (impl AsyncWrite + Unpin),
    line: &str,
) -> std::io::Result<()> {
    out.write_all(format!("{line}\n").as_bytes()).await?;
    out.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(v: Value) -> String {
        v.to_string()
    }

    fn parsed(line: Cow<'_, str>) -> Value {
        serde_json::from_str(&line).unwrap()
    }

    fn new_session(id: i64) -> String {
        line(json!({"jsonrpc": "2.0", "id": id, "method": "session/new",
            "params": {"cwd": "/w", "mcpServers": []}}))
    }

    #[test]
    fn only_the_first_new_session_resumes_and_its_answer_names_the_session() {
        let resume = Resume::new(Some("s1".into()));
        let other = line(json!({"id": 0, "method": "initialize", "params": {}}));
        assert_eq!(resume.to_agent(&other), other.as_str());
        let sent = parsed(resume.to_agent(&new_session(1)));
        assert_eq!(sent["method"], "session/load");
        assert_eq!(sent["params"], json!({"cwd": "/w", "mcpServers": [], "sessionId": "s1"}));
        // While it is being answered, another one is a new session.
        assert_eq!(parsed(resume.to_agent(&new_session(2)))["method"], "session/new");
        let asks = line(json!({"id": 1, "method": "session/request_permission", "params": {}}));
        assert_eq!(resume.to_client(&asks), asks.as_str());
        let answer = parsed(resume.to_client(&line(json!({"id": 1, "result": {"modes": {}}}))));
        assert_eq!(answer["result"], json!({"modes": {}, "sessionId": "s1"}));
        assert_eq!(parsed(resume.to_agent(&new_session(3)))["method"], "session/new");
    }

    #[test]
    fn a_session_that_cannot_be_loaded_is_an_error_and_never_a_new_one() {
        let resume = Resume::new(Some("nope".into()));
        resume.to_agent(&new_session(1));
        let refused = line(json!({"id": 1, "error": {"code": -32602, "message": "not found"}}));
        assert_eq!(resume.to_client(&refused), refused.as_str());
        assert_eq!(parsed(resume.to_agent(&new_session(2)))["method"], "session/load");
    }

    #[test]
    fn without_a_session_nothing_is_touched() {
        let resume = Resume::new(None);
        for text in [new_session(1), "not json".to_string()] {
            assert_eq!(resume.to_agent(&text), text.as_str());
            assert_eq!(resume.to_client(&text), text.as_str());
        }
    }
}
