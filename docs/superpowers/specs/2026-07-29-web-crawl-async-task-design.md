# Async `web_crawl` + `/task` Background Task Management — Design

**Date:** 2026-07-29
**Status:** Approved
**Builds on:** `2026-07-29-web-crawl-tool-design.md` (the `WebCrawlTool` implementation this spec
makes asynchronous). That spec's core crawl logic (`url_to_relative_path`, `extract_links`,
`same_host`, `html_to_markdown`, the SSRF-per-link guard, the destination-escape check) is reused
unchanged — this spec only changes *how* and *when* it runs.

## Problem

`web_crawl` currently runs synchronously inside a normal tool call: `execute_tool_calls_inner`
wraps every registry tool in `tokio::task::spawn_blocking` with a hard `DEFAULT_TOOL_TIMEOUT_SECS`
timeout (30s in production, 1s in tests — see `acp_server.rs`). A crawl of even a modest site
easily exceeds 30 seconds once per-page rate limiting and multiple pages are involved, so
`web_crawl` calls routinely get killed by the tool timeout, and — worse — even a crawl that
finishes in time blocks the whole ACP turn (and therefore the client) for its entire duration.

## Goal

Make `web_crawl` fire-and-forget from the model's perspective: the tool call returns immediately
with a task id, the actual crawl runs in a detached background task, and its result is reported
back into the session asynchronously once it finishes — without blocking the turn that invoked it
and without being subject to the per-tool-call timeout. Add a `/task` slash command so a human
user (or the model, by reading the rendered reply) can see what background tasks are running and
cancel one if needed.

## Locked decisions (from user review)

1. **Notification strategy: "Option A".** When a crawl finishes (success or failure), its result
   summary is appended to the session's message history as a new `Message::User` — silently, with
   **no** automatic re-trigger of `run_tool_calling_loop`. The model sees the outcome the next time
   it's actually queried (the user's next turn), rather than the crawl completion itself spending
   an extra LLM round-trip. A lightweight `SessionUpdate` notification (matching the existing
   `send_tool_call_completed` shape) is *also* sent immediately so a human watching the client UI
   sees completion in real time, independent of when the model next runs.
2. **No maximum total crawl duration.** A crawl runs until it exhausts discoverable same-host links
   (subject to whatever `max_depth`/`max_pages` the caller passed, including none at all — see
   #4) or is cancelled via `/task cancel`. There is no server-imposed wall-clock cutoff.
3. **`/task` command added** for managing background tasks in general (not web_crawl-specific):
   `/task` (list) and `/task cancel <id>`. Designed so any future async tool can register into the
   same task table, not just `web_crawl`.
4. **`max_depth` and `max_pages` default to unlimited** (`None`), a change from the prior spec's
   defaults of 2 and 50. Now that the crawl is not fighting a 30-second tool timeout, an artificial
   low default no longer serves a purpose, and the user explicitly asked for no default cap —
   `/task cancel` is the intended stop mechanism for a crawl that turns out to be larger than
   expected. `same_host_only` (still defaulting to `true`) remains the only automatic scope guard.
   The existing per-page `MAX_BODY_BYTES` cap and the per-link SSRF check are unaffected by this
   change and keep applying.

## Non-goals

- No change to the underlying crawl algorithm, link extraction, path mapping, or HTML→Markdown
  conversion from the prior spec — only the execution model (sync vs. async) and the two default
  values change.
- No persistence of the background task table across process restart. Tasks are in-memory only,
  same lifetime as the rest of a session's live (non-persisted) runtime state like `nudges`. A
  crawl in flight when the process is killed is simply lost, same as any other in-flight work.
- No progress-percentage reporting mid-crawl (e.g. "23/50 pages done"). `/task` reports only
  coarse status (`running` / `completed` / `failed`) plus a one-line description; a running task's
  page counts are not surfaced incrementally. Can be added later without changing this design's
  shape if wanted.
- No cross-session task visibility. `/task` only lists tasks for the session it's issued in.

## Design

### 1. Background task registry (`drift-core`)

New module `crates/drift-core/src/background_task.rs`:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundTaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct BackgroundTaskInfo {
    pub id: String,                    // session-scoped, e.g. "task-1", "task-2" (monotonic per session)
    pub kind: String,                  // "web_crawl" today; any future async tool reuses this table
    pub description: String,           // e.g. "crawling https://docs.example.com/ -> ./scraped-docs"
    pub status: BackgroundTaskStatus,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub result_summary: Option<String>,
    #[allow(dead_code)] // used only by cancel_background_task, not read elsewhere
    cancel_token: tokio_util::sync::CancellationToken,
}
```

`SessionManager` (in `crates/drift-core/src/session.rs`) gains an in-memory-only field alongside
the existing `sessions: Arc<RwLock<HashMap<SessionId, Session>>>` — either a new
`background_tasks: Arc<RwLock<HashMap<SessionId, Vec<BackgroundTaskInfo>>>>` field on
`SessionManager` itself (preferred: keeps `Session`'s `#[derive(Serialize, Deserialize)]` shape
untouched, since these are runtime-only and would need `#[serde(skip)]` plus a
non-`Clone`-friendly `CancellationToken` inside `Session` otherwise), with methods:

```rust
impl SessionManager {
    /// Registers a new running task, returns its generated id (e.g. "task-3").
    pub async fn register_background_task(
        &self,
        id: &SessionId,
        kind: &str,
        description: String,
    ) -> (String, tokio_util::sync::CancellationToken);

    /// Marks a task's final status and result summary. No-op if the id is unknown
    /// (e.g. already cleaned up) — callers should not treat this as an error.
    pub async fn complete_background_task(
        &self,
        id: &SessionId,
        task_id: &str,
        status: BackgroundTaskStatus,
        summary: Option<String>,
    );

    /// Returns all tasks (running and finished) recorded for this session,
    /// oldest first.
    pub async fn list_background_tasks(&self, id: &SessionId) -> Vec<BackgroundTaskInfo>;

    /// Cancels a running task by id via its `CancellationToken`. Returns an
    /// error if the id doesn't exist or isn't currently `Running`.
    pub async fn cancel_background_task(&self, id: &SessionId, task_id: &str) -> Result<(), CoreError>;
}
```

Finished tasks are kept in the list (not removed) so `/task` can show recent history, not just
what's currently running — matches the "management" framing in the user's request, not just a
transient progress indicator. No cap on how many finished tasks accumulate is specified here;
pick something reasonable (e.g. keep the most recent N, or keep all — implementer's judgment,
document the choice) since a session's lifetime is bounded by the process anyway.

### 2. `web_crawl` becomes a special (intercepted) tool

`crates/drift-tools/src/lib.rs`:

```rust
pub const WEB_CRAWL_TOOL_NAME: &str = "web_crawl";

pub fn is_special_tool(name: &str) -> bool {
    name == ASK_USER_TOOL_NAME
        || name == PLAN_TOOL_NAME
        || name == COMPACT_TOOL_NAME
        || name == SCHEDULE_WAKEUP_TOOL_NAME
        || name == WEB_CRAWL_TOOL_NAME
}
```

`WebCrawlTool` itself (in `crates/drift-tools/src/tools/web.rs`) stays registered in the
`ToolRegistry` as before — `is_special_tool` only changes which path *dispatches* a call with this
name; the registry entry is still what `execute_special_tool`'s background task actually invokes
via `registry.execute_checked_with(...)`, reusing the exact same permission-checked call path a
synchronous tool would have gone through, just off the turn's critical path. Do **not** duplicate
the crawl logic into `acp_server.rs` — the special-tool handler's job is only to spawn the
background task and report a task id back immediately.

`WebCrawlTool::execute`'s `max_depth`/`max_pages` parsing changes from
`.unwrap_or(DEFAULT_MAX_DEPTH)` to leaving them as `Option<u32>` with no default — `None` means
unlimited:

```rust
let max_depth: Option<u32> = input.get("max_depth").and_then(|v| v.as_u64()).map(|v| v as u32);
let max_pages: Option<u32> = input.get("max_pages").and_then(|v| v.as_u64()).map(|v| v as u32);
// ...
if let Some(cap) = max_pages && fetched >= cap { skipped += 1; continue; }
// ...
if max_depth.is_none_or(|cap| depth < cap) { /* follow links */ }
```

Remove `DEFAULT_MAX_DEPTH`/`DEFAULT_MAX_PAGES` constants (no longer used) and update the
`parameters_schema()` description strings and `USAGE.md` to say "unlimited by default" instead of
citing the old numeric defaults.

### 3. `execute_special_tool` dispatch (`crates/drift/src/acp_server.rs`)

New arm alongside the existing `SCHEDULE_WAKEUP_TOOL_NAME` one:

```rust
n if n == drift_tools::WEB_CRAWL_TOOL_NAME => {
    let description = format!(
        "crawling {} -> {}",
        tc.arguments.get("url").and_then(|v| v.as_str()).unwrap_or("?"),
        tc.arguments.get("destination").and_then(|v| v.as_str()).unwrap_or("?"),
    );
    let (task_id, cancel_token) = state
        .session_manager
        .register_background_task(session_id, "web_crawl", description)
        .await;
    Self::spawn_web_crawl(
        state.clone(),
        session_id.clone(),
        tc.arguments.clone(),
        task_id.clone(),
        cancel_token,
    );
    ToolResult {
        name: tc.name.clone(),
        content: serde_json::json!({
            "status": "started",
            "task_id": task_id,
            "note": "Crawling in the background; use /task to check progress. \
                     Results will be added to the conversation when it finishes."
        }),
        is_error: false,
        id: tc.id.clone(),
    }
}
```

`spawn_web_crawl` (new function, mirrors `spawn_scheduled_wakeup`'s structure):

```rust
fn spawn_web_crawl(
    state: ServerState,
    session_id: DriftSessionId,
    tool_args: serde_json::Value,
    task_id: String,
    cancel_token: tokio_util::sync::CancellationToken,
) {
    tokio::spawn(async move {
        let registry = state.tool_registry.clone();
        let ctx = SessionContext::for_session(&session_id); // match whatever constructor the
                                                              // existing sync path uses — see
                                                              // execute_tool_calls_inner for the
                                                              // real call site to copy from
        let crawl = tokio::task::spawn_blocking(move || {
            registry.execute_checked_with(
                drift_tools::WEB_CRAWL_TOOL_NAME,
                &tool_args,
                None, // same as the no-`ask`-overlay case in execute_tool_calls_inner; web_crawl's
                      // permissions were already resolved before this tool call was dispatched
                &ctx,
            )
        });

        let outcome = tokio::select! {
            result = crawl => match result {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(e)) => Err(e.to_string()),
                Err(join_err) => Err(format!("crawl task panicked: {join_err}")),
            },
            _ = cancel_token.cancelled() => Err("cancelled by /task cancel".to_string()),
        };

        let (status, summary) = match &outcome {
            Ok(value) => (
                BackgroundTaskStatus::Completed,
                format!(
                    "web_crawl [{task_id}] finished: {} pages fetched, {} failed, {} skipped -> {}",
                    value["pages_fetched"], value["pages_failed"], value["pages_skipped"],
                    value["destination"],
                ),
            ),
            Err(e) if e.starts_with("cancelled") => {
                (BackgroundTaskStatus::Cancelled, format!("web_crawl [{task_id}] cancelled."))
            }
            Err(e) => (BackgroundTaskStatus::Failed, format!("web_crawl [{task_id}] failed: {e}")),
        };

        state.session_manager.complete_background_task(&session_id, &task_id, status, Some(summary.clone())).await;

        // Option A: silently append to history, no LLM re-trigger.
        let _ = state.session_manager
            .add_message(&session_id, Message::User(format!("[background task {task_id}] {summary}")))
            .await;

        // Lightweight, immediate notification for a human watching the client —
        // independent of whether/when the model is next queried.
        if let Some(connection) = state.connections.lock().await.get(&session_id.0).cloned() {
            let notification = SessionNotification::new(
                SessionId::new(session_id.0.clone()),
                SessionUpdate::AgentThoughtChunk(ContentChunk::new(create_text_content_block(summary))),
            );
            let _ = connection.send_notification(notification);
        }
    });
}
```

Notes for the implementer:
- The exact `SessionContext` construction and permission-set argument must match whatever
  `execute_tool_calls_inner` already does for a call with no `ask` overlay — read that function
  (same file) before writing this, don't guess the API.
- Cancellation is "best effort, not mid-page": `tokio::select!` racing the crawl's `JoinHandle`
  against `cancel_token.cancelled()` means a cancellation stops *waiting* for the crawl but does
  not interrupt whatever HTTP request or file write is in progress inside the `spawn_blocking`
  closure — that closure keeps running to completion in the background (its result is simply
  discarded) since `WebCrawlTool::execute`'s loop has no cancellation-token awareness of its own.
  This matches the design's "no hard total-duration cutoff" decision: cancellation reflects "stop
  reporting/waiting for this", not "forcibly abort the in-flight page fetch". If tighter
  cancellation (interrupting between pages) turns out to matter, that would require threading the
  `CancellationToken` into `WebCrawlTool::execute`'s loop itself — explicitly out of scope for this
  iteration; note it as a known limitation in the code comment.

### 4. `/task` slash command (`crates/drift/src/slash.rs`)

```rust
pub enum TaskCommand {
    List,
    Cancel { id: String },
}

pub enum SlashCommand {
    // ...existing variants...
    Task(TaskCommand),
}
```

`parse_slash`:
```rust
"task" => {
    let mut tokens = args.split_whitespace();
    match tokens.next() {
        None => Some(Ok(SlashCommand::Task(TaskCommand::List))),
        Some("cancel") => match tokens.next() {
            Some(id) => Some(Ok(SlashCommand::Task(TaskCommand::Cancel { id: id.to_string() }))),
            None => Some(Err("Usage: /task cancel <id>".to_string())),
        },
        Some(other) => Some(Err(format!("Unknown /task subcommand: {other}"))),
    }
}
```

`dispatch`:
```rust
SlashCommand::Task(TaskCommand::List) => {
    let tasks = state.session_manager.list_background_tasks(session_id).await;
    if tasks.is_empty() {
        "No background tasks.".to_string()
    } else {
        tasks.iter().map(render_task_line).collect::<Vec<_>>().join("\n")
    }
}
SlashCommand::Task(TaskCommand::Cancel { id }) => {
    match state.session_manager.cancel_background_task(session_id, &id).await {
        Ok(()) => format!("Cancelled task {id}."),
        Err(e) => format!("Failed to cancel task {id}: {e}"),
    }
}
```

`render_task_line` formats one `BackgroundTaskInfo` as e.g.:
```
task-1 [web_crawl] running   started 2m ago — crawling https://docs.example.com/ -> ./scraped-docs
task-2 [web_crawl] completed 5m ago — 23 pages fetched, 2 failed, 4 skipped -> ./old-docs
```
Relative-time formatting ("2m ago") — reuse whatever helper exists elsewhere in the codebase for
similar output if one exists (check `session.rs`/`slash.rs` for existing `chrono` duration
formatting before writing a new one); otherwise a simple `chrono::Utc::now() - started_at` humanized
duration is fine.

`command_specs()` gets a new entry:
```rust
AvailableCommand::new("task", "Manage background tasks (e.g. web_crawl).").input(
    AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[cancel <id>]")),
),
```

Add `"task"` to the `Workflow Control` group in `HELP_GROUPS` (alongside `nudge`, `cancel`).

### 5. Files touched

1. `crates/drift-core/src/background_task.rs` (new) — `BackgroundTaskInfo`/`BackgroundTaskStatus`.
2. `crates/drift-core/src/session.rs` — new `SessionManager` field + the four methods in section 1;
   re-export the new module's types from `crates/drift-core/src/lib.rs` alongside existing
   `session`/`plan` re-exports.
3. `crates/drift-tools/src/lib.rs` — `WEB_CRAWL_TOOL_NAME` constant, `is_special_tool` update.
4. `crates/drift-tools/src/tools/web.rs` — `max_depth`/`max_pages` become `Option<u32>` with no
   default; remove now-unused `DEFAULT_MAX_DEPTH`/`DEFAULT_MAX_PAGES` constants and update
   `parameters_schema()` description text. **Do not** touch the crawl algorithm itself (link
   extraction, path mapping, SSRF guard, HTML→Markdown) — only the depth/page-count default
   handling changes.
5. `crates/drift/src/acp_server.rs` — `execute_special_tool` new arm, `spawn_web_crawl`,
   `parse_web_crawl` (or inline parsing — implementer's call whether a separate parse function like
   `parse_schedule_wakeup` pulls its weight here given `web_crawl`'s simpler argument shape).
6. `crates/drift/src/slash.rs` — `TaskCommand`, `SlashCommand::Task`, `parse_slash`/`dispatch`/
   `command_specs`/`HELP_GROUPS` updates, `render_task_line` helper.
7. `USAGE.md` — update the `web_crawl` parameters subsection (unlimited defaults, async behavior:
   returns a task id immediately, results appended to history when done) and add a `/task` entry
   to whatever section documents `/nudge`/`/cancel`/other slash commands.
8. Tests:
   - `drift-core`: unit tests for `register_background_task`/`complete_background_task`/
     `list_background_tasks`/`cancel_background_task` (registration returns a usable id, listing
     reflects status transitions, cancelling an unknown/already-finished id errors, cancelling a
     running one flips its status and fires the token).
   - `drift-tools`: update/extend the existing `web_crawl` tests in `web.rs` for the
     `Option<u32>`-with-no-default behavior (a crawl with neither `max_depth` nor `max_pages` set
     should still terminate on a small fixture site once links are exhausted — the existing
     `test_web_crawl_small_site_smoke` test's `max_depth: 0, max_pages: 1` already doesn't
     exercise the "no cap" path directly, so keep it and add a case that omits both fields against
     a link-free page to confirm the omitted-field path still parses and runs correctly without
     needing network-heavy exhaustive-crawl assertions).
   - `drift` (`acp_server.rs`): unit tests for `parse_slash("/task")`, `parse_slash("/task cancel
     x")`, `parse_slash("/task cancel")` (usage error), and — following the existing
     `schedule_wakeup_special_tool_returns_scheduled_immediately_without_blocking` test's pattern —
     a test asserting the `web_crawl` special-tool call returns immediately with a `task_id` rather
     than blocking on the crawl.

## Verification checklist for the implementer

- `cargo check -p drift-core -p drift-tools -p drift` — clean.
- `cargo clippy -p drift-core -p drift-tools -p drift --all-targets -- -D warnings` — clean.
- `cargo test -p drift-core -p drift-tools -p drift` — all passing, including the new tests listed
  in section 5. Use an isolated `CARGO_TARGET_DIR` if the build machine has concurrent sessions
  contending for the shared `target/` lock (this has caused spurious kills/timeouts before).
- Manual/functional check if network access is available: invoke `web_crawl` on a small real site
  with no `max_depth`/`max_pages` set, confirm (a) the tool call returns immediately with a
  `task_id`, (b) `/task` shows it as `running`, (c) once finished `/task` shows `completed` with a
  summary, and (d) the session's message history gained a `[background task ...]` user message —
  check via whatever debug/inspection path is convenient (e.g. `/recent`).
- Do NOT commit — leave changes staged/unstaged for the parent session to review.
