//! What the model is told about `code_exec`: how to write a script and how a tool's schema becomes a
//! call.
//!
//! Every tool is already in the model's tool list with its full schema, so this text does not repeat
//! them; it gives the rule for turning a schema into a call, and the real result shape of the tools a
//! script most often chains. The language notes match what the interpreter supports, and the drift
//! crate's tests run the examples below against the real interpreter and real tools.

use serde_json::Value;

/// Hard limits a script runs under; also quoted in the description so the model plans for them.
pub const MAX_TOOL_CALLS: usize = 50;
pub const MAX_SECONDS: u64 = 120;
pub const MAX_OUTPUT_BYTES: usize = 16 * 1024;

pub fn code_exec_tool_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "source": {
                "type": "string",
                "description": "Script source. Plain JavaScript-style text, not JSON, not in a code fence."
            }
        },
        "required": ["source"],
        "additionalProperties": false
    })
}

/// The name a tool has in a script: MCP tools are `server__tool` and keep that spelling.
pub fn js_name(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect()
}

/// What the model is told about `code_exec`. It is the same for every session, so it never moves the
/// request prefix the provider caches.
pub fn code_exec_tool_description() -> String {
    DESCRIPTION.to_string()
}

const DESCRIPTION: &str = r#"Run a script that calls several tools and returns only what you print. Use it when a task is many small steps whose results feed each other (search, then read every match, then summarise), instead of one tool call per step: you pay for one round trip, not one per step.

Converting a tool to a call: take the tool's name and its parameters from its schema in your tool list, and write `await tools.NAME({ param: value, ... })`: ONE object argument with the parameters as keys, exactly the JSON you would pass if you called the tool directly. The call returns that tool's result as an object (or a string), the same JSON a direct call returns. A failed call throws; catch it with try/catch or let it end the script. MCP tools keep their `server__tool` name: `tools.server__tool({...})`.

Results of the tools scripts chain most (field names are exact):
- file_glob -> { matches: string[], count }
- file_grep -> { files: [{ file, matches: [{ line_number, content }], count }], total_files, total_matches }
- file_read (start_line and end_line are required) -> { content, path, total_lines, start_line, end_line }
- directory_list -> { files: string[], directories: string[] }
- file_exists -> { exists, is_file, is_dir }
- shell_exec -> { stdout, stderr, exit_code }
- file_edit -> { path, mode, replacements }; file_write -> { path, bytes_written } Permissions, hooks and approvals apply to each call exactly as if you had called the tool yourself, so a call may be refused. `code_exec` itself, `agent`, `delegate` and `ask_user` cannot be called from a script.

Output: only `text(value)` output and the script's final `return` value come back to you (objects are printed as JSON). Everything else the script handles stays out of your context, so print a summary, not raw data. Output beyond ~16 KB is cut. Limits: 50 tool calls and 120 seconds per script.

Example:
```
const found = await tools.file_glob({ pattern: "src/**/*.rs" });
const hits = [];
for (const file of found.matches) {
  const r = await tools.file_grep({ path: file, pattern: "TODO" });
  if (r.total_matches > 0) { hits.push(file + ": " + r.total_matches); }
}
text(hits.join("\n"));
return hits.length;
```

The language is JavaScript-like but not all of JavaScript. Use:
- `let`/`const`, functions (hoisted) and arrow functions, `async`/`await`, `if`, `for (let i = 0; ...)`, `for (const x of xs)`, `for (const k in obj)`, `while`, `do/while`, `switch`, labeled `break`/`continue`, `try/catch/throw`, template strings, `?.`, `??`, `??=`, destructuring (declarations, loop heads, `[a, b] = [b, a]`, `...rest`), `...` spread, `in`, `delete`, `instanceof Error`, bitwise operators.
- Arrays: map filter forEach find findIndex some every reduce flatMap, join indexOf includes slice concat flat at entries keys, push pop shift unshift splice sort reverse, `new Array(n)`. `sort()` with no comparator orders by string form, as in JavaScript.
- Strings: split includes startsWith endsWith indexOf trim slice substring replace replaceAll repeat padStart padEnd, and regex `.test()`.
- Globals: JSON, Math, Number, String, Array.isArray, Array.from, Object.keys/values/entries/assign/fromEntries, Promise.all, parseInt, parseFloat, Date.now.
Differences: object keys come back in a fixed order (integer keys ascending, then alphabetical), not insertion order; `null + 1` is an error, not 1. Not available: `class`, `new` (except `new Error(msg)`), `Map`/`Set`/`Date` objects, generators, `import`, `require`, `console`, `fetch`, timers, a file system or a shell; reach those through `tools.*`. Variables captured by a closure created in a `for (let ...)` loop share one counter. Run independent calls together with `await Promise.all([...])`."#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_tool_names_keep_their_server_prefix_as_an_identifier() {
        assert_eq!(js_name("contexts__execute_tool"), "contexts__execute_tool");
        assert_eq!(js_name("a-b.c"), "a_b_c");
    }

    #[test]
    fn the_description_states_the_limits_the_runtime_enforces() {
        let d = code_exec_tool_description();
        assert!(d.contains(&format!("{MAX_TOOL_CALLS} tool calls")));
        assert!(d.contains(&format!("{MAX_SECONDS} seconds")));
        assert!(d.contains("16 KB") && MAX_OUTPUT_BYTES == 16 * 1024);
    }

    #[test]
    fn the_description_names_what_cannot_be_called_from_a_script() {
        let d = code_exec_tool_description();
        for name in ["code_exec", "agent", "delegate", "ask_user"] {
            assert!(d.contains(name), "{name}");
        }
    }

    #[test]
    fn the_description_does_not_repeat_the_tool_schemas_the_model_already_has() {
        let d = code_exec_tool_description();
        assert!(!d.contains("Tools you can call"), "no per-tool signature table");
        assert!(d.len() < 5_000, "{} bytes is more than the conversion rule needs", d.len());
    }

    #[test]
    fn the_schema_asks_for_one_source_string() {
        let schema = code_exec_tool_schema();
        assert_eq!(schema["required"], serde_json::json!(["source"]));
        assert_eq!(schema["properties"]["source"]["type"], "string");
    }
}
