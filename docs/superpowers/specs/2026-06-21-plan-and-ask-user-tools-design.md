# Plan & Ask-User Tools — Design Spec

**Date:** 2026-06-21
**Status:** Approved (design), pending implementation plan

## Goal

Make drift a more reliable agent by giving the LLM two new capabilities and
two lifecycle hooks around them:

1. **`ask_user` tool** — the LLM asks the user a question when it is unsure,
   and receives the answer mid-turn.
2. **`plan` tool** — the LLM writes / updates / lists / closes ordered plan
   items that persist across turns and session restarts.
3. **New-task hook** — when a fresh prompt arrives and unclosed plan items
   remain from a prior turn, ask the user to *continue* or *clear* them.
4. **No-progress hook** — when the LLM returns a response with no tool calls
   but the plan still has unclosed items, nudge the LLM once to
   confirm/update/close those items before ending the turn.

## Architectural Decision: schema-only tools, intercepted in the loop

`Tool::execute` (`crates/drift-tools/src/lib.rs`) is **synchronous**, but both
new tools need async work that the sync trait cannot do:

- `ask_user` must block on an ACP request to the client.
- `plan` must mutate the async `SessionManager` and persist to disk.

Therefore neither is a normal `Tool`. Instead:

- Their **JSON schemas** are appended to the LLM tool list in
  `build_llm_tool_list` (`acp_server.rs`) so the model can call them. They are
  **not** registered in `ToolRegistry` (they need no permission classification
  and have no meaningful sync `execute`, so a registry stub would be dead code).
- Their **execution is intercepted by name** inside `execute_tool_calls`
  (`acp_server.rs`), where async, the `SessionManager`, and the ACP
  `connection`/prompter are all in scope — the same place `resolve_permission`
  already runs.

This mirrors the existing permission-prompt interception pattern and avoids
fighting the sync `Tool` trait.

## Feature 1 — `ask_user` tool

### Tool schema (surfaced to the LLM)

```json
{
  "name": "ask_user",
  "description": "Ask the user a clarifying question when a decision is ambiguous or you lack information only the user has. Provide 2-4 concrete options.",
  "parameters": {
    "type": "object",
    "properties": {
      "question": { "type": "string", "description": "The question to ask." },
      "options":  { "type": "array", "items": { "type": "string" },
                    "description": "2-4 answer choices." }
    },
    "required": ["question", "options"],
    "additionalProperties": false
  }
}
```

### Answer channel

Reuse the existing blocking ACP `RequestPermissionRequest` flow — the only
mid-turn input channel stock ACP clients (e.g. Zed) support. The question maps
to the tool-call title; each option maps to a `PermissionOption` button. The
selected option's id maps back to the chosen label, returned as the
`ask_user` tool result.

### New abstraction: `UserPrompter`

In `crates/drift-tools` (alongside `PermissionPrompter`):

```rust
#[async_trait::async_trait]
pub trait UserPrompter: Send + Sync {
    /// Returns the selected option label, or None if cancelled/unavailable.
    async fn ask_question(&self, question: &str, options: &[String]) -> Option<String>;
}
```

`AcpUserPrompter` in `crates/drift/src/acp_permission.rs` holds
`(session_id, connection)` and implements `ask_question` by sending a
`RequestPermissionRequest` whose options are built from the supplied labels,
then mapping `response.outcome`'s selected id back to the label.

### Interception behavior

In `execute_tool_calls`, when a tool call's name is `ask_user`:

- Parse `{ question, options }`. If `options` is empty or > 4, return a tool
  error telling the LLM to supply 2-4 options.
- If a `UserPrompter` is available, call `ask_question`; return the selected
  label as the tool result (`{ "answer": "<label>" }`).
- If no prompter is available (e.g. non-interactive `drift run`), return a tool
  result instructing the LLM to proceed with its best judgment
  (`{ "answer": null, "note": "no interactive user available" }`).

## Feature 2 — `plan` tool

### Data model (`crates/drift-core/src/plan.rs`)

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanItemStatus { Open, InProgress, Closed }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    pub id: u32,
    pub order: u32,
    pub content: String,
    pub status: PlanItemStatus,
}
```

Pure helpers in the same module operate on a `&mut Vec<PlanItem>`:
`add`, `update`, `close`, and a `list`/sort-by-order read. `id` is a
monotonically increasing counter; `order` defaults to append position but can
be set explicitly on add/update.

### Tool schema (surfaced to the LLM)

```json
{
  "name": "plan",
  "description": "Manage an ordered task plan. Use 'add' to create items, 'update' to change content/status/order, 'close' to mark done, 'list' to read the current plan.",
  "parameters": {
    "type": "object",
    "properties": {
      "op":      { "type": "string", "enum": ["add", "update", "close", "list"] },
      "id":      { "type": "integer", "description": "Item id (update/close)." },
      "content": { "type": "string",  "description": "Item text (add/update)." },
      "order":   { "type": "integer", "description": "Explicit order (add/update)." },
      "status":  { "type": "string", "enum": ["open", "in_progress", "closed"] }
    },
    "required": ["op"],
    "additionalProperties": false
  }
}
```

### Storage & persistence

`Session` (`crates/drift-core/src/session.rs`) gains:

```rust
pub plan: Vec<PlanItem>,
pub plan_carryover: bool,   // in-memory; derived on restore (see Feature 3)
```

`SessionManager` gains async methods that mutate `session.plan`, persist, and
read: `apply_plan_op`, `get_plan`, `clear_plan`, `has_open_plan_items`,
`set_plan_carryover`, `take_plan_carryover`.

`SessionStore` (`crates/drift-core/src/persistence.rs`) gains
`save_plan(&[PlanItem])` / `load_plan() -> Vec<PlanItem>` writing a new
`plan.jsonl` in the session directory. The plan is saved after each plan
mutation and at turn end (next to the existing `save_messages`).
`restore_session` loads the plan and sets
`plan_carryover = plan.iter().any(|i| i.status != Closed)`.

### Interception behavior

In `execute_tool_calls`, when a tool call's name is `plan`: parse the op,
call the matching `SessionManager` method, persist, and return the resulting
plan (`list`) or an ack as the tool result.

## Feature 3 — new-task hook (continue / clear)

At the **start** of `handle_prompt_request`, before adding the user message
and running the loop:

- If `session.plan_carryover` is true **and** `has_open_plan_items()`:
  - Ask via `UserPrompter`: *"You have N open plan items. Continue working on
    them, or clear the plan?"* with options `["Continue", "Clear"]`.
  - `Clear` → `clear_plan()`. `Continue` → keep as-is.
  - Set `plan_carryover = false` regardless of the answer.
- If no `UserPrompter` is available, skip the prompt (keep the plan) and clear
  the flag.

`plan_carryover` is set true at the end of a turn that finishes with unclosed
items (see Feature 4) and derived true on session restore. This makes the
prompt fire on the first fresh prompt after a turn left items dangling —
not on every follow-up within an active task.

## Feature 4 — no-progress hook (confirm statuses)

In `run_tool_calling_loop`, when the LLM returns a response with **no tool
calls**:

- If `has_open_plan_items()` **and** the loop has not already nudged this turn:
  - Append one `Message::User` nudge listing the open items, e.g.
    *"[plan-check] Your plan still has open items: 1) … 2) …. Close or update
    each finished item with the `plan` tool, or continue working. If they are
    intentionally incomplete, say so."*
  - Set a local `nudged = true` and continue the loop (re-query the LLM).
- Otherwise (no open items, or already nudged): end the turn as today. If open
  items remain at turn end, `set_plan_carryover(true)` and persist.

Cap = **one** nudge per turn, guarding against infinite loops.

## Threading

`run_tool_calling_loop` and `handle_prompt_request` already receive
`prompter: Option<Arc<dyn PermissionPrompter>>`. Add a parallel
`user_prompter: Option<Arc<dyn UserPrompter>>`, constructed where
`AcpPermissionPrompter` is constructed (it shares `session_id` + `connection`).

## Error handling

- Malformed `ask_user` / `plan` inputs → return a structured tool *error*
  result so the LLM can self-correct; never panic.
- ACP `RequestPermissionRequest` failure in `ask_question` → return `None`
  (treated as "no answer", LLM proceeds with judgment).
- Plan persistence failure → `tracing::warn!` and continue (consistent with
  the existing best-effort `save_messages`).

## Testing

- **`plan.rs` unit tests:** add/update/close/list, ordering, id monotonicity,
  status transitions, `has_open` logic.
- **`persistence` tests:** `plan.jsonl` save/load round-trip; restore derives
  `plan_carryover`.
- **`ask_user` interception:** mock `UserPrompter` returns a fixed label →
  tool result equals label; no prompter → "no interactive user" result;
  empty/oversized options → error result.
- **Feature 3:** `handle_prompt_request` with carryover + open items and a mock
  prompter → asked once; `Clear` wipes plan; `Continue` keeps; flag cleared.
- **Feature 4:** provider stub returns no tool calls + open plan → exactly one
  nudge injected and the LLM re-queried; second no-tool-call response → turn
  ends and `plan_carryover` set. Reuse the existing acp_server test provider
  idiom.

## Files

| File | Action |
|------|--------|
| `crates/drift-core/src/plan.rs` | **New** — `PlanItem`, `PlanItemStatus`, pure op helpers |
| `crates/drift-core/src/lib.rs` | Edit — `pub mod plan;` + re-exports |
| `crates/drift-core/src/session.rs` | Edit — `plan`/`plan_carryover` fields + `SessionManager` plan methods |
| `crates/drift-core/src/persistence.rs` | Edit — `save_plan`/`load_plan` (`plan.jsonl`) |
| `crates/drift-tools/src/user_prompt.rs` | **New** — `UserPrompter` trait |
| `crates/drift-tools/src/lib.rs` | Edit — `pub mod user_prompt;` + plan/ask_user JSON schema constructors |
| `crates/drift/src/acp_permission.rs` | Edit — `AcpUserPrompter` |
| `crates/drift/src/acp_server.rs` | Edit — schema surfacing, interception, Feature 3 & 4 hooks, threading |
| `USAGE.md` | Edit — document both tools + lifecycle behaviors |

## Out of scope (YAGNI)

- Free-form text answers from `ask_user` (option buttons only for now).
- A CLI command to inspect the plan (`drift plan list`) — not requested.
- Cross-session / global plans — plans are per-session.
