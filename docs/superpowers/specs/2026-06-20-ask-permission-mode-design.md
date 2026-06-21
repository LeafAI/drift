# "Ask Permission" Mode — Design

**Date:** 2026-06-20
**Status:** Approved (pending implementation plan)

## Goal

Add an opt-in "ask" permission mode to drift's ACP agent path. When a tool
call requires a permission that is neither explicitly allowed nor explicitly
denied by the static policy, the agent interactively asks the connected ACP
client to approve it — via `session/request_permission` — instead of
immediately denying. When no interactive client is available, the call is
denied (fail safe).

## Background

drift already enforces a static permission policy (`drift-core/permissions.rs`,
`drift-tools` `ToolRegistry`):

- `Permission` enum: `fs:read`, `fs:write`, `shell:exec`, `http:fetch`,
  `mcp:connect`, `acp:create`, `llm:chat`.
- `PermissionSet { allowed, denied }` with wildcard matching; `check()`
  returns `Ok` on an allow match, `Err` on a deny match **or** when a
  permission is in neither list ("gap" currently denies).
- `ToolRegistry::execute_checked` is the enforcement entry point. It calls
  `check_tool_permissions` (optionally with opt-in symlink canonicalization)
  then executes.
- Config: `PermissionsConfig { allow, deny }` → `Config::permission_set()`,
  wired in `main.rs` via `tool_registry.set_permissions(...)`. No
  `permissions:` section → allow-all (`*`), backward compatible.

The ACP protocol (`agent-client-protocol-schema` v2) defines the interactive
flow: `RequestPermissionRequest { session_id, tool_call: ToolCallUpdate,
options: Vec<PermissionOption> }` → `RequestPermissionResponse { outcome }`,
where `outcome` is `Cancelled` or `Selected { option_id }`, and
`PermissionOptionKind` is one of `AllowOnce`, `AllowAlways`, `RejectOnce`,
`RejectAlways`. The agent sends this request to the client via
`ConnectionTo<Client>::send_request(...)` (confirmed available; the prompt
handler already holds a `ConnectionTo<Client>`). drift does not currently call
`request_permission` anywhere.

## Decisions

These were settled during brainstorming and are binding for the plan:

1. **Trigger model — 3-state, gap = ask.** `deny` = hard no, `allow` = hard
   yes, anything matching neither → ask the client. Gated behind a new
   opt-in mode so existing allow-only configs keep current behavior.
2. **"Always" persistence — session-only, in-memory.** `AllowAlways` /
   `RejectAlways` decisions live in an in-memory per-session cache; next
   session starts fresh. No config mutation, no disk writes.
3. **"Always" breadth — exact permission only.** The remembered decision
   covers exactly the resolved permission string (e.g.
   `fs:read:/project/a.rs`). A different path/command re-prompts.
4. **No-client fallback — deny (fail safe).** When ask-mode is enabled but
   the agent cannot prompt (CLI `run` with no client, or the `send_request`
   fails / is unsupported), a gap permission is denied. Never silently grant.

## Config

```yaml
permissions:
  mode: ask          # new key; default "enforce" = current behavior
  allow:
    - "fs:read:/project/*"
  deny:
    - "fs:read:/project/.env"
```

- `mode` is an enum: `Enforce` (default) | `Ask`.
- `mode: enforce` (or absent) preserves the exact current semantics: a gap
  denies, the prompter is never consulted.
- Absent `permissions:` section still means allow-all.
- `mode: ask` with no `allow` list means every permissioned tool prompts
  (each gap asks); `deny` still hard-blocks.

The `mode` flag is the single switch that selects the execution path. In
`enforce` mode the prompt handler passes **no** prompter and tool execution
uses the existing `execute_checked` path unchanged (gap denies via `check()`).
In `ask` mode the handler constructs the ACP prompter (only when a client
connection exists) and routes tool execution through the resolution flow in
*Data flow* below. `mode: ask` while running headless (no client connection)
therefore behaves like enforce for gaps — they deny — because no prompter is
constructed.

## Components and boundaries

### 1. `drift-core/permissions.rs` — 3-way classifier

Add, without changing `check()`'s behavior:

```rust
pub enum Decision { Allow, Deny, Ask }

impl PermissionSet {
    pub fn classify(&self, p: &Permission) -> Decision {
        // deny match  -> Deny
        // allow match -> Allow
        // neither      -> Ask
    }
}
```

`check()` is unchanged (gap → `Err`) so the enforce path and all existing
callers are untouched.

### 2. `drift-tools` — async prompter seam + effective-set execution

Define an ACP-agnostic async trait so core/tools have no ACP dependency and
the flow is unit-testable with a mock:

```rust
#[async_trait]
pub trait PermissionPrompter: Send + Sync {
    async fn ask(&self, call: &PromptedCall, perm: &Permission) -> PromptDecision;
}

pub struct PromptedCall { pub id: Option<String>, pub name: String, pub input: serde_json::Value }

pub enum PromptDecision { AllowOnce, AllowAlways, RejectOnce, RejectAlways, Cancelled }
```

Add `ToolRegistry::execute_checked_with(name, input, permissions: &PermissionSet)`
that runs the existing check (including opt-in symlink canonicalization) and
execution against a **caller-supplied** effective set. `execute_checked`
delegates to it with `self.permissions` (no behavior change). This lets the
ACP layer pass `base + session grants` as the effective set, so the symlink
backstop is preserved for ask-authorized calls.

Also expose a way for the ACP layer to obtain a tool's required permissions
for a given input (e.g. `ToolRegistry::required_permissions(name, input) ->
Vec<Permission>`), used to drive classification before execution.

### 3. Per-session decision overlay (in `drift`)

In `ServerState`, an in-memory map keyed by session id:

```rust
// granted/denied hold exact resolved permission strings from *Always choices.
Arc<Mutex<HashMap<String, SessionPermissionOverlay>>>
struct SessionPermissionOverlay { granted: HashSet<String>, denied: HashSet<String> }
```

Entry created lazily per session; removed on session close. Holds only
`AllowAlways` / `RejectAlways` results.

### 4. ACP prompter implementation (in `drift`)

A `PermissionPrompter` impl wrapping a cloned `ConnectionTo<Client>`:

- Builds `RequestPermissionRequest` from the session id, a `ToolCallUpdate`
  derived from the `PromptedCall` (reuse `acp_tool_call_id` / `map_tool_kind`),
  and four `PermissionOption`s (`allow-once`, `allow-always`, `reject-once`,
  `reject-always`) with human-readable names and matching
  `PermissionOptionKind`s.
- Calls `connection.send_request(...)`, awaits `RequestPermissionResponse`,
  maps `outcome`:
  - `Selected(allow-once)` → `AllowOnce`
  - `Selected(allow-always)` → `AllowAlways`
  - `Selected(reject-once)` → `RejectOnce`
  - `Selected(reject-always)` → `RejectAlways`
  - `Cancelled` → `Cancelled`
- Any `send_request` error or unsupported method → return a deny-equivalent
  (`RejectOnce`) so the caller fails safe.

## Data flow (per assistant turn)

`execute_tool_calls` gains two optional inputs: a `&dyn PermissionPrompter`
and the session overlay handle. Resolution happens **before** the existing
parallel execution:

1. For each tool call, compute `required_permissions(name, input)`.
2. For each permission, decide in this order:
   - in session overlay `denied` → Deny
   - in session overlay `granted` → Allow
   - else `base.classify(perm)`:
     - `Allow` → Allow
     - `Deny` → Deny
     - `Ask` → if a prompter is present, `prompter.ask(call, perm)`
       (sequential — one prompt at a time); else Deny.
3. Map the prompt outcome:
   - `AllowOnce` → allow (not cached)
   - `AllowAlways` → allow + insert exact perm string into overlay `granted`
   - `RejectOnce` → deny (not cached)
   - `RejectAlways` → deny + insert exact perm string into overlay `denied`
   - `Cancelled` → deny (not cached)
4. Partition the tool calls:
   - **authorized** → run through the existing parallel path via
     `execute_checked_with(name, input, effective_set)` where
     `effective_set = base + overlay.granted (as allows) + overlay.denied (as denies)`
   - **denied** → synthesize a permission-error `ToolResult` (`is_error:
     true`), no execution.

Threading: the prompt handler constructs the ACP prompter from its
`ConnectionTo<Client>` and passes it (plus the overlay) down through
`generate_with_compaction` → `execute_tool_calls`. The CLI `run` path passes
`None`, so gaps deny.

A tool call requiring multiple permissions asks once per gap permission;
all must resolve to allow for the call to execute.

## Error handling and fallbacks

- **No prompter (CLI run):** gap denies.
- **`send_request` fails / client lacks capability:** that call denies (the
  prompter impl maps the failure to a reject).
- **`Cancelled`:** the call denies and surfaces as a tool error; honors the
  existing `session/cancel` flow.
- **`mode: enforce`:** the prompter is never consulted; behavior is identical
  to today, including the allow-all default when `permissions:` is absent.

## Testing

- **`drift-core/permissions.rs`:** `classify` returns `Allow` / `Deny` /
  `Ask` for allow-match, deny-match, and gap, including wildcard patterns and
  deny-over-allow precedence.
- **`drift-tools`:**
  - `execute_checked_with` enforces a passed-in set (allow passes, deny
    errors) and still applies symlink canonicalization when enabled.
  - With a mock `PermissionPrompter`: `AllowOnce` executes without caching;
    `AllowAlways` executes and a second identical request is not re-asked;
    `RejectOnce` / `RejectAlways` deny; `Cancelled` denies.
- **`drift/acp_server.rs`** (mock prompter, `MockProvider`):
  - A gap permission triggers exactly one `ask`.
  - `AllowAlways` suppresses a re-ask for the same exact permission within the
    session; a different path re-asks.
  - `RejectOnce` yields a permission-error `ToolResult` and the tool does not
    execute.
  - `mode: enforce` never asks (prompter untouched), gap denies as today.
  - No prompter present → gap denies.

## Out of scope (YAGNI)

- Persisting `*Always` decisions across restarts (config write-back).
- Broadening an `AllowAlways` decision beyond the exact permission string
  (category or prefix scoping).
- Prompting in the Drift Script / non-ACP execution paths.
