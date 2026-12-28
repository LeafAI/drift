//! Which tool calls ask to run in the background.
//!
//! One definition, shared by the layer that builds the model's tool list (which must not run such a
//! call while the SDK generates) and by the turn loop (which starts it as a task instead).

use serde_json::Value;

/// The name of the argument that asks for a background run.
pub const BACKGROUND_ARG: &str = "background";

/// Asks for a background run that sends its output while it runs. Implies [`BACKGROUND_ARG`].
pub const EMITTER_ARG: &str = "emitter";
/// With an emitter: a regular expression; the first line that matches ends the run.
pub const UNTIL_ARG: &str = "until";
/// With an emitter: the least seconds between two messages.
pub const EMIT_EVERY_ARG: &str = "emit_every_secs";

/// The tools whose output an emitter can send. `script_exec` has none.
pub const EMITTER_CAPABLE: &[&str] = &["shell_exec", "code_exec"];

/// The tools that can run in the background.
pub const BACKGROUND_CAPABLE: &[&str] = &["shell_exec", "script_exec", "code_exec"];

/// Whether `tool`'s call with `arguments` asks to run in the background: the tool can, and
/// `background` (or `emitter`) is exactly `true`. A string `"true"` or a number does not count, so a model that
/// sends the wrong type gets a normal, blocking call rather than a surprise.
pub fn wants_background(tool: &str, arguments: &Value) -> bool {
    let on = |name: &str| arguments.get(name) == Some(&Value::Bool(true));
    BACKGROUND_CAPABLE.contains(&tool) && (on(BACKGROUND_ARG) || on(EMITTER_ARG))
}

/// `arguments` without what is about the background run, for passing on to the tool itself.
pub fn without_background_flag(arguments: &Value) -> Value {
    let mut args = arguments.clone();
    if let Some(map) = args.as_object_mut() {
        for name in [BACKGROUND_ARG, EMITTER_ARG, UNTIL_ARG, EMIT_EVERY_ARG] {
            map.remove(name);
        }
    }
    args
}

/// The description the model reads for the `background` argument. One line, because every session
/// pays for it in each of the three tools.
pub const ARG_DESCRIPTION: &str = "Set true to run this in the background: it returns a task id at \
once and its result (exit status and the end of its output) is added to the conversation when it \
finishes. Use for long builds, test runs or servers; see /task.";

/// The arguments of an emitter, for the schema of a tool of [`EMITTER_CAPABLE`].
pub fn emitter_properties() -> [(&'static str, Value); 3] {
    [
        (
            EMITTER_ARG,
            serde_json::json!({ "type": "boolean", "description":
                "With background: send each printed line (for code_exec each text()) to the \
                 conversation while it runs, collected into at most one message a minute, and say \
                 why it ended. For watching a log, a topic or a queue without starting a task again \
                 and again. Runs until it ends, `until` matches, `timeout_secs` (no default here) or \
                 task_stop. Make programs flush every line." }),
        ),
        (
            UNTIL_ARG,
            serde_json::json!({ "type": "string", "description":
                "With emitter: a regex; the first line that matches ends the task and is sent at \
                 once." }),
        ),
        (
            EMIT_EVERY_ARG,
            serde_json::json!({ "type": "integer", "minimum": 1, "description":
                "With emitter: least seconds between messages (default 60). Each one costs a turn." }),
        ),
    ]
}

/// `schema` with the `background` argument (and those of an emitter) added, for the tools that support it. Other tools'
/// schemas, and one that already declares `background` itself, are returned unchanged.
pub fn inject_background_arg(tool: &str, mut schema: schemars::Schema) -> schemars::Schema {
    if !BACKGROUND_CAPABLE.contains(&tool) {
        return schema;
    }
    let Some(obj) = schema.as_object_mut() else { return schema };
    if !obj.get("properties").is_some_and(Value::is_object) {
        obj.insert("properties".to_string(), serde_json::json!({}));
    }
    if let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut)
        && !props.contains_key(BACKGROUND_ARG)
    {
        props.insert(
            BACKGROUND_ARG.to_string(),
            serde_json::json!({ "type": "boolean", "description": ARG_DESCRIPTION }),
        );
        if EMITTER_CAPABLE.contains(&tool) {
            props.extend(emitter_properties().map(|(name, schema)| (name.to_string(), schema)));
        }
    }
    schema
}

/// What the SDK is told when it is about to run a call that asks for the background: the turn
/// loop starts the real task, so this is only a placeholder that is never shown to the model.
pub const DEFERRED_NOTE: &str = "{\"note\":\"deferred: starts as a background task\"}";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_three_exec_tools_with_background_true_run_in_the_background() {
        for tool in ["shell_exec", "script_exec", "code_exec"] {
            assert!(wants_background(tool, &json!({"background": true})), "{tool}");
        }
        assert!(!wants_background("file_read", &json!({"background": true})));
        assert!(!wants_background("web_fetch", &json!({"background": true})));
        assert!(!wants_background("shell_exec", &json!({"background": false})));
        assert!(wants_background("shell_exec", &json!({"emitter": true})));
        assert!(!wants_background("shell_exec", &json!({"emitter": "true"})));
        assert_eq!(
            without_background_flag(&json!({
                "command": "c", "emitter": true, "background": true, "until": "x",
                "emit_every_secs": 5
            })),
            json!({ "command": "c" })
        );
        assert!(!wants_background("shell_exec", &json!({})));
    }

    fn schema(v: serde_json::Value) -> schemars::Schema {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn the_background_argument_is_added_to_the_three_exec_tools_and_to_no_other() {
        for tool in BACKGROUND_CAPABLE {
            let out = inject_background_arg(
                tool,
                schema(json!({"type":"object","properties":{"x":{"type":"string"}}})),
            );
            let props = &out.as_object().unwrap()["properties"];
            assert_eq!(props["background"]["type"], "boolean", "{tool}");
            assert!(props["x"].is_object(), "{tool}: existing properties stay");
            assert_eq!(props["until"].is_object(), *tool != "script_exec", "{tool}");
            assert!(
                !out.as_object()
                    .unwrap()
                    .get("required")
                    .is_some_and(|r| r.to_string().contains("background")),
                "{tool}: it is optional"
            );
        }
        let other = schema(json!({"type":"object","properties":{"x":{"type":"string"}}}));
        assert_eq!(inject_background_arg("file_read", other.clone()), other);
    }

    #[test]
    fn a_schema_that_declares_background_itself_is_left_alone_and_one_without_properties_gains_it()
    {
        let own = schema(json!({"type":"object","properties":{"background":{"type":"string"}}}));
        assert_eq!(inject_background_arg("shell_exec", own.clone()), own);
        let bare = inject_background_arg("shell_exec", schema(json!({"type":"object"})));
        assert!(bare.as_object().unwrap()["properties"]["background"].is_object());
    }

    #[test]
    fn the_argument_description_is_one_short_line_that_names_the_use_and_the_command() {
        assert!(!ARG_DESCRIPTION.contains('\n'));
        assert!(
            ARG_DESCRIPTION.len() < 260,
            "{} bytes is more than every session should pay",
            ARG_DESCRIPTION.len()
        );
        assert!(ARG_DESCRIPTION.contains("/task"));
        assert!(ARG_DESCRIPTION.contains("background"));
    }

    #[test]
    fn a_background_flag_of_the_wrong_type_is_not_a_request() {
        for bad in [json!("true"), json!(1), json!(null), json!("yes"), json!([true])] {
            assert!(!wants_background("shell_exec", &json!({"background": bad})), "{bad}");
        }
    }

    #[test]
    fn the_flag_is_removed_before_the_tool_sees_its_arguments() {
        let args = json!({"command": "make", "background": true, "timeout_secs": 600});
        assert_eq!(without_background_flag(&args), json!({"command": "make", "timeout_secs": 600}));
        assert_eq!(args["background"], true, "the original is not changed");
        assert_eq!(without_background_flag(&json!("not an object")), json!("not an object"));
    }
}
