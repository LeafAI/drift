# Drift — Production Readiness Issues

Tracked findings from the feature-vs-implementation audit. Each entry: severity, location, problem, and resolution status. Severity drives the fix loop — the goal is **zero open Medium+ issues**.

Audit method: four parallel crate audits, then every Critical/High claim was **manually verified against source** before being accepted. Several agent-reported "Critical" findings were false positives and are recorded below under *Rejected* with evidence, so they are not re-raised.

_Last updated: 2026-06-16 (iteration 13 — fresh parallel re-audit of core/provider/persistence + tools/binary confirmed **zero open Medium+ issues**. One agent-flagged "Medium" (script_exec bypasses an installed policy) was investigated and rejected as consistent with the intentional coarse `shell:exec` trust boundary — see Rejected. Iteration 12 — fresh full audit. Fixed 1 High (persistence dropped reasoning-model `ReasonedResponse` tool calls → orphaned tool_result on resume) + 3 Medium: experimental VM emitted no opcode for `{}` (stack desync); recursive `file_grep`/`file_glob` bypassed explicit sub-path denies (opt-in per-path recheck via `execute_with_permissions`); symlink/lexical permission divergence (opt-in `canonicalize_symlinks` re-check). Both prior deferred design decisions were resolved with maintainer-chosen opt-in, backward-compatible fixes. **Zero open Medium+ issues.** Three remaining VM value-divergences (object string-indexing, `.length`, try/catch) are recorded below as **experimental-path gaps below the production Medium+ bar** — the VM is documented opt-in/incomplete and is not on any shipped path; FEATURES.md states this.)_

> **Iteration 11 summary (superseded header):** fixed 2 High (parser stack-overflow abort; persistence dropped standalone assistant tool-call blocks) + 2 Medium (anthropic-compat empty assistant content; `file_glob` pattern escaped its declared read permission).

---

## Open

_No open Medium+ issues._

## Experimental-path gaps (below the production Medium+ bar — recorded, not fixed)

The bytecode VM (`compiler.rs` + `vm.rs`, `Interpreter::evaluate_vm`) is documented in `FEATURES.md` as **experimental, opt-in, incomplete, and not used by any shipped path** — the default `evaluate` runs the tree-walker, which has full feature coverage. `evaluate_vm` is referenced only by its own tests and the docs (verified: no call site in `drift`, `drift-tools`, `acp_server`, or `run.rs`). The divergences below produce wrong *values* on the opt-in VM but cannot affect any shipped behavior, so they are not counted as production Medium+ issues. They are listed so whoever continues "Phase 5a" can close them, and `FEATURES.md` now warns embedders explicitly.

- **`o["k"]` (object string-indexing) returns/stores nothing on the VM.** `vm.rs` `GetIndex` (~302) and `SetIndex` (~320) only match `(Array, Number)`; an object keyed by a string falls through to the catch-all → `Undefined` on read, write discarded. The tree-walker supports `(Object, String)` (`interpreter.rs:555`).
- **`.length` returns `undefined` on the VM.** `vm.rs` `GetMember` (~269) returns `Undefined` for any non-`Object` receiver, and the compiler emits a plain `GetMember` for `.length` with no array/string special-case (the tree-walker special-cases it at `interpreter.rs:521-534`).
- **`try`/`catch`/`finally` is non-functional on the VM.** `compiler.rs` never emits `TryPush`/`TryPop`, so a thrown value finds no handler and escapes as `VmResult::Error`; `run_chunk_continuation` is also a stub. This is an unbuilt feature, already noted in `FEATURES.md`.

## Resolved (iteration 12 — found by fresh audit, fixed same iteration)

### [MEDIUM] Lexical permission check diverged from symlink-following file access — RESOLVED
- **Where:** `crates/drift-tools/src/lib.rs` (`ToolRegistry::set_canonicalize_paths`, `canonicalize_fs_permission`, `check_tool_permissions`), `crates/drift/src/config.rs` (`SecurityConfig::canonicalize_symlinks`), `crates/drift/src/main.rs` (`build_tool_registry` wiring)
- **Problem:** Permissions are declared against a *lexically* normalized path (`..`/`.` collapsed textually). The subsequent `std::fs` open follows symlinks, so a path passing the lexical check (`/project/data/link`) could, if `link` is a symlink, resolve at open time to a file outside the allowed set (`/etc/passwd`) — the declared permission and the bytes actually read could diverge once an explicit policy was installed.
- **Decision:** Maintainer chose the opt-in canonicalize-and-re-check path (option 1) over documenting the lexical contract as won't-fix.
- **Fix landed:** Added `ToolRegistry::set_canonicalize_paths(bool)` (default **off**, preserving the lexical contract and never blocking non-existent write targets). When enabled, after a declared `FsRead`/`FsWrite` permission passes the lexical check, an **existing** path is canonicalized via `std::fs::canonicalize` and — when the resolved target differs — re-checked against the policy, so a symlink escaping the allowed tree is denied. Surfaced as `security.canonicalize_symlinks` in config and wired through `build_tool_registry` (the single production registry constructor). The TOCTOU window inherent to canonicalize-then-open is acknowledged but unchanged from any check-then-use model; the gain is closing the static symlink-escape hole for policies that opt in.
- **Tests:** `test_canonicalize_paths_rechecks_symlink_target` (unix) — a symlink on the allowed path resolving *outside* the allowed tree passes in default lexical mode (backward compatible) but is rejected once canonicalize mode is on, while a symlink resolving *inside* the allowed tree still passes.

### [MEDIUM] Recursive `file_grep` / `file_glob` bypassed explicit sub-path denies — RESOLVED
- **Where:** `crates/drift-tools/src/lib.rs` (`Tool::execute_with_permissions`, `ToolRegistry::execute_checked`), `crates/drift-tools/src/tools/file.rs` (`FileGrepTool`), `crates/drift-tools/src/tools/file_ops.rs` (`FileGlobTool`)
- **Problem:** Both tools declared a *single* top-level `FsRead` permission, then recursively walked everything beneath it. `ToolRegistry::check_tool_permissions` only validated that one declared permission, so a configured `PermissionSet` with a broad parent allow plus a sub-path deny (`allow fs:read:/project*` + `deny fs:read:/project/secret/*`) was bypassed — `file_grep path=/project` returned content of files under `/project/secret/` and `file_glob` listed their paths.
- **Decision:** Maintainer chose the additive opt-in path (option 1) over documenting the coarse contract.
- **Fix landed:** Added a `Tool::execute_with_permissions(&self, input, Option<&PermissionSet>)` trait hook (default delegates to `execute`, so all other tools are untouched). `ToolRegistry::execute_checked` now routes through it, passing the configured `PermissionSet`. `FileGrepTool` and `FileGlobTool` override it and skip any walked/matched path the policy *explicitly denies* via `PermissionSet::is_denied` (new method that consults **only** the deny list). Purely additive: allow-only and no-policy configurations never skip anything, so existing behavior is unchanged; only explicit sub-path denies are now honored during recursion.
- **Tests:** `PermissionSet::is_denied` unit test `test_is_denied_only_consults_deny_list` (drift-core); `test_file_grep_skips_explicitly_denied_subpath` and `test_file_glob_skips_explicitly_denied_subpath` (drift-tools) each assert the no-policy baseline and allow-only policy return all files, while an explicit sub-path deny subtracts exactly the denied subtree.

### [HIGH] Session persistence dropped reasoning-model `ReasonedResponse` tool calls (orphaned tool_result on resume → HTTP 400) — RESOLVED
- **Where:** `crates/drift-core/src/persistence.rs` (`StoredMessage`, new `StoredToolCall` + `ReasonedToolCall` variant, `From<&Message>`, `to_aisdk_message`)
- **Problem:** The iteration-11 fix added a `StoredMessage::ToolCall` variant for the standalone `LanguageModelResponseContentType::ToolCall` content type, but a *thinking* model (DeepSeek R1, OpenAI o1) emits an assistant turn as `ReasonedResponse { reasoning, text, tool_calls, .. }` — reasoning **and** tool calls in one message. The `From<&Message>` arm matched `ReasonedResponse { text, reasoning, .. }` and discarded `tool_calls` (the `..`), storing text-only; `to_aisdk_message` rebuilt it with `tool_calls: Vec::new()`. So on save→load a reasoning-model tool call vanished while the following `tool` result survived — the exact orphaned-`tool_result` condition (HTTP 400 from strict providers) the iteration-11 fix targeted, just on the reasoning-model path it did not cover. `anthropic_compat.rs` already renders these tool calls, confirming reasoning turns legitimately carry them, so the gap was real, not theoretical.
- **Fix landed:** Added `StoredToolCall { tool_name, tool_call_id, input }` and a `StoredMessage::ReasonedToolCall { text, reasoning, tool_calls }` variant. `From<&Message>` now: when `ReasonedResponse.tool_calls` is empty, keeps the compact `Assistant { content, reasoning }` form (unchanged on-disk format); when non-empty, emits `ReasonedToolCall` preserving every call's name/id/input. `to_aisdk_message` reconstructs `ReasonedResponse` with the tool calls threaded back through `ToolCallInfo`, so each id still matches the following tool result after reload.
- **Tests:** `test_reasoned_response_tool_calls_survive_roundtrip` (stored variant is `ReasonedToolCall`; restored `ReasonedResponse` preserves reasoning, text, and the call's name/id/input), `test_reasoned_response_without_tool_calls_stays_assistant` (empty-tool_calls reasoning turn keeps the compact `Assistant` form).

### [MEDIUM] Experimental VM emitted no opcode for the empty object literal `{}`, desyncing the stack — RESOLVED
- **Where:** `crates/drift-script/src/compiler.rs` (`Expr::Object` lowering)
- **Problem:** When an object literal had zero key/value pairs and no spread (`{}`), neither the `pending_pairs > 0` nor the `has_base` branch fired, so the compiler emitted **nothing** — the expression left no value on the VM stack. A following `StoreLocal` then popped an unrelated value, shifting every subsequent local binding (`const o = {}; const n = 7; n;` mis-bound `n`). Unlike the other VM divergences (localized wrong values), this corrupts the stack for *unrelated* code. (VM-only; the tree-walker is unaffected and remains the only shipped engine.)
- **Fix landed:** Added an `else if !has_base { emit(NewObject, 0) }` branch so `{}` emits `NewObject` with operand 0 — which drains zero entries and pushes an empty map (the VM's `NewObject` already handles count 0 correctly). The empty object is now on the stack and bindings no longer shift.
- **Tests:** `test_vm_empty_object_literal_does_not_desync_stack` (asserts `{}` yields an `Object` on the VM matching the tree-walker, and that a binding declared *after* `{}` still resolves to its correct value — proving no stack desync).
- **Note:** The remaining VM value-divergences (object string-indexing, `.length`, try/catch) are recorded above under *Experimental-path gaps* rather than fixed, since the VM is non-shipped/experimental and `FEATURES.md` now documents them.

## Resolved (iteration 11 — found by fresh audit, fixed same iteration)

### [HIGH] Session persistence dropped assistant tool-call blocks (orphaned tool_result on resume → HTTP 400) — RESOLVED
- **Where:** `crates/drift-core/src/persistence.rs` (`StoredMessage`, `From<&Message>`, `to_aisdk_message`)
- **Problem:** `StoredMessage` had no representation for an assistant `tool_use`/`ToolCall` block. The `From<&Message>` conversion collapsed any assistant turn to its text (`ToolCall` → empty `Assistant`), so when a session was saved and later reloaded, the assistant tool-call turns vanished while the following `tool` results survived. On resume this produced exactly the orphaned-`tool_result` condition that strict providers (Anthropic/OpenAI) reject with HTTP 400 — the on-disk counterpart of the iteration-10 in-memory ACP-history fix. Every resumed multi-turn tool conversation broke on the next request.
- **Fix landed:** Added a `StoredMessage::ToolCall { tool_name, tool_call_id, input }` variant. `From<&Message>` now maps `LanguageModelResponseContentType::ToolCall(info)` to it (preserving name, id, and input), and `to_aisdk_message` reconstructs `Message::Assistant(ToolCall(ToolCallInfo))` with the id and input threaded back through `ToolCallInfo`. A saved tool-call turn now round-trips intact, so its id still matches the following tool result after reload.
- **Tests:** `test_stored_message_tool_call_roundtrip_preserves_id` (stored variant is `ToolCall`; restored carries name/id/input), `test_save_and_load_tool_call_then_result_not_orphaned` (save `[User, Assistant(ToolCall call-xyz), Tool(call-xyz)]`; after load the restored tool result's id still matches the preceding restored tool-call id).

### [MEDIUM] `file_glob` pattern escaped the only declared read permission — RESOLVED
- **Where:** `crates/drift-tools/src/tools/file_ops.rs` (`FileGlobTool::required_permissions`)
- **Problem:** `required_permissions` declared only `FsRead(working_dir)` (default `"."`), but `execute` globs `working_dir.join(pattern)`. Because `Path::join` discards the base for an absolute pattern (and `..` segments escape it), a call like `pattern="/etc/passwd"` or `pattern="../../etc/*"` reads files entirely outside the declared `working_dir` — the permission that any configured `PermissionSet` checks never names the path actually traversed, so a sub-path or parent deny could be bypassed. (Unlike the recursive-walk finding above, this is a plain declared-vs-operated-path mismatch, fixable without any contract change.)
- **Fix landed:** `required_permissions` now declares `FsRead(normalize_path_lexically(working_dir.join(pattern)))` — the same join `execute` performs, lexically normalized to match how every other fs tool declares its permission. An absolute or `..`-bearing pattern now declares the real escaped target (`/etc/passwd`, `/etc/*`), so the policy check is applied to the path that is actually globbed.
- **Tests:** `test_file_glob_required_permission_reflects_resolved_target` (relative pattern stays under `working_dir`; absolute pattern declares the escaped absolute path; `..` traversal collapses to the real target).

### [HIGH] Deeply nested script source overflowed the parser stack (uncatchable host abort) — RESOLVED
- **Where:** `crates/drift-script/src/parser.rs` (`ScriptParser::parse`, new `check_nesting_depth` + `MAX_NESTING_DEPTH`)
- **Problem:** `parse()` handed source straight to oxc 0.26's recursive-descent parser, then lowered the AST with its own recursive `lower_expression`. Neither had a nesting-depth bound. A script with deeply nested grouping tokens — `((((…))))`, `[[[[…]]]]`, or nested object literals — overflowed the thread stack and `abort()`ed the whole host process (SIGABRT). A Rust stack overflow is *uncatchable*: it is not a `RuntimeError`/`ParseError` the embedder can recover from, and it triggers at parse time, before any PermissionSet/security check. Empirically (verified with a throwaway probe) oxc alone aborts an 8 MB stack between ~1000 and ~2000 nesting levels — a few-KB hostile or LLM-generated file — and proportionally lower on the 2 MB stacks used by spawned threads. (The existing `MAX_CALL_DEPTH` guard only bounds *runtime* function-call recursion, not parse-time AST depth. Flat constructs like `1+1+1+…` are parsed iteratively and were confirmed safe even at depth 50000.)
- **Fix landed:** A linear `check_nesting_depth` scan runs *before* oxc and rejects source whose grouping-token (`(`/`[`/`{`) nesting exceeds `MAX_NESTING_DEPTH` (128, mirroring serde_json's default recursion limit) with a catchable `ParseError::SyntaxError`. The scan skips string, template, and comment content so brackets inside literals never inflate the count (no false rejection of legitimate code); it operates on bytes, which is correct because all structural tokens are ASCII and UTF-8 lead/continuation bytes never collide with ASCII. The 128 cap sits far above any realistic program yet well below the overflow threshold for both oxc's parse and the subsequent lowering on every stack size.
- **Tests:** `test_deeply_nested_input_returns_error_not_abort` (5000 parens → catchable `SyntaxError` containing "nesting depth"), `test_deeply_nested_array_literal_returns_error`, `test_modestly_nested_input_still_parses` (50 deep → OK), `test_brackets_inside_string_literal_do_not_trip_guard` (5000 `(` inside a string literal → OK).

### [MEDIUM] Anthropic-compatible client sent empty-content assistant messages on every tool-call turn (HTTP 400 / lost context) — RESOLVED
- **Where:** `crates/drift-provider/src/anthropic_compat.rs` (`build_request`, new `render_assistant_content` / `format_tool_call`)
- **Problem:** `build_request`'s assistant arm mapped any non-`Text` content to `String::new()` (`_ => String::new()`). The conversation tool loop re-emits a prior assistant turn as a `LanguageModelResponseContentType::ToolCall` (and/or `ReasonedResponse`) message per tool call, so on the second request every tool-call turn was serialized with `content: ""`. The Anthropic-compatible Messages API rejects messages with empty `content` (HTTP 400), breaking the tool-use loop for this advertised provider (MiniMax, etc.) on the second round-trip; even where tolerated, the empty turn erased the model's own record of the tool call, leaving it to interpret the following flattened "Tool result for …" user message with no context.
- **Fix landed:** New `render_assistant_content` serializes every content variant to text — `Text` verbatim, `ToolCall`/`ReasonedResponse` rendered via `format_tool_call` (`[Tool call: <name> with input <json>]`), `Reasoning` as its content — so a tool-call/reasoning turn is never empty and the model keeps a record of the calls it issued (consistent with the provider's existing relaxed flattening of tool *results* into user text). `build_request` now skips pushing any assistant message that still renders empty (e.g. an empty `Text` or `NotSupported`), so an empty-content message can never be sent.
- **Tests:** `test_build_request_tool_call_assistant_is_not_empty` (a `ToolCall` assistant message yields a non-empty assistant turn containing the tool name), `test_render_assistant_content_variants` (Text/empty-Text/ToolCall rendering).

## Resolved (iteration 10 — found by fresh audit, fixed same iteration)

### [HIGH] ACP server dropped `tool_use` blocks from history (strict-provider HTTP 400 + lost reasoning) — RESOLVED
- **Where:** `crates/drift/src/acp_server.rs` (`run_tool_calling_loop`, `execute_step`, new `create_assistant_tool_call_messages` helper)
- **Problem:** Both tool-calling loops persisted the assistant turn with `Message::Assistant(response.text.clone().into())`. `String::into::<Message>()` produces *only* a `Text` content block — it silently drops the `tool_use` blocks the model actually emitted. The subsequent `tool_result` messages were then appended with no matching `tool_use` in history. Against a strict provider (Anthropic/OpenAI) this is an orphaned `tool_result` → HTTP 400 on the next request, breaking every multi-turn tool conversation the ACP server drives. (The local/mock path tolerated it, hiding the bug.)
- **Fix landed:** New `create_assistant_tool_call_messages(text, tool_calls)` emits an optional `Text` assistant message (only when text is non-empty) followed by one `Message::Assistant(ToolCall(ToolCallInfo))` per tool call, threading each call's `id` and `name` through `ToolCallInfo`. Both loop sites now persist via this helper before appending the `tool_result` messages, so every `tool_result` has a matching `tool_use` with the same id.
- **Tests:** `test_assistant_tool_call_messages_preserve_id_and_name` (asserts `tool_call.tool.id == "call-abc"`, `.name == "get_weather"`), `test_assistant_tool_call_messages_skip_empty_text` (empty text → single tool-call message).

### [MEDIUM] `os.sleep` aborted the host on NaN / overflow (uncatchable panic) — RESOLVED
- **Where:** `crates/drift-script-stdlib/src/os.rs` (`native_os_sleep`)
- **Problem:** The guard was `if ms < 0.0 { error }` followed by `Duration::from_secs_f64(ms / 1000.0)`. `from_secs_f64` *panics* on NaN, negative, or overflowing input, and `NaN < 0.0` is `false` — so `os.sleep(0/0)` slipped past the guard straight into a panic that aborts the whole process (uncatchable from script). `os.sleep(1e308)` overflowed `Duration` the same way. A hostile or accidental script could kill the host.
- **Fix landed:** Replaced both the guard and constructor with the fallible `Duration::try_from_secs_f64(ms / 1000.0)`, which returns `Err` for NaN, negative, and overflow alike; the `Err` arm surfaces a catchable `error_object`. Comment explains why the old `< 0.0` check was insufficient.
- **Tests:** `test_os_sleep_nan_returns_error_not_panic` (`f64::NAN`), `test_os_sleep_overflow_returns_error_not_panic` (`f64::MAX`), plus existing negative/no-arg/wrong-type cases.

### [MEDIUM] SSE parser returned `None` on a keepalive/incomplete block, stalling the stream — RESOLVED
- **Where:** `crates/drift-provider/src/anthropic_compat.rs` (`parse_next_sse_event`)
- **Problem:** `parse_next_sse_event` found the next `\n\n`-delimited block and, if that block had no complete `event:`/`data:` pair (e.g. a `: ping` keepalive comment, or a partial block), `return None`. The caller drives it with `while let Some(ev) = parse_next_sse_event(...)`, so a single keepalive block in the buffer terminated the loop early and dropped every real event that followed it — truncating streamed responses.
- **Fix landed:** Rewrote it as a `loop` that drains each consumed block and *continues* scanning when a drained block yields no complete event/data pair, returning `None` only when no further complete `\n\n` block remains (`sep?`). Keepalive/comment blocks are now skipped over to reach the next real event.
- **Test:** `test_parse_next_sse_event_skips_keepalive_block_before_real_event` (a `: ping\n\n` block preceding a real event still yields the real event).

### [MEDIUM] Conversation `compact` could orphan a `tool` result from its `tool_use` (strict-provider HTTP 400) — RESOLVED
- **Where:** `crates/drift-script-ai/src/conversation.rs` (`compact`)
- **Problem:** Compaction decided keep/drop per-message. An assistant-with-tool_calls message and its following `tool`-role results form an indivisible group for strict providers, but the recency window could keep a `tool` result while compacting away the assistant `tool_use` that introduced it (or vice-versa), producing an orphaned `tool_result` → HTTP 400 on the next request.
- **Fix landed:** Rewrote the partition to be group-atomic. A `group_of` map assigns each message to its leader (an assistant-with-tool_calls leads the consecutive `tool` messages after it); a group is kept if *any* member is base-kept (system-keep or within the recency window), and the whole group is dropped together otherwise. Tool results can no longer be separated from their originating tool call.
- **Test:** `test_conversation_compact_does_not_orphan_tool_result_from_tool_call` — after `compact(2, true)` every surviving `tool` message has a preceding surviving assistant with a matching tool_call id.

## Resolved (iteration 9 — found by fresh audit, fixed same iteration)

### [HIGH] VM `SetIndex` could force a multi-gigabyte allocation (OOM abort) — RESOLVED
- **Where:** `crates/drift-script/src/vm.rs` (`OpCode::SetIndex`), `crates/drift-script/src/interpreter.rs` (`MAX_ARRAY_LENGTH`, new `valid_array_index`)
- **Problem:** The iteration-8 OOM fix hardened the tree-walker's `assign_into`, but the bytecode VM's `SetIndex` opcode had the same flaw: it grew the array with a `while arr.len() <= idx { push(Undefined) }` loop using the raw `n as usize` index. `a[1_000_000_000] = 1` on the experimental VM path (`Interpreter::evaluate_vm`) forced a billion-element `Vec`, OOM-aborting the host. The interpreter and VM had divergent index-validation, so the same hostile script was safe on one engine and fatal on the other.
- **Fix landed:** Extracted a shared `valid_array_index(n: f64) -> Option<usize>` helper in `interpreter.rs` (`pub(crate)`) that rejects non-finite, negative, fractional, and `>= MAX_ARRAY_LENGTH` indices. Both `SetIndex` (write) and `GetIndex` (read) in the VM now route through it; `SetIndex` returns a catchable `RuntimeError::Range` before the grow loop. The tree-walker read path was switched to the same helper so both engines agree.
- **Tests:** `vm::tests::test_vm_set_index_huge_index_rejected`, `test_vm_set_index_negative_rejected`.

### [MEDIUM] Negative / fractional array index aliased a valid element (silent data corruption) — RESOLVED
- **Where:** `crates/drift-script/src/interpreter.rs` (`Expr::Index` read, `assign_into`), `crates/drift-script/src/vm.rs` (`GetIndex`, `SetIndex`)
- **Problem:** Both engines indexed with `n as usize`, which in Rust *saturates* a negative float to `0` and *truncates* a fractional one. So `a[-1]` aliased element `0`, `a[1.9]` aliased element `1`, and `a[-1] = x` silently overwrote the first element instead of erroring. A script doing bounds math (`a[i - 1]` with `i == 0`) corrupted data with no diagnostic.
- **Fix landed:** The shared `valid_array_index` helper requires `n.is_finite() && n >= 0.0 && n.fract() == 0.0`. Read paths return `Undefined` for an invalid index (JS semantics); write paths return a catchable `RuntimeError::Range("invalid array index …")`.
- **Tests:** `test_array_negative_index_read_is_undefined`, `test_array_fractional_index_read_is_undefined`, `test_array_negative_index_assignment_rejected` (interpreter); `test_vm_array_negative_index_read_is_undefined`, `test_vm_array_fractional_index_read_is_undefined`, `test_vm_set_index_negative_rejected` (VM).

### [MEDIUM] Tool-result history dropped the originating call id/name (strict-provider HTTP 400) — RESOLVED
- **Where:** `crates/drift-script-ai/src/conversation.rs` (`send`, `send_with_history`, new `append_tool` helper)
- **Problem:** When the conversation loop fed a tool result back into history it used `append("tool", …)`, which leaves `tool_call_id`/`tool_name` as `None`. `build_history_messages` then emitted a `Message::Tool` with an empty `id` and `"unknown"` name. Strict providers (Anthropic, OpenAI) require every `tool_use`/`tool_call` block's id to be echoed by a tool result carrying the *same* id; an empty/unmatched id is an HTTP 400. So any real multi-turn tool conversation against a strict provider failed on the second request — exactly the agent flows the crate exists to support. (MockProvider doesn't validate ids, so the existing tests passed.)
- **Fix landed:** New `append_tool(tool_call_id, tool_name, content)` helper pushes a `ConversationMessage::with_tool(...)`, preserving both fields. All four feedback sites (the uncalled-tool and executed-results branches in both `send` and `send_with_history`) now use it, threading `tool_call.id`/`result.id` and the tool name through to history so `build_history_messages` re-emits a correctly-matched `Message::Tool`.
- **Test:** `test_conversation_tool_result_preserves_id_and_name` — asserts the persisted `tool`-role message carries `tool_call_id == "call-xyz"` and `tool_name == "get_weather"`.

### [MEDIUM] `RetryConfig` / `RateLimiter` advertised but never compiled (dead modules) — RESOLVED
- **Where:** `crates/drift-provider/src/lib.rs`, `crates/drift-provider/src/retry.rs`, `crates/drift-provider/src/rate_limiter.rs`
- **Problem:** `FEATURES.md` advertised `RetryConfig` (exponential backoff) and `RateLimiter` as provider robustness utilities, and `retry.rs`/`rate_limiter.rs` existed with their own test suites — but neither module was declared in `lib.rs`. They were never compiled, never exported, and their 14 tests + the doctest never ran, so the advertised feature was vaporware and any latent breakage was invisible. While wiring them in, `RetryConfig::calculate_delay` was found to compute `base_delay_ms * 2u64.pow(attempt)` — an overflow that panics in debug / wraps in release for a large `attempt`.
- **Fix landed:** `lib.rs` now declares `pub mod rate_limiter; pub mod retry;` and re-exports `with_retry`, `RetryConfig`, `RateLimiter`, `RateLimitError`. `calculate_delay` was hardened to `base_delay_ms.saturating_mul(2u64.saturating_pow(attempt))` (result is clamped to `max_delay_ms` anyway, so saturation is behaviorally identical and overflow-safe).
- **Tests:** the previously-orphaned suites now compile and run (retry: 7 tests incl. `test_calculate_delay_exponential_backoff`/`_max_cap`; rate_limiter: 7 tests + doctest). `drift-provider` test count rose accordingly (now 64 lib + doctests).

### [MEDIUM] Empty array literal `[]` evaluated to `undefined` on the VM — RESOLVED
- **Where:** `crates/drift-script/src/compiler.rs` (`Expr::Array` lowering)
- **Problem:** The array-literal compiler only emitted `NewArray` when `pending > 0` or a spread base existed. For a wholly empty literal `[]`, *no* opcode was emitted, so the expression left nothing on the stack — `const a = []; a` evaluated to `undefined` on the bytecode VM (`evaluate_vm`), and any subsequent `a[i] = …` then matched the non-array arm and silently no-op'd. Found while writing the iteration-9 VM index tests (an empty-array fixture never reached `SetIndex`).
- **Fix landed:** When the literal has no elements and no spread base, the compiler now emits `NewArray, 0`, pushing an empty array so the expression has a value.
- **Note:** The VM (`Interpreter::evaluate_vm`) remains an opt-in, incomplete Phase-5a path (see the LOW gate below); its index/member *assignment write-back* is still a documented completeness gap, not Medium+ because the default tree-walker is the production engine.

## Resolved (iteration 8 — found by fresh audit, fixed same iteration)

### [HIGH] Conversation tool loop exited before feeding tool results back (aisdk `is_finished` always set) — RESOLVED
- **Where:** `crates/drift-script-ai/src/conversation.rs` (`send`, `send_with_history`)
- **Problem:** Both loops broke on `if response.tool_calls.is_empty() || response.is_finished`. On the aisdk path the request is built with `.stop_when(|_| true)`, so aisdk's `generate_text()` *always* sets `stop_reason = Some(StopReason::Hook)` after the first step — making `is_finished` unconditionally `true`. The loop therefore broke immediately after the first response *even when it carried tool calls/results*, so the tool-result feedback block (which appends the real `tool`-role output to history and re-queries the model) never ran. Net effect: any tool-using turn stopped after one round; the model never got a chance to reason over tool output and produce a final answer. This is the loop-control sibling of the iteration-6 fix (which corrected *what* gets fed back) — the break condition canceled that fix on the aisdk path.
- **Fix landed:** The break condition is now `if response.tool_calls.is_empty()` in both methods, with a comment explaining the aisdk Hook/`is_finished` behavior. Termination is now driven by the model no longer requesting tools (the correct signal), not by an `is_finished` flag the aisdk path forces on. The tool-result feedback block runs whenever tool calls are present.
- **Test:** `test_conversation_continues_when_aisdk_reports_finished_with_tool_calls` — a mock response with `tool_calls`/`tool_results` and `is_finished: true` followed by a final empty response; asserts the loop continues, feeds `72F and sunny` into history, and returns the final synthesized answer.

### [HIGH] Array index assignment could force a multi-gigabyte allocation (OOM abort) — RESOLVED
- **Where:** `crates/drift-script/src/interpreter.rs` (`assign_into`, `MAX_ARRAY_LENGTH`)
- **Problem:** The nested-assignment `assign_into` path (added in iteration 7) grew arrays to a written index by filling with `Undefined`. A script like `const a = []; a[1_000_000_000] = 1` forced a billion-element `Vec` allocation, OOM-aborting the host process — an uncatchable crash reachable from ordinary (or hostile LLM-generated) script. This was a regression introduced by the iteration-7 nested-assignment work.
- **Fix landed:** `assign_into` now rejects any index `>= MAX_ARRAY_LENGTH` (10_000_000) with a catchable `RuntimeError::Range` before resizing. Real scripts build arrays incrementally and stay far below the cap.
- **Tests:** `test_array_index_assignment_rejects_huge_index`, `test_array_index_assignment_allows_modest_growth`.

### [MEDIUM] Unbounded recursion exhausted the native stack and SIGSEGV-ed the process — RESOLVED
- **Where:** `crates/drift-script/src/interpreter.rs` (`call_function`, `MAX_CALL_DEPTH`, depth propagation through nested-scope interpreters), `crates/drift/src/main.rs` (runtime worker stack)
- **Problem:** Each Drift function call recurses through the async tree-walking interpreter on the native stack. `function f() { return f(); } f();` recursed without bound and crashed the host with a stack-overflow SIGSEGV/abort — uncatchable, and trivially reachable from LLM-generated script. Measurement showed ~125 KB of native stack per Drift call frame (large tree-walking async state machines), so a default 2 MB worker thread overflows after only ~15 levels.
- **Fix landed:** Added a `MAX_CALL_DEPTH` guard (`call_depth` threaded through every function call and nested-scope child interpreter); exceeding it now yields a catchable `RuntimeError::Range` instead of crashing. Because per-frame cost is high, the limit (48 frames ≈ 6 MB) is sized for the stacks the `drift` binary actually runs on: `drift run` executes on the 8 MB main thread, and the binary's tokio runtime now sets `thread_stack_size(16 MB)` so ACP/spawned work also has headroom — the guard fires before the native ceiling in both cases.
- **Tests:** `test_unbounded_recursion_yields_range_error_not_crash` and `test_bounded_recursion_still_works` (`sum(40)` == 820), both run on a dedicated 16 MB-stack thread so the guard's behavior is observable without the test harness's small default stack.
- **Residual (documented, Low):** Per-frame native cost (~125 KB) is high, so the recursion ceiling is modest (48) and depends on stack size. Embedders running the interpreter on small (e.g. 2 MB) worker threads must enlarge the stack for deep recursion. A future optimization (splitting the large `eval_*_inner` async fns so their poll frames shrink) would raise the achievable depth; not Medium+ because runaway recursion is now a catchable error rather than a crash.

### [MEDIUM] LSP `get_member_access_parent` panicked on multi-byte delimiters — RESOLVED
- **Where:** `crates/drift-lsp/src/server.rs` (`get_member_access_parent`, new `trailing_ident_start`)
- **Problem:** After the iteration-7 UTF-16 fixes, `get_member_access_parent` still computed an identifier start with `rfind(...).map(|i| i + 1)` over the byte string. When the preceding delimiter was a multi-byte character, `i + 1` landed inside that code point, and the subsequent slice panicked — crashing completion/hover on member access following non-ASCII text.
- **Fix landed:** New char-boundary-safe `trailing_ident_start(s)` helper replaces the `rfind`-based offset in both branches, returning a byte index that always sits on a code-point boundary.
- **Tests:** `test_trailing_ident_start_multibyte_delimiter`, `test_get_member_access_parent_multibyte_no_panic`.

## Resolved (iteration 7 — found by fresh audit, fixed same iteration)

### [MEDIUM] Nested member/index assignment wrote to the wrong object (silent data corruption) — RESOLVED
- **Where:** `crates/drift-script/src/parser.rs` (`lower_assignment_target`), `crates/drift-script/src/interpreter.rs` (`Expr::Assign` arm, new `PathSeg`/`assign_into`/`apply_compound_op`), `crates/drift-script/src/environment.rs` (`update_in_place`, `Binding::set_value_in_place`)
- **Problem:** Two compounding bugs broke every member/index assignment beyond depth-1. (1) The parser's `lower_assignment_target` called oxc's `target.get_identifier()` first, which returns the *property* name for a static member target — so `a.b.c = 5` lowered to `Ident("c")`, writing to a phantom variable `c` (and erroring `cannot assign to c`). The reorder to check `get_expression()` failed because that accessor returns `None` for member targets in oxc 0.26; the member-expression variants live directly on `AssignmentTarget` and must be reached via `as_member_expression()`. (2) The interpreter's old Assign arm did not walk the access path, so even single-level member writes could clobber the root or siblings. Net effect: any script mutating nested object/array state produced wrong values or runtime errors — unacceptable for an interpreter.
- **Fix landed:** Parser now lowers member/index targets via `target.as_member_expression()` → `lower_member_expression`, producing a proper `Expr::Member`/`Expr::Index` chain. Interpreter collects a leaf-first `Vec<PathSeg>` (Key for members, evaluated Index for computed access), reverses it, fetches the root binding, and recurses with `assign_into` to mutate the innermost container (objects keyed by string, arrays by numeric index with string-parse fallback, growing with `Undefined`). Compound ops (`+=` etc.) route through `apply_compound_op` at the leaf. Because JS permits mutating a `const` binding's *contents* (`const a = {}; a.b = 1`), the modified root is written back via the new `Environment::update_in_place`, which bypasses the const guard — while plain `Ident` rebinding still honors it via `set`.
- **Tests:** `test_nested_member_assignment`, `test_nested_member_assignment_preserves_siblings`, `test_nested_array_index_assignment`, `test_nested_compound_assignment`.

### [HIGH] `truncate` panicked on multi-byte UTF-8 in trace output — RESOLVED
- **Where:** `crates/drift-script/src/interpreter.rs` (`truncate`)
- **Problem:** The trace-display helper sliced `&s[..max]` at a fixed byte offset. When the cut landed inside a multi-byte UTF-8 sequence (any non-ASCII string value or expression in a traced script), Rust's string slicing panicked, taking down the interpreter mid-evaluation whenever tracing was enabled. Reachable from ordinary user data (any emoji/CJK/accented content).
- **Fix landed:** `truncate` now walks backward from `max` to the nearest `char_boundary` before slicing, so it never splits a code point; ASCII fast-path (`s.len() <= max`) is unchanged.
- **Test:** `test_truncate_handles_non_ascii`.

### [MEDIUM] LSP handlers panicked on non-ASCII lines (UTF-16 offset used as byte index) — RESOLVED
- **Where:** `crates/drift-lsp/src/server.rs` (`get_identifier_at_position`, `get_text_before_cursor`, `position_to_byte_offset`)
- **Problem:** LSP `Position.character` is a UTF-16 code-unit offset (per the LSP spec's default `PositionEncodingKind`), but all three helpers used it directly as a UTF-8 byte index. On any line containing non-ASCII text — a single BMP CJK char (`"中x"`, 3 bytes / 1 UTF-16 unit) is enough — the derived offset lands inside a multi-byte sequence, so `line[..col]` (completion/member-access) and `line[start..end]` (identifier extraction for hover/goto) sliced at a non-char-boundary and **panicked**, crashing the request handler. `position_to_byte_offset` (goto-definition) produced a wrong, possibly mid-codepoint offset fed into further slicing. Trivially reachable by any CJK/emoji user hovering or completing on a line with such content.
- **Fix landed:** New `utf16_offset_to_byte(line, utf16_col)` helper walks `char_indices()` accumulating `len_utf16()` and returns a byte offset that is always on a char boundary (clamped to `line.len()` past the end). All three sites route through it. `get_identifier_at_position` was additionally rewritten to walk outward by whole code points (`len_utf8()`) so `start`/`end` never split a char.
- **Tests:** `test_utf16_offset_to_byte_ascii`, `test_utf16_offset_to_byte_lands_on_char_boundary`, `test_utf16_offset_to_byte_astral_plane`, `test_get_text_before_cursor_non_ascii_no_panic`, `test_position_to_byte_offset_non_ascii`.
- **Residual (documented, Low):** The conversion assumes UTF-16 client encoding (the LSP default). If a client negotiates `utf-8`/`utf-32` `positionEncoding`, offsets would be off; the server does not yet advertise/honor `positionEncoding` capability. Not Medium+ because UTF-16 is the spec default every mainstream client uses.

## Resolved (iteration 6 — found by fresh audit, fixed same iteration)

### [MEDIUM] Conversation tool loop never fed real tool output back to the LLM — RESOLVED
- **Where:** `crates/drift-script-ai/src/conversation.rs` (`send` / `send_with_history`), `crates/drift-provider/src/lib.rs` (`GenerateResponse`, `extract_tool_calls_from_response`)
- **Problem:** The aisdk path (`generate_text_with_tools`) builds the request with `.stop_when(|_| true)`, so aisdk's `generate_text()` loop runs exactly one step: it makes one LLM call, **executes every requested tool** via `handle_tool_call` (the real `with_tool` closures), captures the real output into `GenerateTextResponse` (reachable via `.tool_results()`), then stops. But `extract_tool_calls_from_response` discarded `tool_results()` entirely, and the conversation loop appended a placeholder `"Tool {name} called with arguments: {args}"` string as the `tool`-role message on each iteration. Net effect: tools ran (side effects happened), but the model never saw their **output** on subsequent turns — it only saw its own call arguments echoed back. Any multi-step agent flow that reasons over tool output (read a file → act on its contents) was blind, defeating the advertised tool-calling loop.
- **Fix landed:** `GenerateResponse` gained a `tool_results: Vec<ToolResult>` field; `extract_tool_calls_from_response` now populates it from aisdk's `response.tool_results()` (mapping `Err` output → `is_error: true`). The conversation loop now feeds the real result content back as the `tool` message: when the provider already executed tools (`tool_results` non-empty, the aisdk path) it uses those results; when the provider returned calls but executed nothing (`tool_results` empty, the raw Anthropic-compatible path) it executes each call against the conversation's `ToolRegistry` via `execute_checked` (so permission policy still applies) and feeds the real output. The two branches are mutually exclusive on `tool_results.is_empty()`, so the aisdk path is never double-executed. A registry-less conversation falls back to the prior placeholder echo (backward compatible; `MockProvider` with no registry is unchanged).
- **Tests:** `test_conversation_feeds_real_tool_results_into_history` (aisdk-style results reach history, placeholder does not), `test_conversation_error_tool_result_marked_in_history` (error results flagged), and `test_conversation_with_registry_resolves_tools` strengthened to assert the registry-execution fallback feeds executed output (`72F`/`sunny`) rather than the placeholder. The first two populate `tool_results` explicitly so they do not rely on Mock masking.
- **Also fixes (same change):** the raw `AnthropicCompatible` client previously returned `tool_calls` without executing them and the loop only echoed a placeholder, so that provider could never complete a tool round-trip. The registry-execution fallback above closes that gap too.

## Low / accepted (not blocking)

### [LOW] Memory dedup keys on a 64-bit hash, not content
- **Where:** `crates/drift-core/src/memory.rs` (`MemoryEntry::content_hash`, `MemoryManager::append` / `seen_hashes: HashSet<u64>`)
- **Observation:** Deduplication compares `DefaultHasher` (SipHash) `u64` digests rather than the content itself, so a hash collision would silently drop a distinct memory entry.
- **Why Low (not fixed):** A 64-bit SipHash collision is ~1-in-2^64 and not adversarially reachable for ordinary user memory notes; the entries are short free text written by the agent/user, not attacker-chosen. Cost of the data-loss path is negligible. Recorded for awareness; left as-is to avoid an O(1)→O(n) dedup change with no practical benefit. If memory ever ingests untrusted bulk content, switch `seen_hashes` to `HashSet<String>` (content) or add a content-equality tiebreak.

## Resolved (iteration 5 — found by fresh audit, fixed same iteration)

### [MEDIUM] Permission enforcement denied tools when no PermissionSet configured (backward-compat break) — RESOLVED
- **Where:** `crates/drift-tools/src/lib.rs` (`check_tool_permissions`)
- **Problem:** When `self.permissions` was `None` and a tool declared any `required_permissions`, the check returned `PermissionError::Denied("No permissions configured")`. This contradicted FEATURES.md ("absent → allow-all (backward compatible)") and the project's opt-in security model: any consumer embedding `ToolRegistry` without explicitly configuring a policy would have every permissioned built-in tool silently denied. (The `drift` binary was unaffected because `build_tool_registry` always installs `["*"]`, but library consumers and `drift-script-ai`'s registries were exposed.)
- **Fix landed:** When no `PermissionSet` is configured the check now returns `Ok(())` (permissive default); enforcement applies only once a policy is explicitly set. This restores the documented, opt-in, backward-compatible behavior without weakening any explicitly-configured deny/allow policy.
- **Test:** `test_tool_with_permissions_no_configured_permissions_allows` (was `..._fails`, which asserted the old broken behavior).

### Rejected (iteration 5)
- **[candidate] drift-lsp uses `std::sync::RwLock` in async fns** — Rejected. The handlers (`did_open`/`did_change`/`did_close`/`completion`/`hover`/`goto_definition` in `crates/drift-lsp/src/server.rs`) drop every lock guard before any `.await`, so no guard is held across a suspension point and tokio's executor is never blocked. Lock-poisoning-on-panic is a generic property of all `std` locks, not a concrete defect here. No behavioral bug; not Medium+.

## Resolved (iteration 4 — found by fresh audit, fixed same iteration)

Verified in source, fixed, and covered by tests. Suite green (`cargo test --workspace`).

### [HIGH] `script_exec` bypassed all permission enforcement — RESOLVED
- **Where:** `crates/drift-tools/src/tools/script.rs`
- **Problem:** `ScriptExecTool` declared no `required_permissions()`, so `check_tool_permissions` returned `Ok` immediately and the tool then ran arbitrary Drift Script with the full stdlib (fs/shell/http). An LLM denied `shell:exec`/`fs:write` could do the same work via `script_exec`, defeating any configured deny/allow policy.
- **Fix landed:** `ScriptExecTool::required_permissions()` now returns `Permission::ShellExec("drift_script_exec")` — script execution is treated as at least as privileged as shell execution, so it is gated by the same policy (deny `shell:exec:*` or an allow-list that omits it now blocks `script_exec`). Default allow-all (`*`) keeps it working (backward compatible).
- **Test:** `test_script_exec_requires_shell_permission`.

### [HIGH] SSRF block bypassable via HTTP redirects — RESOLVED
- **Where:** `crates/drift-tools/src/tools/web.rs`
- **Problem:** `enforce_no_private_address` validated only the *initial* URL; `http_agent()` followed redirects by default, so a public URL returning `302 → http://169.254.169.254/` (or any RFC1918 host) reached the internal target unchecked.
- **Fix landed:** `http_agent(block_private)` sets `.redirects(0)` when `block_private_network` is enabled, so redirects are no longer auto-followed to unvalidated hosts (a 3xx surfaces as a response instead). Both `web_fetch` and `web_download` pass `self.block_private_network`.
- **Test:** `test_http_agent_builds_in_both_modes` (ureq's `Agent` does not expose its redirect policy for assertion, so the test exercises both construction branches; the SSRF allow/deny behavior is covered by `test_web_fetch_blocks_private_when_enabled`).
- **Residual (documented, Low):** DNS-rebinding TOCTOU between the validation lookup and ureq's own lookup is not fully closed (ureq exposes no resolver hook); requires attacker-controlled DNS flipping public→private within milliseconds.

### [HIGH] Anthropic-compatible SSE stream dropped events and terminated early — RESOLVED
- **Where:** `crates/drift-provider/src/anthropic_compat.rs`
- **Problem:** The `scan` combinator returned only `results.remove(0)`, silently discarding every additional SSE event parsed from the same byte chunk (lost tokens), and returned `None` for any chunk that yielded zero events (e.g. a keep-alive/ping or an event split across chunk boundaries) — which **terminated the entire stream** prematurely.
- **Fix landed:** `scan` now always returns `Some(Vec<Result<..>>)` (never `None` until the source ends) and the stream is `flat_map`-flattened, so all events in a chunk are emitted and empty chunks no longer end the stream.
- **Test:** `test_sse_scan_emits_all_events_and_survives_empty_chunks`.

### [MEDIUM] Permission path patterns bypassable via `..` traversal — RESOLVED
- **Where:** `crates/drift-tools/src/lib.rs` (`fs_read_perm`/`fs_write_perm`)
- **Problem:** File tools wrapped the raw input path into `FsRead`/`FsWrite`, and pattern matching is naive string-prefix, so `allow: ["fs:read:/safe/*"]` also permitted `/safe/../etc/passwd`.
- **Fix landed:** Both helpers lexically normalize the path via a new `normalize_path_lexically` helper that walks `std::path::Component`s and collapses `.` (dropped) and `..` (pops the previous component) without touching the filesystem, before building the permission, so traversal escapes no longer match a confined prefix.
- **Tests:** `test_fs_perm_normalizes_traversal`, `test_fs_perm_normalizes_dot_segments`.

### [MEDIUM] `AcpSession` workflow step leaked sub-sessions — RESOLVED
- **Where:** `crates/drift/src/acp_server.rs` (`execute_acp_session`)
- **Problem:** Each `AcpSession` step created a `sub-<uuid>` session via `create_session_with_id` but never removed it, so sub-sessions accumulated in the manager's in-memory map across repeated steps.
- **Fix landed:** The step now deletes the sub-session (`session_manager.delete_session`) on every exit path (success, provider error, timeout, message-retrieval failure).
- **Test:** `test_execute_acp_session_cleans_up_sub_session`.

### [MEDIUM] `StepType::Script` workflow dispatch had no behavioral test — RESOLVED
- **Where:** `crates/drift/src/acp_server.rs` (`execute_script`)
- **Fix landed:** Added a behavioral test that runs a `Script` step end-to-end through `execute_step` and asserts the script executed and produced the expected step output.
- **Test:** `test_execute_script_step_runs_inline_script`.

### [LOW] FEATURES.md inaccuracies corrected — RESOLVED
- Header/total test counts refreshed (1,256 total; per-crate 50/198/46/329).
- `spread/rest patterns` clarified: spread is supported in array/object **literals**; rest/spread **function params** are not supported by the parser.
- Removed the unimplemented `Conversation.memory()` method from the conversation API list (actual methods: `send/append/messages/history/clear/markCompactable/markUncompactable/compact/contextUsage/setContextLimit/clearFileReadCache/fileReadCacheStats/read`).
- `memory.user()` method names corrected to the actual `add/list/get/update/delete`.
- Script signature marker corrected to `// drift-sig:` (was `// @sig:`).
- The 4 unstable ACP methods are described as not-yet-implemented (planned) rather than feature-gated, matching the code (no `cfg(feature)` gates exist).
- LSP global-bindings count comment corrected (16 globals, not 18; total 37 completion items is unchanged and tested).

---

## Resolved (iteration 1 fixes, verified iteration 2)

All fixes below compile clean (`cargo build --workspace`) and the full suite is green
(`cargo test --workspace` — 1,239 passed, 0 failed, 1 ignored).

### [HIGH] Private signing key written without restrictive permissions — RESOLVED
- **Where:** `crates/drift-script-signing/src/keygen.rs` (`generate_keypair`, `generate_keypair_at`)
- **Fix landed:** Added `set_private_key_permissions()` helper that sets `0o600` via `fs::set_permissions` under `#[cfg(unix)]` (no-op elsewhere); called after both private-key writes.
- **Test:** `test_generated_private_key_has_restrictive_permissions` asserts `mode & 0o777 == 0o600`.

### [MEDIUM] `shell_exec` has no timeout — RESOLVED
- **Where:** `crates/drift-tools/src/tools/shell.rs`
- **Fix landed:** Child spawned with piped stdout/stderr drained on dedicated threads (no pipe-buffer deadlock); wall-clock timeout (default 120s, overridable via `timeout_secs`) polled via `try_wait`. On expiry, `kill_child()` signals the whole process group (`#[cfg(unix)]`, `kill -KILL -<pgid>`, child placed in its own group via `process_group(0)`) and a timeout error is returned.
- **Tests:** `test_shell_exec_times_out`, `test_shell_exec_completes_within_timeout`.

### [MEDIUM] `web_fetch` / `web_download` have no timeout or size limit — RESOLVED
- **Where:** `crates/drift-tools/src/tools/web.rs`
- **Fix landed:** Shared `http_agent()` builds a ureq `Agent` with 30s connect + 30s read timeouts. Bodies are read through `.take(MAX_BODY_BYTES + 1)` (100 MiB cap); fetch buffers and errors if exceeded, download streams to file and removes the partial file + errors if exceeded.

### [MEDIUM] Non-atomic persistence writes can corrupt session state on crash — RESOLVED
- **Where:** `crates/drift-core/src/persistence.rs` — `write_metadata`, `save_messages`
- **Fix landed:** New `atomic_write()` helper writes to a sibling `*.tmp`, `sync_all()`, then `fs::rename` over the target (atomic on same FS); cleans up the temp file on rename failure.
- **Tests:** `test_atomic_write_overwrites_and_leaves_no_tmp`, `test_write_metadata_is_atomic_and_reloads`.

### [MEDIUM] `file_read_cache` can serve stale content — RESOLVED
- **Where:** `crates/drift-script-ai/src/file_read_cache.rs`, call sites in `conversation.rs`
- **Fix landed:** Validity now keys on `(mtime, len)` — a size change always invalidates even when mtime is unchanged. Map key uses `std::path::absolute` (no symlink resolution) instead of `canonicalize`. Call sites switched to `symlink_metadata` so a symlink relink (which updates the link's own mtime) invalidates.
- **Test:** `test_cache_miss_different_len_same_mtime`.

### [MEDIUM] `session/load` silently creates a blank session for unknown IDs — RESOLVED
- **Where:** `crates/drift/src/acp_server.rs` — `handle_load_session`
- **Fix landed:** Extracted `session_loadable()` (in-memory OR restorable-from-disk, never creates). `handle_load_session` now responds with JSON-RPC error `-32602 "session not found"` for unknown IDs. `resume`/`prompt`/`set_mode`/`set_config_option` keep create-if-absent via `ensure_session`.
- **Tests:** `test_session_loadable_false_for_unknown_id_and_does_not_create`, `test_session_loadable_true_for_in_memory_session`.

### [LOW] FEATURES.md counts inaccurate; experimental bytecode VM undocumented — RESOLVED
- **Where:** `FEATURES.md`
- **Fix landed:** Per-crate and total test counts corrected from `cargo test` output (e.g. drift-tools 187, drift-provider 49, drift-lsp 35, total 1,239). Added an "Experimental bytecode VM" callout clarifying the tree-walker (`Interpreter::evaluate`) is the default/complete path and `evaluate_vm` (compiler+vm) is opt-in, sync-only, no try/catch.

---

## Resolved (iteration 3 — formerly Deferred, now implemented opt-in & backward-compatible)

All three items below are wired so that **default behavior is unchanged** (allow-all, no
sandbox, no IP blocking) and policy is purely opt-in via `~/.drift/config.yaml`. Suite green
(`cargo test --workspace` — 1,256 passed, 0 failed, 1 ignored).

### [HIGH] Tool permission system is inert in the agent — RESOLVED
- **Where:** `crates/drift-tools/src/lib.rs`, `crates/drift/src/{config.rs,main.rs}`, execution sites in `drift-script-ai/src/{tools.rs,conversation.rs}` and `drift/src/acp_server.rs`
- **Fix landed:**
  - All built-in tools now declare real `required_permissions()` (file tools → `FsRead`/`FsWrite` with the actual path; `shell_exec` → `ShellExec(cmd)`; web tools → `HttpFetch(url)` + download `FsWrite(destination)`).
  - `ToolRegistry::execute_checked(name, input)` checks permissions then executes; **every** runtime tool-dispatch site now routes through it instead of calling `tool.execute()` directly: `drift-script-ai/src/tools.rs` (`tools.call`), `drift-script-ai/src/conversation.rs` (agent loop), `drift/src/acp_server.rs` (`execute_tool_calls`), and `drift-provider/src/lib.rs` (`create_filtered_tool_list_from_registry`, the aisdk ToolList path the LLM actually calls). The audit pass added the last one — it was the primary bypass.
  - `build_tool_registry(cfg)` always calls `set_permissions(cfg.permission_set())`. With **no** `[permissions]` section the set is `["*"]` (allow-all) — fully backward compatible. A present-but-empty `allow` means deny-list mode; a non-empty `allow` means allow-list mode (deny always wins).
- **Tests:** `test_execute_checked_*` (4) in lib.rs; `test_permission_set_*` (3) in config.rs.

### [MEDIUM] File tools accept arbitrary paths (no sandbox) — RESOLVED
- **Where:** `crates/drift-tools/src/tools/file*.rs`, `directory.rs`, `file_ops.rs`
- **Fix landed:** Folded into the permission model above. File tools declare `FsRead`/`FsWrite` permissions carrying the concrete path, so confinement is expressed as config patterns (e.g. `deny: ["fs:read:/etc/*"]` or an allow-list scoped to the project root) without a bespoke sandbox layer. Default allow-all preserves existing workflows.

### [MEDIUM] `web_fetch`/`web_download` allow SSRF to private ranges — RESOLVED
- **Where:** `crates/drift-tools/src/tools/web.rs`, `crates/drift/src/config.rs`
- **Fix landed:** Added `[security] block_private_network` (default `false`). When enabled, `web_fetch`/`web_download` resolve the host via `std::net::ToSocketAddrs` and reject any URL resolving to loopback/private/link-local/CGNAT/unspecified ranges (IPv4 + IPv6, incl. ipv4-mapped) — blocking `127.0.0.0/8`, `::1`, `169.254.169.254`, RFC1918, `100.64.0.0/10`. Threaded through `WebFetchTool::new`/`WebDownloadTool::new` from config. Default-off keeps localhost dev working.
- **Tests:** `test_host_and_port_parsing`, `test_is_blocked_ip`, `test_enforce_blocks_loopback_literal`, `test_enforce_blocks_metadata_ip`, `test_web_fetch_blocks_private_when_enabled`, plus `required_permissions` coverage.

---

## Rejected (investigated, not real)

### [REJECTED — iteration 13, was "MEDIUM: script_exec defeats an installed PermissionSet"]
- **Claim:** `script_exec` (`tools/script.rs:38`) declares only `ShellExec("drift_script_exec")` but runs arbitrary Drift Script whose stdlib (`fs`/`shell`/`http`) consults no `PermissionSet` (confirmed: zero permission references in `crates/drift-script-stdlib/src`), so an installed policy is bypassed.
- **Reality — consistent with the intentional coarse-grained model, not a bypass:** `script_exec`'s permission sits in the `shell:exec:` namespace, so policy gating works correctly: `deny shell:exec:*` blocks it (deny wins in `PermissionSet::check`), and an allow-list without a `shell:exec` grant (e.g. `allow: ["fs:read:/srv/*"]`) also denies it. The only case where the script then performs unconstrained `fs`/`http` is when the operator has **allowed `shell:exec` broadly** — which is identical to allowing `ShellExecTool`, where a command like `cat /etc/passwd` already escapes any `fs:read` deny. `shell:exec` is the project's documented "can execute arbitrary code" trust boundary; fs/http denies were never intended to sandbox what executed code does (there is no syscall-level sandbox — opt-in by design). `script_exec` shares that exact boundary and its description states it "runs with access to the B1 standard library (fs, shell, http)." Treating this as a defect would be re-raising "the coarse permission model isn't a sandbox," which is out of scope per the standing opt-in/backward-compatible-security constraint. Operators wanting to exclude code execution deny `shell:exec:drift_script_exec` (or `shell:exec:*`) or do not register the tool. No code change; recorded so it is not re-raised.

### [REJECTED — was "CRITICAL"] "try/catch/finally completely broken"
- **Claim:** `compiler.rs::compile_try` patches a `PushConst` as a jump and never registers a handler; exception handling non-functional.
- **Reality:** The default execution path is the **tree-walking interpreter** (`interpreter.rs:289-334`), which implements try/catch/finally correctly. Integration tests assert real catching (`drift_script_integration.rs:136`, `drift_script_comprehensive.rs:157`) and **pass**. The broken code is only in `Interpreter::evaluate_vm`, an opt-in experimental bytecode VM not used by `evaluate`. Reclassified as the LOW doc/feature-gate item above.

### [REJECTED — was "CRITICAL"] "WorkflowEngine has a data race on active_workflows"
- **Claim:** `HashMap<SessionId, ActiveWorkflow>` unprotected by a lock → races under concurrent tasks.
- **Reality:** `WorkflowEngine` is constructed **locally per call** (`acp_server.rs:876 let mut engine = WorkflowEngine::new()`), never stored in shared `ServerState`. Its methods take `&mut self`; Rust enforces exclusive access. No sharing, no race.

### [REJECTED] "drift-script has zero execution tests, only parsing"
- **Reality:** `crates/drift/tests/drift_script_comprehensive.rs` and `drift_script_integration.rs` execute scripts end-to-end (try/catch, async/await, for..of, objects) via `Interpreter::evaluate` and assert results. ~185 integration tests run green.
