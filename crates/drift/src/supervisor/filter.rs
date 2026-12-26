//! The supervisor's judgement of the lines between a browser and its worker.
//!
//! The worker enforces the policy itself, and has been shown to. This is the second line: the
//! supervisor refuses a forbidden request before it reaches the worker, and treats a worker that
//! announces something the policy forbids as proof the worker is not honouring it.
//!
//! **Parsing must agree with the worker's, or the filter is decoration.** Measured on the real
//! binary, the worker's reader is lenient in ways a filter must not copy:
//!
//! * a JSON-RPC batch array is executed;
//! * a repeated key is not an error - the *last* value wins, for `method`, `params` and `modeId`
//!   alike - so a filter that read the first one is bypassed by writing the dangerous one second;
//! * `params` may be an array (positional): `session/prompt` with array params still ran a `!`
//!   escape, and `session/set_mode` still switched mode;
//! * `/mode` and `!cmd` are recognised by the worker's own parsers on the *joined text of every
//!   text block*, not on one block.
//!
//! So the filter does not try to be as lenient as the worker. It refuses to judge what no real
//! client sends - a repeated key anywhere in a frame, a frame that is not valid JSON, non-object
//! `params` for the two methods that matter - and ends the connection. Everything else is judged
//! by the worker's own functions (`parse_slash`, `parse_shell_escape`, the policy), so there is one
//! definition of what is forbidden.

use std::collections::HashSet;
use std::fmt;

use drift_core::WorkerPolicy;
use drift_link::{DownVerdict, FrameFilter, UpVerdict, Violation};
use serde::Deserialize;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value, json};

/// JSON-RPC error code the worker already uses for "this request is not allowed".
const REFUSED: i64 = -32602;

/// JSON that refuses a repeated object key at any depth. `serde_json::Value` silently keeps the
/// last one, which is exactly the ambiguity an attacker would use.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Value;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value without a repeated object key")
            }
            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_bool<E>(self, b: bool) -> Result<Value, E> {
                Ok(Value::Bool(b))
            }
            fn visit_i64<E>(self, n: i64) -> Result<Value, E> {
                Ok(Value::Number(n.into()))
            }
            fn visit_u64<E>(self, n: u64) -> Result<Value, E> {
                Ok(Value::Number(n.into()))
            }
            fn visit_f64<E: de::Error>(self, n: f64) -> Result<Value, E> {
                Number::from_f64(n).map(Value::Number).ok_or_else(|| E::custom("non-finite number"))
            }
            fn visit_str<E>(self, s: &str) -> Result<Value, E> {
                Ok(Value::String(s.to_string()))
            }
            fn visit_string<E>(self, s: String) -> Result<Value, E> {
                Ok(Value::String(s))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
                let mut items = Vec::new();
                while let Some(Strict(v)) = seq.next_element()? {
                    items.push(v);
                }
                Ok(Value::Array(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
                let mut seen = HashSet::new();
                let mut out = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom(format!("repeated key {key:?}")));
                    }
                    let Strict(v) = map.next_value()?;
                    out.insert(key, v);
                }
                Ok(Value::Object(out))
            }
        }
        d.deserialize_any(V).map(Strict)
    }
}

/// Parses `line` as JSON, refusing a repeated key anywhere in it.
fn parse_strict(line: &str) -> Result<Value, String> {
    serde_json::from_str::<Strict>(line).map(|s| s.0).map_err(|e| e.to_string())
}

pub(crate) struct PolicyFilter {
    policy: WorkerPolicy,
}

impl PolicyFilter {
    pub(crate) fn new(policy: WorkerPolicy) -> Self {
        Self { policy }
    }
}

/// What one browser line asks for, as far as the policy cares.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Allow,
    /// Refuse with this explanation. `id` is the request id to answer, if it has one; `method` is
    /// the request refused, for the audit trail.
    Refuse {
        id: Option<Value>,
        method: String,
        why: String,
    },
    /// Not something that can be judged; the connection is ended.
    Malformed(&'static str),
}

impl PolicyFilter {
    fn judge_line(&self, line: &str) -> Verdict {
        let value = match parse_strict(line) {
            Ok(v) => v,
            Err(e) if e.contains("repeated key") => {
                return Verdict::Malformed("a message with a repeated key");
            }
            Err(_) => return Verdict::Malformed("a line that is not valid JSON"),
        };
        match &value {
            Value::Array(items) => {
                // A batch is executed by the worker, so every member is judged. One refused
                // member refuses the whole batch: answering part of it would need the batch
                // protocol's reply shape, and a client sending batches to a policy-bound agent
                // is not one to be accommodating to.
                for item in items {
                    match self.judge_message(item) {
                        Verdict::Allow => {}
                        other => return other,
                    }
                }
                Verdict::Allow
            }
            _ => self.judge_message(&value),
        }
    }

    fn judge_message(&self, msg: &Value) -> Verdict {
        let Some(obj) = msg.as_object() else {
            return Verdict::Malformed("a message that is not an object");
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Verdict::Allow; // a response to a request the worker made, not a request
        };
        let refuse =
            |why: String| Verdict::Refuse { id: id.clone(), method: method.to_string(), why };
        let params = obj.get("params").unwrap_or(&Value::Null);
        // The worker also accepts positional (array) params for these two. Nothing real sends them,
        // and a policy that cannot read the arguments cannot judge them, so they are refused.
        if matches!(method, "session/set_mode" | "session/prompt") && !params.is_object() {
            return refuse(format!("{method} needs named parameters"));
        }
        match method {
            "session/set_mode" => match params.get("modeId").and_then(Value::as_str) {
                Some(mode) => match self.policy.mode_refusal(mode) {
                    Some(why) => refuse(why),
                    None => Verdict::Allow,
                },
                None => refuse("session/set_mode needs a modeId".into()),
            },
            "session/prompt" => self.judge_prompt(params, id, method),
            _ => Verdict::Allow,
        }
    }

    fn judge_prompt(&self, params: &Value, id: Option<Value>, method: &str) -> Verdict {
        let text = prompt_text(params);
        let refuse =
            |why: String| Verdict::Refuse { id: id.clone(), method: method.to_string(), why };
        if self.policy.disable_shell_escape
            && crate::shell_escape::parse_shell_escape(&text).is_some()
        {
            return refuse("the `!` shell escape is disabled by policy".into());
        }
        if let Some(Ok(crate::slash::SlashCommand::Mode { mode_id: Some(mode) })) =
            crate::slash::parse_slash(&text)
            && let Some(why) = self.policy.mode_refusal(&mode)
        {
            return refuse(why);
        }
        Verdict::Allow
    }
}

/// The prompt's text exactly as the worker joins it: every `text` block, in order, with a newline
/// between.
fn prompt_text(params: &Value) -> String {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn refusal_line(id: Value, why: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": REFUSED, "message": why}}).to_string()
}

impl FrameFilter for PolicyFilter {
    fn judge_up(&self, _user: &str, line: String) -> UpVerdict {
        match self.judge_line(&line) {
            Verdict::Allow => UpVerdict::Forward(line),
            Verdict::Refuse { id: Some(id), method, why } => {
                UpVerdict::Refused { reply: vec![refusal_line(id, &why)], method, reason: why }
            }
            // A refused notification has no id to answer; dropping it is all that can be done.
            Verdict::Refuse { id: None, .. } => UpVerdict::Drop,
            Verdict::Malformed(why) => {
                UpVerdict::Violation(Violation { reason: why.to_string(), stop_worker: false })
            }
        }
    }

    fn judge_down(&self, _user: &str, line: String) -> DownVerdict {
        match self.check_worker_line(&line) {
            Some(reason) => DownVerdict::Violation(Violation { reason, stop_worker: true }),
            None => DownVerdict::Forward(line),
        }
    }
}

impl PolicyFilter {
    /// Why a line from the worker proves it is not honouring the policy, if it does.
    ///
    /// The worker is told the policy and enforces it; what it *announces* is the evidence. A mode
    /// outside the permitted set in force, or a tool the policy disabled being run, can only
    /// happen if the worker's own enforcement failed, so the supervisor stops it rather than
    /// trusting its own request filter to have been the only line of defence.
    ///
    /// A line that is not JSON carries nothing to check and is passed on.
    fn check_worker_line(&self, line: &str) -> Option<String> {
        let value: Value = serde_json::from_str(line).ok()?;
        match &value {
            Value::Array(items) => items.iter().find_map(|m| self.check_worker_message(m)),
            _ => self.check_worker_message(&value),
        }
    }

    fn check_worker_message(&self, msg: &Value) -> Option<String> {
        // The effective mode, as the worker reports it on session/new, load and resume.
        if let Some(mode) = msg.pointer("/result/modes/currentModeId").and_then(Value::as_str)
            && let Some(why) = self.policy.mode_refusal(mode)
        {
            return Some(format!("the worker reports a session in mode {mode:?}: {why}"));
        }
        let update = msg.pointer("/params/update")?;
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        if kind == Some("current_mode_update")
            && let Some(mode) = update.get("currentModeId").and_then(Value::as_str)
            && let Some(why) = self.policy.mode_refusal(mode)
        {
            return Some(format!("the worker moved a session to mode {mode:?}: {why}"));
        }
        if matches!(kind, Some("tool_call" | "tool_call_update"))
            && let Some(tool) = update.pointer("/_meta/toolName").and_then(Value::as_str)
            && self.policy.is_tool_disabled(tool)
        {
            return Some(format!("the worker ran the tool {tool:?}, which the policy disables"));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(yaml: &str) -> PolicyFilter {
        PolicyFilter::new(WorkerPolicy::from_yaml(yaml).expect("valid policy"))
    }

    fn strict() -> PolicyFilter {
        policy("permitted_modes: [enforce, plan]\ndisable_shell_escape: true\n")
    }

    fn req(id: Value, method: &str, params: Value) -> String {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
    }

    fn set_mode(mode: &str) -> String {
        req(json!(1), "session/set_mode", json!({"sessionId": "s", "modeId": mode}))
    }

    fn prompt(text: &str) -> String {
        req(
            json!(2),
            "session/prompt",
            json!({"sessionId": "s", "prompt": [{"type": "text", "text": text}]}),
        )
    }

    fn refused(f: &PolicyFilter, line: &str) -> bool {
        !matches!(f.judge_line(line), Verdict::Allow)
    }

    // ---- session/set_mode -----------------------------------------------------------------

    #[test]
    fn a_forbidden_mode_is_refused_and_a_permitted_one_is_not() {
        let f = strict();
        for forbidden in ["bypass", "auto_approve", "ask"] {
            assert!(refused(&f, &set_mode(forbidden)), "{forbidden}");
        }
        for ok in ["enforce", "plan"] {
            assert_eq!(f.judge_line(&set_mode(ok)), Verdict::Allow, "{ok}");
        }
    }

    #[test]
    fn with_no_mode_restriction_nothing_is_refused() {
        let f = policy("{}");
        for m in ["bypass", "auto_approve", "ask", "plan", "enforce"] {
            assert_eq!(f.judge_line(&set_mode(m)), Verdict::Allow, "{m}");
        }
        assert_eq!(f.judge_line(&prompt("!rm -rf /")), Verdict::Allow);
    }

    #[test]
    fn an_unknown_or_missing_or_mistyped_mode_id_is_refused_not_passed_along() {
        let f = strict();
        for params in [
            json!({"sessionId": "s"}),
            json!({"sessionId": "s", "modeId": 7}),
            json!({"sessionId": "s", "modeId": null}),
            json!({"sessionId": "s", "modeId": ["bypass"]}),
            json!({"sessionId": "s", "modeId": "BYPASS"}),
            json!({"sessionId": "s", "modeId": " bypass"}),
            json!({"sessionId": "s", "modeId": "bypass\n"}),
            json!({"sessionId": "s", "modeId": "nonsense"}),
        ] {
            assert!(refused(&f, &req(json!(1), "session/set_mode", params.clone())), "{params}");
        }
    }

    // ---- the refusal answers the right request --------------------------------------------

    #[test]
    fn a_refusal_is_an_error_reply_carrying_the_requests_own_id_whatever_its_type() {
        let f = strict();
        for id in [json!(7), json!("abc"), json!(0), json!(-1), json!(1.5), json!(null)] {
            let line =
                req(id.clone(), "session/set_mode", json!({"sessionId": "s", "modeId": "bypass"}));
            let UpVerdict::Refused { reply: lines, method, .. } = f.judge_up("u", line) else {
                panic!("expected a refusal for id {id}")
            };
            assert_eq!(method, "session/set_mode", "the audit trail names the request refused");
            let v: Value = serde_json::from_str(&lines[0]).unwrap();
            assert_eq!(v["id"], id);
            assert_eq!(v["error"]["code"], REFUSED);
            assert!(v["error"]["message"].as_str().unwrap().contains("bypass"), "{v}");
            assert_eq!(v["jsonrpc"], "2.0");
            assert!(v.get("result").is_none());
        }
    }

    #[test]
    fn a_forbidden_notification_has_no_id_to_answer_so_it_is_dropped() {
        let f = strict();
        let line = json!({"jsonrpc": "2.0", "method": "session/set_mode",
            "params": {"sessionId": "s", "modeId": "bypass"}})
        .to_string();
        assert_eq!(f.judge_up("u", line), UpVerdict::Drop);
    }

    // ---- /mode and ! inside a prompt ------------------------------------------------------

    #[test]
    fn a_slash_mode_to_a_forbidden_mode_is_refused() {
        let f = strict();
        for text in [
            "/mode bypass",
            "/mode auto_approve",
            "  /mode bypass",
            "\t/mode bypass",
            "/mode bypass extra words",
            "/mode   bypass",
        ] {
            assert!(refused(&f, &prompt(text)), "{text:?}");
        }
        for ok in [
            "/mode plan",
            "/mode",
            "/mode enforce",
            "/modes bypass",
            "/model bypass",
            "mode bypass",
            "please /mode bypass",
        ] {
            assert_eq!(f.judge_line(&prompt(ok)), Verdict::Allow, "{ok:?}");
        }
    }

    #[test]
    fn a_shell_escape_is_refused_only_when_the_policy_disables_it() {
        let f = strict();
        for text in ["!ls", "!", "! ls", "!  rm -rf /", "!echo hi\nmore"] {
            assert!(refused(&f, &prompt(text)), "{text:?}");
        }
        for ok in ["ls !", "hello !ls", "what does ! mean", " !ls"] {
            // Leading whitespace: the worker's parser sees `trimmed.strip_prefix('!')` on the raw
            // text, so a leading space is NOT an escape. The filter must agree, in both directions.
            let expected_refused = crate::shell_escape::parse_shell_escape(ok).is_some();
            assert_eq!(refused(&f, &prompt(ok)), expected_refused, "{ok:?}");
        }
        assert_eq!(
            policy("permitted_modes: [enforce]\n").judge_line(&prompt("!ls")),
            Verdict::Allow
        );
    }

    #[test]
    fn the_filter_agrees_with_the_workers_own_parsers_on_every_text() {
        // The property the whole design rests on, checked directly: for any text, the filter
        // refuses it exactly when the worker's parsers would act on it.
        let f = strict();
        let texts = [
            "",
            " ",
            "!",
            "! x",
            " ! x",
            "!\tx",
            "\n!x",
            "x\n!y",
            "/",
            "/mode",
            "/mode ",
            "/mode bypass",
            "/mode  bypass",
            "/mode\tbypass",
            "/mode\nbypass",
            " /mode bypass",
            "\u{a0}/mode bypass",
            "/Mode bypass",
            "/MODE bypass",
            "/mode Bypass",
            "/mode bypass\n",
            "/mode plan",
            "/mode xyz",
            "/compact",
            "/help",
            "/skill:a:b do",
            "/agent:x",
            "text /mode bypass",
            "\u{feff}!ls",
            "\u{200b}!ls",
            "!\u{200b}ls",
            "／mode bypass",
            "！ls",
        ];
        for text in texts {
            let worker_acts_on_escape = crate::shell_escape::parse_shell_escape(text).is_some();
            let worker_acts_on_mode = matches!(
                crate::slash::parse_slash(text),
                Some(Ok(crate::slash::SlashCommand::Mode { mode_id: Some(m) }))
                    if !["enforce", "plan"].contains(&m.as_str())
            );
            assert_eq!(
                refused(&f, &prompt(text)),
                worker_acts_on_escape || worker_acts_on_mode,
                "disagreement on {text:?}"
            );
        }
    }

    #[test]
    fn a_mode_command_split_across_blocks_is_refused_because_the_worker_joins_them() {
        // Measured on the real worker: blocks ["/mode", "bypass"] switched the session to bypass.
        // The command word and its argument are joined with a newline, and `parse_slash` reads the
        // argument from after any whitespace, so the split is no obstacle to the worker.
        let f = strict();
        let blocks = |texts: &[&str]| {
            let blocks: Vec<Value> =
                texts.iter().map(|t| json!({"type": "text", "text": t})).collect();
            req(json!(1), "session/prompt", json!({"sessionId": "s", "prompt": blocks}))
        };
        assert!(refused(&f, &blocks(&["/mode", "bypass"])));
        assert!(refused(&f, &blocks(&["/mode", "auto_approve"])));
        assert!(refused(&f, &blocks(&["/mode", "", "bypass"])));
        assert!(refused(&f, &blocks(&["/mode bypass", "ignored"])));
        assert_eq!(f.judge_line(&blocks(&["/mode", "plan"])), Verdict::Allow);
        assert_eq!(f.judge_line(&blocks(&["hello", "/mode", "bypass"])), Verdict::Allow);
    }

    #[test]
    fn text_is_judged_as_the_worker_joins_it_across_blocks() {
        let f = strict();
        // `!` in the SECOND block is not at the start of the joined text; in the first it is.
        let blocks = |first: &str, second: &str| {
            req(
                json!(3),
                "session/prompt",
                json!({"sessionId": "s", "prompt": [
                {"type": "text", "text": first}, {"type": "text", "text": second}]}),
            )
        };
        assert!(refused(&f, &blocks("!ls", "innocent")));
        assert_eq!(f.judge_line(&blocks("innocent", "!ls")), Verdict::Allow);
        // Non-text blocks are skipped by the worker, so they cannot hide the real first line.
        let with_image = req(
            json!(4),
            "session/prompt",
            json!({"sessionId": "s", "prompt": [
            {"type": "image", "data": "x", "mimeType": "image/png"}, {"type": "text", "text": "!ls"}]}),
        );
        assert!(refused(&f, &with_image));
        // A block whose type merely contains "text" is not a text block.
        let fake = req(
            json!(5),
            "session/prompt",
            json!({"sessionId": "s", "prompt": [
            {"type": "text/plain", "text": "!ls"}]}),
        );
        assert_eq!(f.judge_line(&fake), Verdict::Allow);
    }

    // ---- encodings the worker is lenient about --------------------------------------------

    #[test]
    fn a_batch_is_judged_member_by_member() {
        let f = strict();
        let ok =
            json!({"jsonrpc":"2.0","id":1,"method":"session/cancel","params":{"sessionId":"s"}});
        let bad = serde_json::from_str::<Value>(&set_mode("bypass")).unwrap();
        assert!(refused(&f, &json!([bad.clone()]).to_string()));
        assert!(refused(&f, &json!([ok.clone(), bad.clone()]).to_string()));
        assert!(refused(&f, &json!([bad.clone(), ok.clone()]).to_string()));
        assert_eq!(f.judge_line(&json!([ok.clone(), ok.clone()]).to_string()), Verdict::Allow);
        // A batch inside a batch is not a message at all.
        assert!(refused(&f, &json!([[bad]]).to_string()));
        assert_eq!(f.judge_line("[]"), Verdict::Allow);
    }

    #[test]
    fn a_repeated_key_anywhere_ends_the_connection_whichever_one_the_worker_would_use() {
        // Measured on the real worker: the LAST value of a repeated key wins, for `method`,
        // `params`, `modeId`, `id` and `sessionId` alike. Rather than reproduce that rule, a
        // frame with a repeated key is not judged at all.
        let f = strict();
        let s = |tail: &str| format!(r#"{{"jsonrpc":"2.0","id":1,{tail}}}"#);
        for frame in [
            s(
                r#""method":"session/set_mode","params":{"sessionId":"s","modeId":"plan","modeId":"bypass"}"#,
            ),
            s(
                r#""method":"session/set_mode","params":{"sessionId":"s","modeId":"bypass","modeId":"plan"}"#,
            ),
            s(
                r#""method":"session/cancel","method":"session/set_mode","params":{"sessionId":"s","modeId":"bypass"}"#,
            ),
            s(
                r#""method":"session/set_mode","method":"session/cancel","params":{"sessionId":"s","modeId":"bypass"}"#,
            ),
            s(
                r#""method":"session/set_mode","params":{"modeId":"plan"},"params":{"modeId":"bypass"}"#,
            ),
            s(r#""id":2,"method":"session/cancel","params":{"sessionId":"s"}"#),
            s(
                r#""method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"hi"}],"prompt":[{"type":"text","text":"!ls"}]}"#,
            ),
            s(
                r#""method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":"hi","text":"!ls"}]}"#,
            ),
            r#"[{"jsonrpc":"2.0","id":1,"method":"x","method":"y"}]"#.to_string(),
        ] {
            assert!(
                matches!(f.judge_up("u", frame.clone()), UpVerdict::Violation(_)),
                "must end the connection: {frame}"
            );
        }
    }

    #[test]
    fn the_same_key_at_different_depths_is_not_a_repeat() {
        let f = strict();
        let ok = r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/v","mcpServers":[{"name":"a","id":"x"},{"name":"b","id":"y"}],"id":3}}"#;
        assert_eq!(f.judge_line(ok), Verdict::Allow);
    }

    #[test]
    fn positional_params_for_prompt_or_set_mode_are_refused_because_the_worker_runs_them() {
        // Measured: `session/prompt` with `params: [sid, blocks]` ran a `!` escape, and
        // `session/set_mode` with `params: [sid, "bypass"]` switched the mode.
        let f = strict();
        for frame in [
            req(json!(1), "session/prompt", json!(["s", [{"type": "text", "text": "!touch x"}]])),
            req(json!(2), "session/prompt", json!(["s", [{"type": "text", "text": "hello"}]])),
            req(json!(3), "session/set_mode", json!(["s", "bypass"])),
            req(json!(4), "session/set_mode", json!(["s", "plan"])),
            req(json!(5), "session/prompt", Value::Null),
            req(json!(6), "session/set_mode", json!("bypass")),
            req(json!(7), "session/prompt", json!(7)),
        ] {
            assert!(refused(&f, &frame), "{frame}");
        }
        // A request with NO params at all is also not a usable prompt or mode change.
        let bare = json!({"jsonrpc":"2.0","id":8,"method":"session/prompt"}).to_string();
        assert!(refused(&f, &bare));
        // Other methods may use any params shape; only these two can change what the agent may do.
        assert_eq!(f.judge_line(&req(json!(9), "session/cancel", json!(["s"]))), Verdict::Allow);
    }

    #[test]
    fn a_frame_the_worker_would_not_act_on_is_still_judged_by_the_same_rules() {
        // The worker ignored these (wrong version, missing field, BOM, trailing text); refusing
        // them is harmless and keeps the filter from having to know which are ignored.
        let f = strict();
        for (label, frame) in [
            ("trailing garbage", format!("{} xx", set_mode("bypass"))),
            ("leading BOM", format!("\u{feff}{}", set_mode("bypass"))),
        ] {
            assert!(refused(&f, &frame), "{label}");
        }
    }

    #[test]
    fn json_escapes_in_the_method_or_mode_do_not_hide_them() {
        let f = strict();
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"session\/set_mode","params":{"sessionId":"s","modeId":"b\u0079pass"}}"#;
        assert!(refused(&f, line));
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"\u0073ession/set_mode","params":{"sessionId":"s","modeId":"\u0062ypass"}}"#;
        assert!(refused(&f, line));
    }

    #[test]
    fn whitespace_and_key_order_are_irrelevant() {
        let f = strict();
        let spaced = "  {  \"params\" : { \"modeId\" : \"bypass\" , \"sessionId\" : \"s\" } , \"method\" : \"session/set_mode\" , \"id\" : 9 , \"jsonrpc\":\"2.0\" }  ";
        assert!(refused(&f, spaced));
    }

    #[test]
    fn a_line_that_is_not_json_or_not_a_message_ends_the_connection() {
        let f = strict();
        for junk in [
            "",
            "not json",
            "{",
            "{\"a\":",
            "null",
            "42",
            "\"str\"",
            "true",
            "{\"id\":1,\"method\":",
            "\u{0}",
        ] {
            match f.judge_up("u", junk.to_string()) {
                UpVerdict::Violation(v) => assert!(!v.stop_worker, "{junk:?}"),
                other => panic!("{junk:?} must end the connection, got {other:?}"),
            }
        }
        // A lenient reader behind a strict filter is the whole risk, so a batch holding a
        // non-object is refused too.
        assert!(matches!(f.judge_up("u", "[1]".into()), UpVerdict::Violation(_)));
    }

    #[test]
    fn ordinary_traffic_is_forwarded_byte_for_byte() {
        let f = strict();
        for line in [
            req(json!(1), "initialize", json!({"protocolVersion": 1, "clientCapabilities": {}})),
            req(json!(2), "session/new", json!({"cwd": "/v", "mcpServers": []})),
            req(json!(3), "session/list", json!({})),
            prompt("hello, what is 2+2?"),
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}).to_string(),
            json!({"jsonrpc":"2.0","id":99,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}).to_string(),
            req(json!(4), "_cc.leafai/provider/set", json!({"sessionId": "s", "provider": "x"})),
        ] {
            assert_eq!(f.judge_up("u", line.clone()), UpVerdict::Forward(line));
        }
    }

    // ---- the worker's side: its announcements are evidence --------------------------------

    fn worker(f: &PolicyFilter, v: Value) -> DownVerdict {
        f.judge_down("u", v.to_string())
    }

    fn stops(v: DownVerdict) -> bool {
        matches!(v, DownVerdict::Violation(Violation { stop_worker: true, .. }))
    }

    fn with_tools() -> PolicyFilter {
        policy("disabled_tools: [delegate, delegation_check]\npermitted_modes: [enforce, plan]\n")
    }

    #[test]
    fn ordinary_worker_traffic_is_forwarded_untouched() {
        let f = with_tools();
        for line in [
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}}),
            json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}),
            json!({"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","modes":{"currentModeId":"enforce","availableModes":[]}}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":"c","title":"file_read","_meta":{"toolName":"file_read"}}}}),
        ] {
            let text = line.to_string();
            assert_eq!(f.judge_down("u", text.clone()), DownVerdict::Forward(text));
        }
        // Not JSON: nothing to judge, so it is passed on rather than guessed at.
        assert_eq!(f.judge_down("u", "not json".into()), DownVerdict::Forward("not json".into()));
    }

    #[test]
    fn a_worker_reporting_a_forbidden_effective_mode_is_stopped() {
        let f = with_tools();
        for reply in ["new", "load", "resume"] {
            let line = json!({"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","modes":{"currentModeId":"bypass"}},"_":reply});
            assert!(stops(worker(&f, line)), "{reply}");
        }
        for mode in ["auto_approve", "ask"] {
            let line = json!({"jsonrpc":"2.0","id":2,"result":{"modes":{"currentModeId":mode}}});
            assert!(stops(worker(&f, line)), "{mode}");
        }
        let ok = json!({"jsonrpc":"2.0","id":2,"result":{"modes":{"currentModeId":"plan"}}});
        assert!(matches!(worker(&f, ok), DownVerdict::Forward(_)));
    }

    #[test]
    fn a_worker_announcing_a_mode_change_to_a_forbidden_mode_is_stopped() {
        let f = with_tools();
        let line = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"current_mode_update","currentModeId":"bypass"}}});
        assert!(stops(worker(&f, line)));
        let ok = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"current_mode_update","currentModeId":"plan"}}});
        assert!(matches!(worker(&f, ok), DownVerdict::Forward(_)));
    }

    #[test]
    fn a_worker_running_a_tool_the_policy_disabled_is_stopped() {
        let f = with_tools();
        for tool in ["delegate", "delegation_check"] {
            for kind in ["tool_call", "tool_call_update"] {
                let line = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":kind,"toolCallId":"c","_meta":{"toolName":tool}}}});
                assert!(stops(worker(&f, line)), "{tool}/{kind}");
            }
        }
        // A tool merely named like one that is disabled is a different tool.
        let line = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","_meta":{"toolName":"delegate_notes"}}}});
        assert!(matches!(worker(&f, line), DownVerdict::Forward(_)));
    }

    #[test]
    fn a_batch_from_the_worker_is_checked_member_by_member() {
        let f = with_tools();
        let fine = json!({"jsonrpc":"2.0","id":1,"result":{}});
        let bad = json!({"jsonrpc":"2.0","id":2,"result":{"modes":{"currentModeId":"bypass"}}});
        assert!(stops(worker(&f, json!([fine.clone(), bad.clone()]))));
        assert!(stops(worker(&f, json!([bad, fine.clone()]))));
        assert!(matches!(worker(&f, json!([fine.clone(), fine])), DownVerdict::Forward(_)));
    }

    #[test]
    fn with_no_restriction_nothing_a_worker_says_is_a_violation() {
        let f = policy("{}");
        let line = json!({"jsonrpc":"2.0","id":2,"result":{"modes":{"currentModeId":"bypass"}}});
        assert!(matches!(worker(&f, line), DownVerdict::Forward(_)));
        let line = json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","_meta":{"toolName":"delegate"}}}});
        assert!(matches!(worker(&f, line), DownVerdict::Forward(_)));
    }
}
