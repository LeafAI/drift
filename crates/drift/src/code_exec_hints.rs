//! What to write instead, for the errors a model-written script most often hits.
//!
//! A script that fails tells the model *what* broke ("class declarations are not supported"), but
//! not what to do about it, so the model retries with the same idea in another spelling or gives up
//! on `code_exec`. A hint is one line, appended to the error, saying which supported construct does
//! the same job. The match is on the interpreter's own message text, so a message that changes
//! simply stops producing a hint; it never produces a wrong one.

/// One hint per known failure: if the error text contains `when`, say `hint`.
const HINTS: &[(&str, &str)] = &[
    (
        "classes are not supported",
        "use plain objects and functions: `const make = (x) => ({ x, get: () => x })`.",
    ),
    (
        "new Map",
        "use a plain object as the map (`const m = {}; m[key] = value; key in m; Object.keys(m)`).",
    ),
    (
        "new Set",
        "use an array and `includes`, or an object whose keys are the members (`const seen = {}; seen[x] = true`).",
    ),
    ("new Date", "only `Date.now()` exists (milliseconds); there are no Date objects."),
    (
        "new Promise",
        "there are no timers or hand-made promises; use `await tools.NAME(...)` and `Promise.all([...])`.",
    ),
    (
        "yield not supported",
        "generators are not available; build an array (`const items = []; items.push(x)`) and loop over it.",
    ),
    (
        "`await` is only allowed within async functions",
        "top-level `await` works in a script, but not inside a plain `function`/arrow: declare it `async`.",
    ),
    ("console is not defined", "use `text(value)` to print; only what you print is returned."),
    (
        "require is not defined",
        "there is no module system; every capability is a tool: `await tools.NAME({...})`.",
    ),
    (
        "fs is not defined",
        "there is no file system in a script; use `await tools.file_read({...})` and the other file tools.",
    ),
    (
        "process is not defined",
        "there is no `process`; use `await tools.shell_exec({ command: \"...\" })` for the environment.",
    ),
    (
        "fetch is not defined",
        "there is no network access in a script; use a tool such as `web_fetch`: `await tools.web_fetch({ url })`.",
    ),
    (
        "setTimeout is not defined",
        "there are no timers; to wait, run `await tools.shell_exec({ command: \"sleep 1\" })`.",
    ),
    ("cannot assign to ", "a `const` cannot be reassigned; declare it with `let` if it changes."),
    (
        "only arrays and strings can be spread",
        "to copy an object use `Object.assign({}, obj)` or `{ ...obj }` inside an object literal.",
    ),
    (
        "must be an object or array",
        "`key in x` needs an object or array on the right; check the value is not `undefined` first (`x ?? {}`).",
    ),
    (
        "cannot read property",
        "the value was `null` or `undefined`; guard with `?.` (`a?.b`) or `??` (`a ?? {}`).",
    ),
    (
        "cannot add ",
        "convert first: `String(x)` to join text, `Number(x)` to add numbers; `null`/`undefined` must be handled before adding.",
    ),
    (
        "cannot call undefined",
        "that property is not a function here; check its spelling, or use `typeof f === \"function\"`.",
    ),
    (
        "has no method",
        "that method does not exist here; the description lists the array and string methods that do (for example `arr.filter(f)`, `str.split(sep)`).",
    ),
    (
        "instanceof with this class",
        "only `Error`, `TypeError`, `RangeError`, `SyntaxError` and `Array` can follow `instanceof`; for anything else test a field (`typeof x.f === \"function\"`).",
    ),
    (
        "could not parse the script",
        "check brackets and quotes; `source` is plain JavaScript text, not JSON and not wrapped in a ``` code fence.",
    ),
];

/// The hint for `error`, if one is known.
pub(crate) fn hint_for(error: &str) -> Option<&'static str> {
    HINTS.iter().find(|(when, _)| error.contains(when)).map(|(_, hint)| *hint)
}

/// `error`, with a `hint:` line when one is known. An error that already has one is left alone.
pub(crate) fn with_hint(error: String) -> String {
    if error.contains("\nhint: ") {
        return error;
    }
    match hint_for(&error) {
        Some(hint) => format!("{error}\nhint: {hint}"),
        None => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_failure_gets_one_hint_line_after_the_error() {
        let out = with_hint("Reference error: console is not defined".to_string());
        assert!(out.starts_with("Reference error: console is not defined\nhint: "), "{out}");
        assert!(out.contains("text("), "{out}");
        assert_eq!(out.matches("hint:").count(), 1);
    }

    #[test]
    fn an_unknown_failure_is_returned_untouched() {
        assert_eq!(with_hint("uncaught error: boom".to_string()), "uncaught error: boom");
    }

    #[test]
    fn a_hint_is_not_added_twice() {
        let once = with_hint("Reference error: fs is not defined".to_string());
        assert_eq!(with_hint(once.clone()), once);
    }

    #[test]
    fn the_first_matching_hint_wins_so_specific_ones_come_before_general_ones() {
        // "cannot read property" is general; the `in` message mentions neither it nor `cannot add`.
        let hint = hint_for(
            "Type error: cannot use `in` on number: the right side must be an object or array",
        );
        assert!(hint.is_some_and(|h| h.contains("`key in x`")), "{hint:?}");
    }

    #[test]
    fn every_hint_is_a_single_line_and_names_something_to_write() {
        for (when, hint) in HINTS {
            assert!(!hint.contains('\n'), "{when}");
            assert!(hint.contains('`'), "{when}: a hint should show the code to write");
        }
    }
}
