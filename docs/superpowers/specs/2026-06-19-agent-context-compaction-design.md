# Agent Context Compaction — Design

**Date:** 2026-06-19
**Status:** Approved (pending written-spec review)

## Goal

When the LLM provider rejects a turn because the conversation context is too
long, the drift **agent** (ACP server path) should automatically recover:
summarize the older messages with the LLM, replace them in the session's
persisted history with one detectable summary, and retry the turn — never
resending the dropped originals on this or any future turn.

## Scope

This feature targets the **agent / ACP path only**:
`acp_server::run_tool_calling_loop` → `SessionManager.get_messages()` →
`provider.generate_text_with_tools[_streaming]()` over
`drift-core` `Session.messages: Vec<aisdk::Message>`.

The pre-existing compaction in `drift-script-ai`'s `Conversation` is a
**separate** Drift Script construct over a different message type
(`ConversationMessage`) that inserts only a placeholder marker. It is **out of
scope** and left untouched. This design does not unify the two paths.

## Locked Decisions

1. **Summary content:** real **LLM-generated** prose summary (one extra
   non-streaming provider call), not a placeholder or mechanical digest.
2. **Trigger:** **reactive only** — fires only after a provider call fails
   with a "context too long" error; no proactive token-threshold compaction.
3. **Default state:** **on by default.** Enabling strictly improves today's
   behavior (a hard error becomes a recovered turn). Configurable off.
4. **Retention:** keep system/developer messages + the most recent N messages
   verbatim (N configurable); summarize the older compactable middle.
   Tool-call/result pairs are always kept atomic (never orphan a tool result
   from its call, which itself causes a 400).
5. **Escalation:** compact and retry up to `max_rounds` times (default 2),
   shrinking the kept window each round. If still failing, or if the
   summarization call itself fails, surface the **original** error.
6. **Persistence:** compaction mutates the **persisted** session history
   (`replace_messages` + `save_messages`) before the retry, so the originals
   are dropped for every future turn — not just the immediate retry.
7. **Detectability:** the inserted summary carries a stable, machine-
   recognizable marker; a `session/update` notification and a trajectory event
   are emitted so clients and tooling can detect that compaction happened.
8. **Summary shape:** inserted as a synthetic **User + Assistant pair**
   (`User("<MARKER> <prose>")` followed by `Assistant("Understood.")`) to
   preserve strict role-alternation across providers; the marker lives on the
   User message.
9. **Re-compaction:** when a prior summary already exists in history, fold its
   prose into the new summarization input so a single summary message remains
   (bounded growth, one marker).

## Architecture (Approach 1)

Heavy logic is pure and unit-testable; orchestration lives where the provider
and session are both reachable.

| Unit | Location | Responsibility | Depends on |
|------|----------|----------------|------------|
| `CompactionPlan` + `plan_compaction()` | **new** `crates/drift-core/src/compaction.rs` | Pure: given `&[Message]` + `keep_recent`, return the `{head, summarize, tail}` split, keeping system/developer in head, recent N in tail, tool-call/result pairs atomic, and folding any existing marker message into `summarize`. No LLM, no I/O. | aisdk `Message` |
| `COMPACTION_MARKER` | `crates/drift-core/src/compaction.rs` | `pub const` sentinel prefix identifying a summary message. | — |
| `is_context_overflow()` | `crates/drift-provider/src/lib.rs` | Classify a `DriftProviderError` as context-too-long (handles structured aisdk `ApiError{status_code, details}` **and** the anthropic-compat formatted string). | `DriftProviderError`, aisdk `Error` |
| `replace_messages()` | `crates/drift-core` `SessionManager` | Swap a session's `Vec<Message>` after compaction. | `Session` |
| compaction orchestration | `crates/drift/src/acp_server.rs` (`run_tool_calling_loop`) | Catch overflow → plan → summarize via provider → rebuild → replace+save → notify → retry, bounded. | the units above + provider |
| `CompactionConfig` | `crates/drift/src/config.rs` (+ provider/server wiring) | `enabled` (default **true**), `keep_recent_messages` (default 8), `max_rounds` (default 2). | serde |

## Data Flow (reactive recovery)

Inside `run_tool_calling_loop`, the provider call is wrapped:

```
messages = session_manager.get_messages(session_id)
result   = provider.generate_text_with_tools[_streaming](messages, tools)

if result is Err(e) AND is_context_overflow(&e) AND config.enabled:
    round = 0
    while round < config.max_rounds:
        round += 1
        keep = max(2, config.keep_recent_messages >> (round - 1))   # 8 -> 4 -> ...
        plan = plan_compaction(&messages, keep)        # pure split
        if plan.summarize.is_empty(): break            # nothing to compact -> give up
        summary = provider.generate_text(build_summary_prompt(&plan.summarize))  # non-streaming
        if summary.is_err(): break                     # summarization failed -> surface original error
        new_messages = plan.head
                       + [ User(MARKER + summary), Assistant("Understood.") ]
                       + plan.tail
        session_manager.replace_messages(session_id, new_messages)   # PERSIST
        session_manager.save_messages(session_id)
        emit compaction session/update notification + trajectory event
        messages = new_messages
        result   = provider.generate_text_with_tools[_streaming](messages, tools)
        if result.is_ok(): break
        if result is Err AND NOT is_context_overflow: break          # unrelated error -> surface it
    # if still Err after the loop -> propagate the original error via `?`

response = result?
```

Notes:
- The summarization call is **non-streaming** and uses the **same provider**.
- If summarization itself overflows or errors, the loop stops and the original
  error is surfaced — bounded, no infinite recursion.
- `keep` shrinks each round but never below a floor (2) so the most recent
  exchange is always retained.

## `plan_compaction()` — pure split rules

Input: `&[Message]`, `keep_recent: usize`. Output:
`CompactionPlan { head: Vec<Message>, summarize: Vec<Message>, tail: Vec<Message> }`.

1. **Head:** all leading `System`/`Developer` messages are always retained in
   order. Any existing marker summary message (User message whose content
   starts with `COMPACTION_MARKER`, plus its paired `Assistant("Understood.")`)
   is **removed from head and its prose pushed into `summarize`** so it gets
   folded into the new summary.
2. **Tail:** the last `keep_recent` messages are retained verbatim. The
   boundary is adjusted backward so it never splits a tool group: if the tail
   would start in the middle of an `Assistant(tool_calls)` → `Tool…` group,
   move the boundary to the start of that group.
3. **Summarize:** everything between head and tail (the older compactable
   middle), with tool-call/result groups kept intact as whole units.
4. **No-ops:** if `summarize` ends up empty (history too short, or only
   system + one recent group), return a plan with empty `summarize`; the
   caller treats this as "cannot compact further" and gives up.

## Error classification (`is_context_overflow`)

Returns true only when **both** a status signal and a phrase signal match
(avoids misclassifying unrelated 400s):

- **Status:** aisdk `Error::ApiError { status_code: Some(400 | 413), .. }`;
  or, for the anthropic-compat string form
  (`"API error: 400 Bad Request - {body}"`), a leading `400`/`413` token.
- **Phrase** (case-insensitive substring in `details`/body), private `const`
  array, easy to extend: `context length`, `context_length_exceeded`,
  `maximum context`, `context window`, `too many tokens`,
  `prompt is too long`, `reduce the length`, `string too long`.

## Detectability

- `COMPACTION_MARKER` is a stable `pub const &str` (e.g.
  `"[drift:compaction-summary v1]"`). The summary User message content begins
  with it.
- `plan_compaction()` recognizes the marker to fold (never re-summarize
  verbatim) a prior summary, keeping exactly one summary in history.
- Orchestration emits an ACP `session/update` notification (reusing the
  existing usage-sink/notification infrastructure) so a connected client
  detects compaction live, and records a `TrajectoryEvent` for replay.

## Config surface

```yaml
providers:
  minimax:
    type: anthropic-compatible
    # ...
    compaction:
      enabled: true            # default true (on by default)
      keep_recent_messages: 8  # default 8
      max_rounds: 2            # default 2
```

`CompactionConfig` uses field-level `#[serde(default)]` so an omitted block, or
any omitted key, yields `{ enabled: true, keep_recent_messages: 8,
max_rounds: 2 }`. Plumbed through `ProviderConfig` into server state alongside
the existing provider wiring.

## Testing

**Pure unit tests — `plan_compaction()` (drift-core):**
- Empty / short history → empty `summarize` (no-op).
- Leading system/developer messages always land in `head`.
- The most recent `keep_recent` messages land in `tail`.
- A tool-call + tool-result pair is never split across the
  `summarize`/`tail` boundary.
- An existing marker summary is folded into `summarize`, not duplicated.
- Shrinking `keep` across rounds moves more messages into `summarize`.

**Unit tests — `is_context_overflow()` (drift-provider):**
- Structured aisdk `ApiError` 400 with a known phrase → true.
- 400 without a known phrase → false.
- 500 with a phrase → false.
- Anthropic-compat string form (`"API error: 400 … context length …"`) → true.
- Unrelated `DriftProviderError` variants → false.

**e2e — wiremock (built last, per sequencing):**
- Provider returns a 400 context-length body on the first call, 200 on retry:
  assert (a) the retry request body has fewer messages and contains the
  marker, (b) the session's persisted history is compacted, (c) a compaction
  `session/update` notification is emitted.
- `enabled: false` → the original 400 surfaces unchanged (today's behavior
  preserved).

## Out of Scope / Non-Goals

- Proactive (pre-send) token-threshold compaction.
- Real tokenizer-based counting (the rough 4-chars≈token estimate is not used
  by this reactive path; the trigger is the provider's own error).
- Unifying with the `drift-script-ai` Conversation compaction.
- Changing any security/permission/sandbox defaults.
