# Drift Usage Guide

Drift is a composable AI agent framework in Rust. It speaks the Agent Client Protocol (ACP), runs YAML-defined agent workflows, executes Drift Script (a JavaScript-like DSL with AI primitives), and manages MCP tool servers — all from a single binary.

## Quick Start

```bash
# Build
cargo build --release

# Start the agent server (OpenAI by default)
drift serve

# Use Anthropic instead
drift serve --provider anthropic --model claude-sonnet-4-6

# Run a script
drift run ./scripts/hello.drift

# List available workflows
drift loops --list

# Run a specific workflow
drift loops --run coding
```

**API keys** are read from environment variables:
- `OPENAI_API_KEY` for OpenAI
- `ANTHROPIC_API_KEY` for Anthropic
- `DEEPSEEK_API_KEY` for DeepSeek
- `DASHSCOPE_API_KEY` for Alibaba Cloud (Qwen)
- `LLAMA_API_KEY` for Ollama-compatible endpoints

## CLI Reference

```
drift [--log-level <LEVEL>] [COMMAND]

Commands:
  serve     Start the ACP agent server (default command)
  loops     List and run YAML workflows
  mcp       Manage MCP server configurations
  run       Execute a Drift Script file (.drift)
  session   Export session trajectories
  keygen    Generate Ed25519 signing keys
  sign      Sign a Drift Script file
```

### Global Flag

| Flag | Default | Values |
|------|---------|--------|
| `--log-level` | `info` | `trace`, `debug`, `info`, `warn`, `error` |

### `drift serve` — Start the Agent Server

```
drift serve [OPTIONS]
```

| Option | Default | Description |
|--------|---------|-------------|
| `--provider` | `openai` | `openai`, `anthropic`, `deepseek`, `llama` |
| `--model` | `gpt-4o` | Model identifier |
| `--api-key` | env var | Override API key |
| `--base-url` | — | Custom API base URL |
| `--loop` | `default` | Workflow to use for each session |
| `--agent` | `coding` | Active agent (system prompt) for the session |

The server communicates over stdio using the [Agent Client Protocol](https://github.com/agentclientprotocol). Connect any ACP-compatible client to its stdin/stdout.

## Agents

An *agent* is a named system prompt that gives drift its persona. Four are built in:

- `coding` (default) — language-neutral software-engineering assistant tuned for drift's tools.
- `coding-rust` — `coding` plus Rust and cargo guidance (compiler errors, clippy, cargo workflow).
- `coding-drift` — `coding-rust` plus this workspace's own layout and conventions.
- `general` — general-purpose assistant.

Every request resends the system prompt, so a session that does not need the Rust or repository
material is cheaper on the neutral `coding` agent.

Select the active agent for a session:

```bash
drift acp --agent general
```

Resolution order: `--agent` flag → `default_agent` in `~/.drift/config.yaml` → built-in `coding`.

```yaml
# ~/.drift/config.yaml
default_agent: general
```

### Custom agents

Define your own agents as Markdown files with YAML frontmatter (the same format as
Claude Code subagents). drift uses the `name` and the Markdown body (the system
prompt); `description`, `tools`, and `model` are accepted but currently ignored.

```markdown
---
name: reviewer
description: Strict code reviewer
---
You are a meticulous code reviewer. Focus on correctness, security, and clarity.
```

drift discovers agent files from these locations (highest precedence first):

1. `./.agents/*.md` (project, vendor-neutral)
2. `./.claude/agents/*.md` (project, Claude Code)
3. `~/.agents/*.md` (user, vendor-neutral)
4. `~/.claude/agents/*.md` (user, Claude Code)
5. Built-in (`coding`, `coding-rust`, `coding-drift`, `general`)

When two files share a `name`, the higher-precedence location wins; a user file
named `coding` overrides the built-in. Selecting an agent that does not exist is a
startup error that lists the available names.

### `drift run` — Execute a Drift Script

```
drift run [OPTIONS] <SCRIPT.drift|NAME>

Options:
  --check           Parse and validate only, do not execute
  --list            List all .drift files (local + global)
  --provider        Provider for AI primitives (default: openai)
  --model           Model name (default: gpt-4o)
  --env KEY=VALUE   Environment variable for process.env (repeatable)
  --allow-untrusted Skip script signature verification
```

The `<SCRIPT>` argument is resolved in this order:

1. **Exact path** — absolute or relative to the current directory
2. **Global by name** — `~/.drift/scripts/<name>`
3. **Global with extension** — `~/.drift/scripts/<name>.drift` (auto-appended)

This means you can run globally installed scripts by name without specifying the full path.

**Examples:**

```bash
# Run a script by path (anywhere on disk)
drift run ./tools/analyze.drift

# Run a global script by name (looked up in ~/.drift/scripts/)
drift run hello           # resolves to ~/.drift/scripts/hello or ~/.drift/scripts/hello.drift

# Run a global script in a subdirectory
drift run utils/helper    # resolves to ~/.drift/scripts/utils/helper.drift

# Validate syntax without running
drift run --check ./tools/analyze.drift

# Discover all scripts (local CWD + global ~/.drift/scripts/)
drift run --list

# Pass environment variables
drift run --env API_URL=https://api.example.com ./deploy.drift

# Run with a different model
drift run --provider anthropic --model claude-sonnet-4-6 ./research.drift
```

### `drift loops` — Workflow Management

```
drift loops [OPTIONS]

Options:
  --list             List all available workflows
  --run <NAME>       Execute a specific workflow
  --loops-dir <DIR>  Custom workflows directory
  --provider <TYPE>  Provider override
  --model <NAME>     Model override
  --api-key <KEY>    API key override
```

### `drift mcp` — MCP Server Management

```
drift mcp add <NAME> --transport stdio --command <CMD> [--args ...]
drift mcp add <NAME> --transport http --url <URL>
drift mcp remove <NAME>
drift mcp list
drift mcp show <NAME>
drift mcp enable <NAME>
drift mcp disable <NAME>
drift mcp tools <NAME>

# --global applies to ~/.drift/mcp.yaml instead of .drift/mcp.yaml
```

**Examples:**

```bash
# Add a stdio-based MCP server
drift mcp add filesystem \
  --transport stdio \
  --command npx \
  --args -y @modelcontextprotocol/server-filesystem .

# Add an HTTP-based MCP server
drift mcp add my-api \
  --transport http \
  --url https://mcp.example.com/api

# List tools exposed by a server
drift mcp tools filesystem

# Enable/disable globally
drift mcp enable filesystem --global
```

MCP servers configured this way auto-connect when `drift serve` starts.

### `drift session export` — Export Trajectories

```
drift session export [OPTIONS] <SESSION_ID>

Options:
  --format <FMT>   jsonl (default) or md / markdown
  --project <NAME> Project name (defaults to CWD basename)
  -o, --output     Output file (defaults to stdout)
```

### `drift session list` — List Persisted Sessions

Mirrors the ACP `session/list` method's own scoping rules, from the command
line -- useful for verifying what an ACP client would see without needing a
live client/connection.

```
drift session list [OPTIONS]

Options:
  --cwd <DIR>       Filter to sessions whose own persisted cwd matches
                     exactly. When --project is not also given, this also
                     selects which single project to list from (derived
                     from the CURRENT directory, not from this value).
  --project <NAME>  Scope to this one project's sessions instead of every
                     project on disk. Combines with --cwd as a further
                     filter within it.
```

With **neither** flag given, lists every persisted session across **every**
project folder under `~/.drift/sessions/` -- the same "list everything"
result an ACP client gets from an unfiltered `session/list`. Giving either
flag narrows to one specific project's sessions. Output is one line per
session (id, project, title, cwd, message count, last-activity timestamp),
followed by a total count.

```bash
# Every session, across every project you've ever used drift in
drift session list

# Only this project's sessions (derived from the current directory)
drift session list --cwd "$(pwd)"

# A specific project by its on-disk name
drift session list --project my-project
```

### `drift keygen` / `drift sign` — Script Signing

```bash
# Generate a signing key pair
drift keygen
# Creates: ~/.drift/keys/drift.key (private)
#          ~/.drift/keys/drift.key.pub (public)

# Sign a script (appends signature as comment)
drift sign ./scripts/my-tool.drift
# Writes: # drift-sig: <base64-signature>

# Trust another developer's key
cp their-key.pub ~/.drift/keys/trusted/

# Run with signature verification (default) or skip it
drift run ./scripts/my-tool.drift               # verifies
drift run --allow-untrusted ./scripts/my-tool.drift  # skips verification
```

## Reliable-agent tools

drift surfaces two extra tools to the LLM to make multi-step work more reliable.

### `ask_user`

When a decision is ambiguous or needs information only you have, the agent can
ask a clarifying question with 2-4 options. In an interactive ACP client (e.g.
Zed) this appears as a permission-style prompt; the option you pick is returned
to the model. In a non-interactive context the model is told no user is
available and proceeds with its best judgment.

### `plan`

The agent maintains an ordered, per-session task plan persisted to
`plan.jsonl` in the session directory. Operations:

- `add` — create an item (optional explicit `order`).
- `update` — change an item's `content`, `order`, or `status`
  (`open` / `in_progress` / `closed`).
- `close` — mark an item done.
- `list` — read the current plan.

The plan survives session restart.

### Plan lifecycle hooks

- **New-task continue/clear:** when a fresh prompt arrives and a prior turn
  left unclosed plan items, drift asks once whether to *Continue* working on
  them or *Clear* the plan.
- **Plan-only auto-continue:** a response whose only tool call is `plan`
  (it created or updated items but did no other work) never ends the turn —
  drift re-queries the model so it proceeds to execute the plan.
- **No-progress nudge:** if the model ends a turn with no tool calls while the
  plan still has open items, drift nudges it to close/update those items or
  keep working, and re-queries. This repeats on each no-progress turn until the
  plan has no open items or the per-turn iteration limit is reached, at which
  point the turn ends and the unclosed items carry over to the next prompt.

### Slash Commands

Typed as a prompt starting with `/`, these run against the session directly
instead of going to the LLM: `/compact`, `/recent`, `/mark`/`/unmark`,
`/memory`, `/nudge`, `/cancel`, `/task`, `/input`, `/plan`, `/metadata`, and
`/help` (lists all of them).

**`/metadata`** shows metadata for the current session -- title, cwd,
created-at/last-activity/last-user-message timestamps, message count,
effective permission mode, token usage, the model this session actually
generates with, and the last 4 characters of its active API key
(`apiKeySuffix`, e.g. `"...9f2c"` -- never the full key, just enough to
tell which credential is in use). Model and API key suffix reflect this
session's own `_cc.leafai/provider/set` override if one was installed, otherwise the
server's startup default -- see `_cc.leafai/provider/set` below. Same data
`session/load` and `session/resume` attach via `_meta`, just available
mid-session too. JSON in ACP mode, a rendered Markdown key/value list in
chat mode.

### `_cc.leafai/provider/set` (ACP extension)

Switches a *single session's* LLM provider/model/credential at runtime,
without restarting the process or affecting any other session. This is an
ACP extension method (not a slash command), sent as a raw JSON-RPC request. Like
all of drift's own methods its name starts with `_cc.leafai/`, because ACP
reserves names without a leading underscore for itself:

```json
{
  "method": "_cc.leafai/provider/set",
  "params": {
    "sessionId": "<the session to switch>",
    "providerType": "anthropic",
    "model": "claude-sonnet-4-5",
    "apiKey": "sk-ant-...",
    "authType": "bearer",
    "baseUrl": "https://api.anthropic.com/v1",
    "headers": { "X-Custom": "value" }
  }
}
```

`sessionId` is required, exactly like `session/prompt`'s own `sessionId` --
`_cc.leafai/provider/set` only ever affects the session it names. A session with no
`_cc.leafai/provider/set` override keeps generating with the server's startup default
provider; installing one for a session replaces its previous override (if
any) entirely, and takes effect starting with that session's next turn.
`authType`, `baseUrl`, and `headers` are optional -- see field docs on
`ProviderSetParams` for defaults and validation rules (any absolute
http(s) `baseUrl` is accepted verbatim).

**`/task`** manages background tasks — `web_crawl` (see below) and `shell_exec`,
`script_exec` and `code_exec` calls made with `background: true` (see
[Background runs](#background-runs)). Any future async tool can register into
the same table.

- `/task` — lists every background task for this session (running and
  finished), oldest first, e.g.:
  ```
  task-1 [web_crawl] running   started 2m ago — crawling https://docs.example.com/ -> ./scraped-docs
  task-2 [web_crawl] completed 5m ago — 23 pages fetched, 2 failed, 4 skipped -> ./old-docs
  ```
- `/task cancel <id>` — cancels a running task by id. For a background
  command or script, cancelling kills it (a command's whole process group, so
  its subprocesses too). For `web_crawl` it is best-effort: it stops the task
  from being waited on and reports its outcome, but does not forcibly interrupt
  an in-flight page fetch or file write already underway.

**`/input`** lets a process stand in for the keyboard: `/input <cmd> [argv...]`
starts the command (not through a shell; quote with `'...'` or `"..."`) and
reads its standard output as your input.

- Text is **shown as it arrives**, as part of your message, but only a **newline
  sends it**. Each completed line interrupts the turn in flight, exactly as a
  new prompt would, and starts a new turn. Lines printed within 100 ms of each
  other are one message, so a burst interrupts once. Blank lines are ignored.
- Lines are plain text. They are never read as `/commands`, `!escapes` or plugin
  invocations, so what a process prints cannot run anything.
- If the output ends in the middle of a line, that text was shown but is not
  sent, and you are told so.
- A command that cannot start (not found, not executable) or that dies at once
  is answered with the reason, its exit code and the end of its stderr. One
  that ends later says how it ended.
- `/input` with no argument lists the sources; `/input stop [<id>|<cmd>]` stops
  one (or all). Starting a command line that is already running does nothing
  and says which task it is.
- A source is a background task of kind `input`: it counts toward
  `max_background_tasks`, shows in `/task`, can be stopped with `/task cancel`,
  and is killed (its whole process group) when the session closes or drift
  exits. It belongs to the session, not the connection, so it survives a client
  reconnecting. It does not survive drift restarting.
- Like `!`, it is typed by you, so it asks no permission, and a supervisor
  policy with `disable_shell_escape` turns it off. A line is cut at 64 KB.
- Works over ACP (stdio and WebSocket) and in `drift chat`. In chat, the first
  `/input` moves the keyboard to a plain line reader, so line editing and history
  are off for the rest of that run; permission prompts keep working.

### Background runs

`shell_exec`, `script_exec` and `code_exec` take a `background` argument. With
`background: true` the call does not block the turn: it returns
`{"status":"started","task_id":"task-3"}` at once and the work carries on while
the conversation continues. When it ends, its result is added to the
conversation as a message — how it ended (exit code, how long it took, or the
error) and the **end** of its output, at most 8 KB — and the model gets a turn
to react to it, exactly as for a finished `web_crawl`. When the output is longer
the full text is kept in the session's `outputs/` directory and the message
names the file. A command's stdout and stderr are both included; a script's
printed text and returned value are.

```yaml
max_background_tasks: 8     # per session; 0 turns background runs off
```

- **Limit.** A session may have `max_background_tasks` running at once (default
  8). A call over the limit is refused with a message saying how to free a slot
  (`/task cancel <id>`), not queued. `0` refuses every background call and says
  that background runs are off.
- **Time.** The usual `timeout_secs` applies, default 120 seconds, and there is no
  unlimited setting: ask for what the job needs. A foreground `code_exec` is
  held to the default; a background one may be given more. A background script
  keeps its 50-call cap.
- **Permissions** are checked once, when the call is made, as for a foreground
  call: in `ask` mode you are asked at that moment and the answer covers the
  run; in `enforce` mode a command the policy does not allow is refused and never
  starts. A script's own tool calls are checked as they run, as always. The
  worker policy can still forbid the tool outright.
- **Ending.** A background task is stopped, and its processes killed, when you
  cancel it, when its session is closed or deleted, and when drift exits (the
  client closing the channel, SIGTERM, SIGINT). It does not survive a restart; a
  command that must outlive drift should be started some other way. Killing
  drift with SIGKILL cannot be intercepted, so a command it started may be left
  running.
- **Not from inside a script.** A `background` flag on a call a `code_exec`
  script makes is ignored: the call runs inline, so a script cannot start
  tasks without bound.
- Only the three tools above support it; the flag is only honoured when it is
  exactly `true`.

## Configuration Files

| File | Purpose | Scope |
|------|---------|-------|
| `.drift/mcp.yaml` | MCP server configs | Per-project |
| `~/.drift/mcp.yaml` | MCP server configs | Global |
| `.drift/loops/<name>/loop.yaml` | Workflow definitions | Per-project |
| `~/.drift/loops/<name>/loop.yaml` | Workflow definitions | Global |
| `~/.drift/memories.yaml` | User memories | Global |
| `~/.drift/projects/<path>/memories.yaml` | Project memories | Per-project |
| `~/.drift/keys/drift.key` | Signing private key | Global |
| `~/.drift/keys/trusted/*.pub` | Trusted public keys | Global |

Project-level configs override global configs. MCP servers are merged by name; workflows are searched project-first.

### Alibaba Cloud (Qwen) and per-provider request options

Alibaba Cloud Model Studio (Bailian / DashScope) serves the Qwen models over an OpenAI-compatible
API. Give a provider `type: aliyun` (`dashscope` and `qwen` mean the same):

```yaml
providers:
  qwen:
    type: aliyun
    model: qwen3.7-plus
    api_key: sk-...                  # or set DASHSCOPE_API_KEY
    region: ap-southeast-1           # empty/unset = mainland China
    workspace_id: llm-xxxxxxxx       # required by every region except us-virginia
    fallback_model: qwen3.8-flash    # asked once if the main model is rate-limited
    stream_include_usage: true
    extra_body:
      enable_thinking: false         # Qwen3 thinking off; any other Qwen field works too
```

| `region` | Endpoint | `workspace_id` |
|---|---|---|
| *(empty)* | `https://dashscope.aliyuncs.com/compatible-mode/v1` | not used |
| `us-virginia` | `https://dashscope-us.aliyuncs.com/compatible-mode/v1` | not used |
| `cn-beijing`, `ap-southeast-1`, `ap-northeast-1` | `https://<workspace_id>.<region>.maas.aliyuncs.com/compatible-mode/v1` | required |

A named region that needs a workspace and has none, or an unknown region, stops startup with a
message that names the fix. The workspace id becomes part of a host name, so anything but letters,
digits and `-` is refused (it would otherwise send the key to another host). An explicit `base_url`
wins over `region`, so a proxy or private endpoint still works.

Three options work on any provider, not just this one:

- **`use_for`** says in a few words what work the provider is meant for. The `delegate` tool lists
  the providers that have it, so that an agent can hand such work to another model:

  ```yaml
  providers:
    opus:  {type: anthropic, model: claude-opus-5-6,  use_for: "design choices, security review"}
    haiku: {type: anthropic, model: claude-haiku-5-5, use_for: "reading logs, collecting facts"}
  ```

  Without a `provider`, a delegation uses the model of the session that starts it. The list is read
  when drift starts.
- **`extra_body`** is a map of extra JSON fields added to the top level of every request body
  (`openai`, `openai-compatible`, `aliyun`, `deepseek` and `llama`/`ollama` providers; the
  Anthropic and ChatGPT clients build their own requests and ignore it). Fields drift sets itself (`model`, `messages`, `tools`,
  `tool_choice`, `stream`, `stream_options`, `max_tokens`, `temperature`, ...) are refused rather
  than silently replaced.
- **`fallback_model`** names a second model on the same endpoint and credential. When the main
  model's request is rejected for lack of capacity (HTTP 429, 408 or 5xx), the same request is made
  once to the fallback and its answer is used; the usage report names the model that answered. It
  is not used for requests the main model rejected as wrong (400, 401, 403, 404, 422), so a bad key
  is never hidden, nor after a streamed answer has begun, so output is never repeated. The choice is
  per request: the next one tries the main model again. It cannot be the main model itself.
  `session/set_model` keeps it, and choosing the fallback itself as the model makes it the main one.

### MCP Server Config (`mcp.yaml`)

```yaml
servers:
  - name: filesystem
    transport: stdio
    command: npx
    args: ["-y", "@modelcontextprotocol/server-filesystem", "."]
    description: "Local filesystem access"
    enabled: true
    env:
      NODE_ENV: production

  - name: remote-api
    transport: http
    url: https://mcp.example.com/api
    auth_header: "Bearer sk-xxx"
    description: "Remote MCP API"
    enabled: true
```

You can also edit this file directly — the `drift mcp` commands are shortcuts.

### Permissions

Tool execution is governed by a permission policy in `~/.drift/config.yaml`. Each
permissioned tool declares the permissions it needs (e.g. `fs:read:/path`,
`shell:exec:git`, `http:fetch:example.com`); the policy decides whether the call
proceeds:

```yaml
permissions:
  allow:
    - "fs:read:/project/*"
  deny:
    - "fs:read:/project/.env"
```

- `deny` always hard-blocks (it wins over `allow`).
- `allow` always hard-allows.
- An absent `permissions:` section means allow-all (backward compatible).
- Patterns support a trailing `*` wildcard.

#### Ask mode

By default (`mode: enforce`, or no `mode:` key) a permission that matches neither
`allow` nor `deny` is **denied**. Set `mode: ask` to instead prompt the connected
ACP client (via `session/request_permission`) for any such gap:

```yaml
permissions:
  mode: ask
  allow:
    - "fs:read:/project/*"
  deny:
    - "fs:read:/project/.env"
```

- `deny` always hard-blocks; `allow` always hard-allows; everything else asks.
- With an empty `allow` list, every permissioned tool prompts.
- "Allow always" / "Reject always" choices are remembered for the **exact**
  permission string for the **current session only** (never written to disk).
- Gaps **deny** when no interactive client can be reached: the CLI `run` path,
  `--stream` mode, a client lacking the capability, a transport error, or a
  cancelled prompt. Ask mode never silently grants.

#### Bypass, plan, and auto-approve modes

Three further modes cover the rest of the space between "always deny a gap"
(`enforce`) and "always interactively ask" (`ask`):

```yaml
permissions:
  mode: bypass        # or: plan | auto_approve
```

- **`bypass`**: skips permission classification entirely -- not even `allow`/
  `deny` patterns are consulted, every call is silently allowed, and
  `session/request_permission` is never sent. Highest risk; intended for
  fully-trusted sandboxes/CI, not for a session a human is watching.
- **`plan`**: lets the model read/inspect freely with **zero interruption** --
  a non-mutating gap (`fs:read`, `http:fetch`, ...) auto-allows without ever
  prompting -- while any *mutating* permission (writing files, running shell
  commands, connecting an MCP server, spawning a sub-agent session) is denied
  outright, also without prompting. An explicit `allow`/`deny` pattern is
  still honored either way; only a genuine gap (matches neither list)
  auto-resolves this way. Mirrors the "plan mode" behavior of tools like
  Claude Code: nothing gates the model until it tries to actually change
  something.
- **`auto_approve`**: behaves like `ask` in that a real
  `session/request_permission` is still sent -- the client can show or log it
  -- but the tool call does **not** wait for the client's answer; drift
  auto-resolves the gap as allowed itself and moves on. This is what
  distinguishes it from `bypass`: the client is still told what happened, it
  just isn't asked to gate on it.

| Mode | Gap resolves to | Client ever prompted? | Blocks on the client's answer? |
|---|---|---|---|
| `enforce` | deny | no | -- |
| `ask` | interactive | yes | yes |
| `bypass` | allow | no | -- |
| `plan` | allow (read-only) / deny (mutating) | no | -- |
| `auto_approve` | allow | yes | no |

#### Switching modes per session

`permissions.mode` in `config.yaml` is only the **default** applied to a
session that hasn't been told otherwise. A connected ACP client can switch an
individual session to any of the five modes at runtime with the
spec-standard `session/set_mode` request:

```json
{"method": "session/set_mode", "params": {"sessionId": "...", "modeId": "plan"}}
```

- The override applies only to that session; the configured default and
  every other session are unaffected.
- It actually changes enforcement for subsequent tool calls in that
  session -- it is not just a persisted display label.
- An unknown `modeId` is rejected with a JSON-RPC `-32602` error rather than
  silently accepted.
- `session/new`, `session/load`, and `session/resume` all advertise the full
  set of five modes and the session's current effective mode via the
  standard `modes` (`SessionModeState`) response field, so a client can
  render a real mode picker instead of hard-coding drift's mode ids.

### Context compaction

Drift keeps a conversation within the model's context window two ways: a
**proactive** check before every turn, and a **reactive** recovery after a
turn is rejected as too long. Both are **on by default**.

**Proactive (pre-emptive):** before each turn's first provider call, drift
compares the previous turn's reported context usage against `context_window`.
At or above `auto_compact_threshold` (default 92%), it compacts immediately,
before sending the turn — mirroring Claude Code's behavior. At or above
`auto_compact_warn_threshold` (default 80%) but below the compact threshold,
drift emits an advisory `AgentThoughtChunk` notice only (no history change) so
a connected client can show the user context is filling up. A failed proactive
compaction is logged and swallowed; the turn proceeds uncompacted, and the
reactive path below remains the safety net if it then overflows.

**Reactive (failure-triggered):** when a turn is actually rejected as "context
too long" (or when proactive compaction is disabled or misses), drift:

1. Keeps the leading system/developer messages and the most recent
   `keep_recent_messages` messages verbatim; tool-call and tool-result pairs are
   kept together and never split across the boundary.
2. Summarizes the older middle of the conversation with the LLM into one concise
   message. The summary is detectable — its user message is prefixed with
   `[drift:compaction-summary v1]` — and a prior summary is folded back in on
   re-compaction so history keeps exactly one.
3. Replaces the summarized messages with that summary in the persisted session,
   emits an `AgentThoughtChunk` notice to the client, and retries the turn.

If the retry still overflows, drift compacts again with a smaller window (halved
each round, floored at 2), up to `max_rounds`. If recovery is impossible or the
summarization call itself fails, the original context-length error is surfaced.

**Summary shape:** by default drift asks the LLM for a `structured` summary — a
fixed outline (primary intent, key technical concepts, files/code touched,
errors and fixes, pending tasks, current work/next step) modeled on Claude
Code's compaction summary, so a compacted session stays actionable for
continuing engineering work. Set `summary_style: prose` for a free-form
summary instead.

Compaction settings have a **global default** (top-level `compaction:` in
`~/.drift/config.yaml`) and an optional **per-provider override** (any subset
of the same keys under that provider's own `compaction:` block); an unset key
in a provider's override inherits the global value. See API.md for the full
key table. To opt out and surface the raw error instead:

```yaml
compaction:
  auto_compact_threshold: 0.9   # global default for all providers

providers:
  minimax:
    type: anthropic-compatible
    compaction:
      enabled: false     # this provider only: disable reactive recovery
      auto_compact: false # and proactive compaction
```

## Hooks

User-defined shell commands that run at lifecycle points, configured in
`.drift/hooks.yaml` (project) and `~/.drift/hooks.yaml` (global); both are
loaded and merged at startup, project entries first. Each event maps to a
list of matcher groups; each group runs its `hooks` commands in parallel
when the matcher matches (matchers apply to the tool name for
`PreToolUse`/`PostToolUse` and are ignored for lifecycle events).

```yaml
# .drift/hooks.yaml
hooks:
  PreToolUse:
    - matcher: "shell_exec"        # literal, "a|b" list, or /regex/
      hooks:
        - command: "my-audit-check.sh"   # receives event JSON on stdin
          timeout: 10                    # seconds; default 20
  UserPromptSubmit:
    - hooks:
        - command: "inject-git-context.sh"
  Stop:
    - hooks:
        - command: "check-plan-complete.sh"
```

Each hook receives the event payload as JSON on stdin (`session_id`, `cwd`,
`hook_event_name`, plus per-event fields) and reports back via exit code
and/or a JSON object on stdout:

| Event | Fires | Can block? | Extras in payload / effect |
|---|---|---|---|
| `PreToolUse` | before each tool call | yes — exit 2 or `{"decision":"deny"}` denies the call; `{"updated_input":{...}}` rewrites its arguments | `tool_name`, `tool_input`, `tool_use_id` |
| `PostToolUse` | after each tool call | no | `tool_response`, `is_error`; `{"additional_context":"..."}` is appended to the result the model sees |
| `UserPromptSubmit` | before a prompt enters history | yes — a deny blocks the turn, the hook's reason is the reply | `prompt`; `additional_context` is appended to the prompt |
| `Stop` | when a turn would end | "don't stop": exit 2's reason is re-queried as a fresh user message | — |
| `SessionStart` / `SessionEnd` | session created/resumed / closed | no (informational) | `source` (`new`/`resume`) / `reason` (`close`/`exit`) |
| `PreCompact` / `PostCompact` | around history compaction | no (informational) | `message_count`, `summarize_count`/`summarized_count`, `keep_recent` |

All events fire in both ACP mode (`drift acp`) and terminal chat mode
(`drift chat`). Hook failures and timeouts are logged and treated as
non-blocking (`Stop`/deny contracts excepted); a hook that hangs is killed
at its timeout.

## Workflows

Workflows are YAML files that define multi-step agent loops. Each step has a type, configuration, and transition rules that route to the next step.

### Workflow Structure

```yaml
name: my-workflow
description: "What this workflow does"
globals:
  tools: [file_read, file_write, shell_exec]  # tool whitelist
  max_tool_iterations: 20                      # default: 5
  timeout_seconds: 300                         # per-step timeout
steps:
  - id: step-1
    type: initialize
    config:
      goal: "Complete the assigned task"
      system_prompt: "You are a helpful assistant."
    transitions:
      - condition: on_complete
        next: step-2

  - id: step-2
    type: agent_turn
    config:
      prompt: "Summarize the current state."
      max_tool_iterations: 10
    transitions:
      - condition: on_success
        next: step-3
      - condition: on_failure
        next: end

  - id: step-3
    type: evaluate
    config:
      goal_check_prompt: "Has the goal been met?"
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: step-2
```

### Step Types

| Type | Purpose | Key Config |
|------|---------|------------|
| `initialize` | Set goal and system prompt | `goal`, `system_prompt` |
| `agent_turn` | LLM interaction with tools | `prompt`, `tools`, `max_tool_iterations` |
| `shell_command` | Run a shell command | `command`, `args`, `cwd` |
| `http_call` | Make an HTTP request | `url`, `method`, `headers`, `body` |
| `mcp_call` | Call a tool on an MCP server | `tool_name`, `arguments` |
| `acp_session` | Spawn an ACP sub-session | `prompt`, `system_prompt` |
| `evaluate` | Check if the goal is met | `goal_check_prompt` |

### Transition Conditions

Transitions are evaluated in order — the first match wins.

| Condition | Matches when |
|-----------|-------------|
| `on_complete` | Step finished (always) |
| `on_success` | `output.success == true` |
| `on_failure` | `output.success == false` |
| `on_timeout` | Output contains "timeout" |
| `terminated` | Goal-met signal or output contains "complete"/"finished" |
| `continue` | Always (catch-all, use last) |
| `field == value` | Exact field match on step output data |
| `/regex/` | Regex match against output text |

### Built-in Workflows

Drift ships with example workflows in `.drift/loops/`:

| Workflow | Purpose |
|----------|---------|
| `default` | Generic 3-step: initialize → agent → evaluate |
| `coding` | Code generation: init → approach → tests → evaluate |
| `research` | Research: init → learned → needs → evaluate |
| `aia-pm` | PM orchestration: init → glance → delegate → verify → record → evaluate |
| `trae-delegate` | Trae CN delegation loop with session monitoring |

**Load a custom workflow:**

```bash
# Put your workflow here
cp my-workflow.yaml .drift/loops/my-workflow/loop.yaml

# Run it
drift loops --run my-workflow
```

## Drift Script

Drift Script is a JavaScript-like DSL with first-class AI primitives. Files use the `.drift` extension.

### Language Basics

```javascript
// Variables
let counter = 0;
const name = "Drift";

// Functions (sync and async)
function add(a, b) {
    return a + b;
}

async function fetchData(url) {
    const result = await http.get(url);
    return result.body;
}

// Control flow
if (counter < 10) {
    counter = counter + 1;
}

while (counter < 5) {
    counter = counter + 1;
}

for (const item of [1, 2, 3]) {
    console.log(item);
}

// Try/catch
try {
    const data = fs.read("/nonexistent");
} catch (e) {
    console.error("File not found");
}

// Template literals
const greeting = `Hello, ${name}!`;
```

### Standard Library (B1)

**File system (`fs`):**

```javascript
const content = fs.read("./config.json");
fs.write("./output.txt", "generated content");
fs.append("./log.txt", "new entry\n");
fs.copy("./src.txt", "./dest.txt");
fs.move("./old.txt", "./new.txt");
fs.delete("./temp.txt");
const exists = fs.exists("./file.txt");        // boolean
const info = fs.info("./file.txt");            // { size, modified, ... }
const files = fs.glob("**/*.rs");              // string[]
const matches = fs.grep("TODO", "./src/");     // { file, line, text }[]
const lines = fs.readLines("./data.csv");      // string[]
```

**Shell (`shell`):**

```javascript
const result = shell.exec("git status");
// { stdout: "...", stderr: "...", code: 0 }
```

**HTTP (`http`):**

```javascript
const res = http.get("https://api.example.com/data");
// { status: 200, headers: {...}, body: "..." }

const res = http.post("https://api.example.com/submit");
const res = http.fetch("https://api.example.com/data", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ key: "value" })
});
```

**Process (`process`):**

```javascript
// Get current working directory
const dir = process.cwd();      // { cwd: "/path/to/current" }

// Change working directory — all relative paths in tools/stdlib follow this
process.chdir("/tmp/workspace");

// Access script arguments and environment
const args = process.args;      // string[]
const home = process.env.HOME;  // string
```

**Object (`Object`):**

```javascript
const keys = Object.keys({ a: 1, b: 2 });         // ["a", "b"]
const vals = Object.values({ a: 1, b: 2 });        // [1, 2]
const entries = Object.entries({ a: 1, b: 2 });    // [{ key: "a", value: 1 }, { key: "b", value: 2 }]
```

Bracket indexing (`obj["key"]`) works for objects too — returns `Undefined` for missing keys rather than throwing.

**Logging (`console` / `log`):**

```javascript
console.log("Info message");
console.error("Error message");
log.info("Structured log");
log.warn("Warning");
log.error("Error");
log.debug("Debug detail");
```

### AI Primitives (B2)

These require a running agent or provider context. The `llm` object is the primary AI interface.

| Method | Returns | Description |
|--------|---------|-------------|
| `llm.chat(messages)` | `{ text, finished, tool_calls }` | Single-turn text generation |
| `llm.stream(messages)` | `{ text, chunks }` | Streaming generation with character chunks |
| `llm.structured(prompt, schema?)` | `{ data, raw, schema? }` | JSON-structured output via system prompt injection |
| `llm.embed(texts)` | `{ embeddings, model, dimensions }` | Embedding vectors (hash-based mock) |
| `llm.countTokens(messages)` | `{ total, per_message }` | Rough token count estimate |
| `llm.conversation()` | `Conversation` | Stateful multi-turn chat with tool-calling support |

```javascript
// Simple chat
const reply = await llm.chat([
    { role: "system", content: "You are helpful." },
    { role: "user", content: "Explain Rust ownership." }
]);
console.log(reply.text);

// Structured output (JSON schema)
const parsed = await llm.structured(
    "Extract name and age from: Alice is 30 years old.",
    { type: "object", properties: { name: { type: "string" }, age: { type: "number" } } }
);
// parsed.data.name === "Alice"

// Stateful conversation with tool calling (see Tools section below)
const conv = llm.conversation();
const result = conv.send(
    [{ role: "user", content: "Read Cargo.toml and list the dependencies" }],
    ["file_read"]
);

// MCP tool calls
const tools = mcp.listTools();
const result = await mcp.call("server__tool", { arg: "value" });
// Returns: { success: true, result: { ... } }

// ACP sub-sessions
const session = await acp.create("Refactor this module for better performance");

// Workflow execution
await workflow.run("coding");

// Object properties
const obj = { a: 1, b: 2 };
obj["a"];         // 1 — bracket indexing works for objects
Object.keys(obj);   // ["a", "b"]
Object.values(obj); // [1, 2]
```

### Script Metadata

Scripts can export a `config` object used by `drift run --list`:

```javascript
export const config = {
    description: "Analyzes a codebase and generates a summary report",
    version: "1.0.0",
};
```

### Imports

```javascript
import { helper } from "./utils.drift";
import { format as fmt } from "../lib/formatting.drift";

const result = helper();
const text = fmt("hello");
```

### Script Signing

```bash
# Generate keys (once)
drift keygen

# Sign a script
drift sign ./tools/my-tool.drift

# Verify and run (default behavior)
drift run ./tools/my-tool.drift

# Skip verification (development only)
drift run --allow-untrusted ./tools/my-tool.drift
```

### Memory

Drift provides persistent memory scoped to user (cross-project) and project levels. Memories are stored as YAML files and auto-injected as system context before each LLM call.

**User memory** (`~/.drift/memories.yaml`):

```javascript
// Add memories that persist across all projects
memory.user.add("User prefers concise answers with code examples");
memory.user.add("User works in Pacific timezone");

// List, get, update, delete
const all = memory.user.list();
const entry = memory.user.get("some-uuid");
memory.user.update("some-uuid", "Updated content");
memory.user.delete("some-uuid");
```

**Project memory** (`~/.drift/projects/<sanitized-path>/memories.yaml`):

```javascript
// Project-scoped memories — only loaded for this project
memory.project.add("This project uses Rust edition 2024");
memory.project.add("The main entry point is crates/drift/src/main.rs");
```

| Memory method | Signature | Description |
|---------------|-----------|-------------|
| `add` | `(content)` | Add a new memory entry, returns `{ success, id }` |
| `list` | `()` | List all entries as `[{ id, content, timestamp }]` |
| `get` | `(id)` | Get a single entry by id |
| `update` | `(id, content)` | Update an entry's content |
| `delete` | `(id)` | Delete an entry |

Memories are deduplicated across user and project scopes before injection — if the same content appears in both, it's only included once.

### Tools

Drift has three tool systems that serve different purposes. Understanding how they connect is key to building effective agents.

### Architecture

```
┌─ Drift Script ─────────────────────────────────────────────┐
│                                                            │
│  extensions.tool.register()   ──>  ToolRegistry <──┐       │
│  mcp.call()                   ──>  McpClient       │       │
│  llm.conversation().send()    ──>  provider ───────┘       │
│                                                            │
└────────────────────────────────────────────────────────────┘
```

- **ToolRegistry** — Rust-native tools (`file_read`, `shell_exec`, etc.) plus script-registered tools
- **McpClient** — external MCP server processes (stdio or HTTP)
- **Provider** — the LLM (OpenAI, Anthropic, etc.) that decides *which* tools to call

### 1. Built-in Agent Tools

These are registered in the ToolRegistry at build time and available in server/workflow mode:

| Tool | Description |
|------|-------------|
| `file_read` | Read a line range of a file (start_line/end_line required) |
| `file_write` | Write or create a file |
| `file_edit` | Apply a string replacement |
| `file_append` | Append to a file |
| `file_delete` | Delete a file |
| `file_copy` | Copy a file |
| `file_move` | Move or rename a file |
| `file_exists` | Check if a file exists |
| `file_info` | Get file metadata |
| `file_glob` | Match files by glob pattern |
| `file_grep` | Search file contents with regex |
| `file_search` | Full-text search across files |
| `directory_list` | List directory contents |
| `directory_create` | Create a directory |
| `shell_exec` | Execute a shell command |
| `web_fetch` | Fetch a URL (optional `headless: true` loads it in a real headless Chrome instance and returns the rendered visible text instead of the raw HTTP body; optional `user_agent` overrides the browser's UA in headless mode, defaulting to a realistic desktop Chrome UA) |
| `web_download` | Download a file from URL |
| `web_crawl` | Crawl a website from a start URL, following same-host links to a depth limit, and mirror the URL path structure onto a local destination directory |

Tool access can be restricted per-workflow via `globals.tools` in the loop YAML.

**`file_read` parameters:**

`file_read` requires both `start_line` and `end_line` (1-based, inclusive) to prevent reading entire files into context:

```json
{ "path": "src/main.rs", "start_line": 1, "end_line": 50 }
```

Returns `{ path, content, total_lines, start_line, end_line }`. If `end_line` exceeds the file length, it is clamped to the last line.

**`web_crawl` parameters:**

```json
{
  "url": "https://docs.example.com/guide/",
  "destination": "./scraped-docs",
  "max_depth": 2,
  "max_pages": 50,
  "same_host_only": true,
  "to_markdown": false,
  "rate_limit_ms": 300
}
```

| Field | Required | Default | Notes |
|---|---|---|---|
| `url` | yes | — | Starting URL to crawl from. |
| `destination` | yes | — | Local directory the file tree is written under. Created if absent. |
| `max_depth` | no | unlimited | Link-hop limit from the start page (0 = only the start page itself). Omit for no cap — the crawl follows links until none remain, or until stopped with `/task cancel`. |
| `max_pages` | no | unlimited | Hard cap on total pages fetched, regardless of depth. Omit for no cap — see `/task cancel` below. |
| `same_host_only` | no | `true` | Only follow links whose host matches the start URL's host (a `www.` prefix is ignored when comparing hosts). |
| `to_markdown` | no | `false` | Convert each fetched HTML page to Markdown before writing; other content (CSS, images, etc.) is always written as-is. |
| `rate_limit_ms` | no | `300` | Delay between successive page fetches, in milliseconds. |

The site's URL path structure is mirrored onto `destination` (e.g. `https://host/guide/intro` →
`guide/intro.md` when `to_markdown` is true, or `guide/intro.html` otherwise). Like
`web_fetch`/`web_download`, requests to private/loopback/internal addresses are blocked when the
server's `block_private_network` security setting is enabled, and this check applies to every
discovered link, not just the start URL.

`web_crawl` runs **asynchronously**: unlike every other built-in tool, the call returns immediately
with `{ status: "started", task_id, note }` rather than waiting for the crawl to finish — a crawl
with no `max_depth`/`max_pages` cap can run far longer than the per-tool-call timeout applied to
every other tool, so it's dispatched to a detached background task instead of blocking the turn.
Use `/task` to check on it (see below); when it finishes (success, failure, or `/task cancel`), a
one-line `[background task task-N] ...` summary — pages fetched/failed/skipped and the destination,
or the failure/cancellation reason — is silently appended to the conversation's message history.
This does **not** trigger a fresh LLM turn on its own; the model sees the outcome the next time
it's actually queried (e.g. your next message). A human watching the client UI additionally gets an
immediate real-time notification when the crawl completes, independent of when the model next runs.

### 2. LLM-Driven Tool Calling (Conversation)

`llm.conversation()` returns a stateful `Conversation` object that lets the LLM decide which tools to call, executes them, and loops until resolved:

```javascript
const conv = llm.conversation();

// Send messages with a tool whitelist — the LLM picks tools from this list
const result = conv.send(
    [{ role: "user", content: "Find all TODO comments in the Rust source files" }],
    ["file_glob", "file_read", "file_grep"]
);
// result: { text, finished, tool_calls, iterations }

// Continue the conversation — history is preserved
const followup = conv.send(
    [{ role: "user", content: "Now summarize them by category" }],
    ["file_read"]
);

// Inspect full conversation history
const history = conv.history();

// Manually append to history
conv.append("system", "New context here");

// Reset
conv.clear();
```

| Conversation method | Returns | Description |
|---------------------|---------|-------------|
| `.send(messages, tools?)` | `{ text, finished, tool_calls, iterations, compacted }` | Sends messages, resolving tools by name from the ToolRegistry. Runs a multi-turn tool-calling loop (max 10 iterations by default). Returns `compacted: true` if auto-compaction triggered. |
| `.append(role, content, opts?)` | `{ success }` | Appends a message to conversation history. `opts.compactable` (default `true`) controls whether compaction can remove this message. |
| `.history()` | `Message[]` | Returns the full message history. |
| `.messages()` | `Message[]` | Returns messages with `id`, `role`, `content`, `compactable`, `timestamp` fields. |
| `.clear()` | `{ success }` | Clears conversation history. |
| `.markUncompactable(id)` | `{ success }` | Marks a message as uncompactable — it will never be removed by compaction. |
| `.markCompactable(id)` | `{ success }` | Reverses markUncompactable — allows compaction to remove the message. |
| `.compact(opts)` | `{ compacted }` | Compacts history. Keeps uncompactable messages, system messages (if `keepSystem: true`), and the most recent `keepRecent` messages (default 10). Returns count of messages compacted. |
| `.contextUsage()` | `{ messageCount, estimatedTokens }` | Returns current context usage statistics (4 chars ≈ 1 token). |
| `.setContextLimit(n)` | `{ success }` | Sets auto-compaction threshold. When `estimatedTokens > n`, `send()` automatically compacts before the LLM call. |

**Key difference**: `llm.chat()` is single-turn — the LLM responds once and stops. `llm.conversation().send()` is multi-turn — the LLM can request tool calls, the system executes them, feeds results back, and repeats until the LLM produces a final text response.

### 3. Direct MCP Tool Calls

Call MCP tools directly from scripts without involving the LLM. Useful for deterministic operations:

```javascript
// List all tools across connected MCP servers
const tools = mcp.listTools();

// Call a tool by "server__tool" name
const result = await mcp.call("filesystem__read_file", { path: "/tmp/data.json" });
	// Returns: { success: true, result: { content: "..." } }

// Manage connections
mcp.connect("my-server", "https://mcp.example.com/api");     // HTTP
mcp.connect("local-tool", "npx", ["-y", "@scope/package"]);  // stdio
mcp.disconnect("my-server");
mcp.disconnectAll();
```

| MCP method | Description |
|------------|-------------|
| `mcp.listServers()` | List connected server names |
| `mcp.listTools()` | List all tools across all servers |
| `mcp.call(name, args)` | Execute a tool by `"server__tool"` name |
| `mcp.connect(name, url)` | Connect HTTP-based MCP server |
| `mcp.connect(name, command, args?)` | Connect stdio-based MCP server |
| `mcp.disconnect(name)` | Disconnect a server |
| `mcp.disconnectAll()` | Disconnect all servers |

### 4. Custom Tools (extensions.tool)

Register script-defined functions as tools in the shared ToolRegistry. Once registered, they appear alongside built-in tools for `conversation.send()`:

```javascript
// Register a simple tool
extensions.tool.register("get_weather", (args) => {
    return `Weather for ${args.city}: sunny, 22C`;
});

// Register a tool that uses stdlib
extensions.tool.register("count_lines", (args) => {
    const result = fs.readLines(args.path);
    return `File ${args.path} has ${result.count} lines`;
});

// Now the LLM can use them
const conv = llm.conversation();
conv.send(
    [{ role: "user", content: "What's the weather in Tokyo and how long is Cargo.toml?" }],
    ["get_weather", "count_lines", "file_read"]
);
```

The tool handler receives a single DriftValue argument (the input the LLM passes) and returns a DriftValue. If the function throws, the error becomes the tool result shown to the LLM.

### 5. LLM Middleware (extensions.llm.use)

Intercept requests before they reach the LLM and responses before they return to the script:

```javascript
extensions.llm.use({
    pre_request: (ctx) => {
        // ctx: { provider, model, messages }
        // Append a system instruction to every request
        const systemMsg = { role: "system", content: "Always respond in Chinese." };
        return { ...ctx, messages: [systemMsg, ...ctx.messages] };
    },
    post_response: (ctx) => {
        // ctx: { provider, model, messages, response }
        // Redact sensitive patterns from the LLM output
        const cleaned = ctx.response.replace(/API_KEY_\w+/g, "***");
        return { ...ctx, response: cleaned };
    }
});
```

| Hook | Receives | Must return | Purpose |
|------|----------|-------------|---------|
| `pre_request` | `{ provider, model, messages }` | Modified context | Transform messages before LLM call |
| `post_response` | `{ provider, model, messages, response }` | Modified context | Transform LLM output |

### 6. Custom Providers (extensions.provider)

Register new LLM providers at runtime:

```javascript
extensions.provider.register("my-llm", {
    type: "openai",
    model: "gpt-4o-mini",
    api_key: process.env.MY_API_KEY,
    base_url: "https://api.example.com/v1",
    max_tokens: 4096,
    temperature: 0.7,
});
```

### Quick Reference

| Goal | Use |
|------|-----|
| Simple LLM question | `llm.chat(messages)` |
| LLM that uses tools | `llm.conversation().send(messages, ["tool1", "tool2"])` |
| Direct tool execution (no LLM) | `mcp.call("server__tool", args)` |
| Define a new tool for LLM | `extensions.tool.register("name", handler)` |
| Intercept/modify LLM I/O | `extensions.llm.use({ pre_request, post_response })` |
| Add an LLM provider | `extensions.provider.register("name", config)` |

## Common Patterns

### Pattern: Code Review Bot

```yaml
# .drift/loops/code-review/loop.yaml
name: code-review
description: "Reviews code changes and suggests improvements"
globals:
  tools: [file_read, file_grep, file_glob, shell_exec]
steps:
  - id: init
    type: initialize
    config:
      goal: "Review the staged changes and report issues"
    transitions:
      - condition: on_complete
        next: gather

  - id: gather
    type: shell_command
    config:
      command: git
      args: ["diff", "--staged"]
    transitions:
      - condition: on_success
        next: review
      - condition: on_failure
        next: end

  - id: review
    type: agent_turn
    config:
      prompt: "Review the git diff above. Check for bugs, security issues, and style problems."
    transitions:
      - condition: on_complete
        next: evaluate

  - id: evaluate
    type: evaluate
    config:
      goal_check_prompt: "Has the review been completed?"
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: review
```

### Pattern: Daily Standup Script

```javascript
// standup.drift
export const config = {
    description: "Generates a daily standup summary from git history",
};

const today = shell.exec('git log --since="midnight" --format="%h %s" --author="$(git config user.name)"');
const yesterday = shell.exec('git log --since="yesterday.midnight" --until="midnight" --format="%h %s" --author="$(git config user.name)"');

const prompt = `Generate a standup update from this git activity:

Yesterday:
${yesterday.stdout}

Today (so far):
${today.stdout}

Format: "Yesterday I... Today I... Blockers: none"`;

const standup = await llm.chat([{ role: "user", content: prompt }]);
console.log(standup);
```

### Pattern: Bulk File Processor

```javascript
// process-files.drift
export const config = {
    description: "Process all .md files in a directory",
};

const files = fs.glob("docs/**/*.md");

for (const file of files) {
    const content = fs.read(file);
    // Process each file
    const processed = content.replace(/old-pattern/g, "new-pattern");
    if (processed !== content) {
        fs.write(file, processed);
        console.log(`Updated: ${file}`);
    }
}

console.log(`Processed ${files.length} files`);
```

## Comprehensive Example: Project Analyzer

This is a complete, runnable `.drift` script demonstrating how Drift Script features compose in practice. It scans a project's source files, measures line counts, fetches git history, assesses health via a scoring rubric, calls an LLM for AI analysis, and writes a structured markdown report — all in a single cohesive tool.

```javascript
// Project Analyzer — comprehensive Drift Script example
export const config = {
    description: "Analyzes a project and generates a structured report",
    version: "1.0.0",
};

// ---- Language Feature Demonstrations ----

// 1. Arrow function with expression body
const greet = (name) => `Hello, ${name}!`;

// 2. Closure factory (captures outer variable)
function makeCounter(start) {
    let n = start;
    return () => { n = n + 1; return n; };
}

// 3. Default parameters
function describe(count, noun = "item") {
    if (count === 1) { return `1 ${noun}`; }
    return `${count} ${noun}s`;
}

// 4. Recursive function
function factorial(n) {
    if (n <= 1) { return 1; }
    return n * factorial(n - 1);
}

// 5. Higher-order function (takes function, returns value)
function twice(fn, x) {
    return fn(fn(x));
}

// 6. Arrow function with block body
const isEven = (n) => {
    if (n % 2 === 0) { return true; }
    return false;
};

// ---- Analysis Logic ----

// 7. Count files matching a glob pattern
function countFiles(pattern) {
    let count = 0;
    try {
        const result = fs.glob(pattern);
        const files = result.matches;
        for (const f of files) {
            count = count + 1;
        }
    } catch (e) {
        console.error(`Cannot glob ${pattern}: ${e}`);
    }
    return count;
}

// 8. Count lines across all matching files
function countLines(pattern) {
    let total = 0;
    try {
        const globResult = fs.glob(pattern);
        const files = globResult.matches;
        for (const file of files) {
            try {
                const fileResult = fs.readLines(file);
                const lines = fileResult.lines;
                for (const line of lines) {
                    total = total + 1;
                }
            } catch (e) {
                // Skip unreadable files
            }
        }
    } catch (e) {
        console.error(`Line scan failed: ${e}`);
    }
    return total;
}

// 9. Check if a file exists (ternary operator)
function fileStatus(path) {
    return fs.exists(path) ? "exists" : "missing";
}

// ---- Risk Assessment ----

// 10. Nested if/else with compound assignment
function assessHealth(sourceCount, lineCount, testCount) {
    let score = 100;
    let grade = "F";

    if (sourceCount === 0) {
        score = 0;
        grade = "F";
    } else {
        if (lineCount > 10000) {
            score -= 20;
        } else {
            if (lineCount > 5000) {
                score -= 10;
            }
        }

        if (testCount === 0) {
            score -= 25;
        } else {
            if (testCount < 3) {
                score -= 10;
            }
        }
    }

    if (score < 0) { score = 0; }
    if (score > 100) { score = 100; }

    if (grade === "F") {
        if (sourceCount > 0) {
            if (score >= 80) { grade = "A"; }
            else { if (score >= 60) { grade = "B"; }
            else { if (score >= 40) { grade = "C"; }
            else { grade = "D"; } } }
        }
    }

    return { health_score: score, health_grade: grade };
}

// ---- Report Generation ----

// 11. Build report using template literals
function makeReport(sourceCount, testCount, lineCount, health, gitOutput, aiOutput) {
    const counter = makeCounter(0);
    const n1 = counter();
    const n2 = counter();
    const n3 = counter();

    const r = `# Project Analysis Report

## Summary
- Source files: ${sourceCount}
- Test files: ${testCount}
- Lines scanned: ${lineCount}
- Health: ${health.health_score}/100 (Grade ${health.health_grade})

## Feature Showcase
- Closure counter: ${n1}, ${n2}, ${n3}
- Arrow: ${greet("Drift")}
- Default params: ${describe(3)} | ${describe(1, "file")}
- Recursive 5! = ${factorial(5)}
- Higher-order twice(inc, 3): ${twice((x) => x + 1, 3)}
- isEven(7) = ${isEven(7)}, isEven(8) = ${isEven(8)}
- Type checks: number=${typeof 42}, string=${typeof "hi"}, bool=${typeof true}

## Git Activity
${gitOutput}

## AI Analysis
${aiOutput}
`;
    return r;
}

// ---- Main Orchestration ----

async function main() {
    console.log("=== Drift Project Analyzer ===");

    let outputPath = "health-report.md";

    try {
        // Phase 1: Scan source files
        const sourceCount = countFiles("**/*.rs");
        const testCount = countFiles("**/*test*.rs");
        console.log(`${sourceCount} source files, ${testCount} test files`);

        // Phase 2: Count lines
        const lineCount = countLines("**/*.rs");
        console.log(`${lineCount} lines scanned`);

        // Phase 3: Git history
        let gitOutput = "(no git available)";
        try {
            const gitResult = shell.exec("git log --oneline -5");
            gitOutput = gitResult.stdout;
        } catch (e) {
            console.error(`Git failed: ${e}`);
        }

        // Phase 4: Health assessment
        const health = assessHealth(sourceCount, lineCount, testCount);
        console.log(`Health: ${health.health_score}/100 (${health.health_grade})`);

        // Phase 5: AI analysis (with graceful fallback)
        let aiText = "(AI not configured — set OPENAI_API_KEY or ANTHROPIC_API_KEY)";
        try {
            const aiResult = await llm.chat([
                { role: "system", content: "You analyze codebases. Be concise." },
                { role: "user", content: `Analyze: ${sourceCount} .rs files, ${testCount} tests, ${lineCount} lines, grade ${health.health_grade}.` }
            ]);
            aiText = aiResult.text;
        } catch (e) {
            console.error(`LLM unavailable: ${e}`);
        }

        // Phase 6: Build and write report
        const report = makeReport(sourceCount, testCount, lineCount, health, gitOutput, aiText);
        fs.write(outputPath, report);
    } catch (e) {
        console.error(`Analysis failed: ${e}`);
        outputPath = null;
    } finally {
        if (outputPath !== null) {
            console.log(`Report: ${fileStatus(outputPath)}`);
        }
    }

    return outputPath;
}

// Entry point
const out = await main();
if (out !== null) {
    console.log(`Done: ${out}`);
} else {
    console.log("Failed to generate report.");
}
```

**Sample output** (run inside the drift repo):

```
=== Drift Project Analyzer ===
69 source files, 1 test files
38857 lines scanned
Health: 70/100 (B)
```

The generated `health-report.md` includes the full AI analysis, git history, and a feature showcase section proving every language feature is exercised.

### Feature traceability

| Feature | Where used |
|---------|------------|
| `const` / `let` | `greet`, `isEven`, all counters, `main` locals |
| Arrow function (expression body) | `greet = (name) => ...` |
| Arrow function (block body) | `isEven = (n) => { ... }` |
| Default parameters | `describe(count, noun = "item")` |
| Closure over captured variable | `makeCounter()` returns `() => { n = n + 1 }` |
| Higher-order function | `twice(fn, x)` calls `fn(fn(x))` |
| Recursive function | `factorial(n)` calls `factorial(n - 1)` |
| `if`/`else` chains | `assessHealth()`, `isEven()` |
| Nested `if`/`else` | `assessHealth()` grading logic |
| `for-of` over `fs.glob().matches` | `countFiles()`, `countLines()` |
| `for-of` over `fs.readLines().lines` | `countLines()` |
| Compound assignment (`+=`, `-=`) | `assessHealth()` scoring |
| `===` and `!==` strict equality | `count === 1`, `out !== null` |
| `typeof` operator | `makeReport()` showcase |
| Template literals | `makeReport()`, all `console.log()` calls |
| Ternary operator (`? :`) | `fileStatus()` return expression |
| `try`/`catch` | `countFiles()`, `countLines()`, `main()` inner LLM call |
| `try`/`catch`/`finally` | `main()` top-level orchestration |
| `export const config` | Top of file — `drift run --list` metadata |
| Object creation `{ k: v }` | `assessHealth()` return, `llm.chat` messages |
| Object property access `.prop` | `result.matches`, `aiResult.text`, `gitResult.stdout` |
| `fs.glob` → `.matches` array | `countFiles()`, `countLines()` |
| `fs.readLines` → `.lines` array | `countLines()` |
| `fs.write` | `main()` report output |
| `fs.exists` | `fileStatus()` verification |
| `shell.exec` → `.stdout` | `main()` git history |
| `console.log` / `console.error` | Progress and error reporting throughout |
| `llm.chat` (async AI primitive) | `main()` with graceful API-key fallback |
| `async` function + `await` | `main()` awaits `llm.chat()` |

## Project Layout Conventions

### Project-local

```
my-project/
├── .drift/
│   ├── mcp.yaml       # Project MCP servers
│   └── loops/
│       ├── default/
│       │   └── loop.yaml      # Default workflow
│       └── custom/
│           └── loop.yaml      # Custom workflow
├── scripts/
│   ├── deploy.drift           # Deploy script (run with: drift run ./scripts/deploy.drift)
│   └── analyze.drift          # Analysis script
└── src/
    └── ...
```

### Global (`~/.drift/`)

```
~/.drift/
├── config.yaml                # Provider configuration
├── mcp.yaml           # Global MCP servers
├── memories.yaml              # User memories (cross-project)
├── projects/
│   └── <sanitized-path>/
│       └── memories.yaml      # Project-specific memories
├── keys/
│   ├── drift.key              # Signing private key
│   ├── drift.key.pub          # Default public key
│   └── trusted/               # Trusted third-party public keys
├── loops/                     # Global workflows
│   └── <name>/
│       └── loop.yaml
├── scripts/                   # Global scripts (resolvable by name)
│   ├── hello.drift            #   drift run hello
│   ├── deploy.drift           #   drift run deploy
│   └── utils/
│       └── helper.drift       #   drift run utils/helper
└── sessions/                  # Session persistence
```

## Environment Variables

| Variable | Used by |
|----------|---------|
| `OPENAI_API_KEY` | OpenAI provider |
| `ANTHROPIC_API_KEY` | Anthropic provider |
| `DEEPSEEK_API_KEY` | DeepSeek provider |
| `DASHSCOPE_API_KEY` | Alibaba Cloud (`aliyun`) provider |
| `LLAMA_API_KEY` | Ollama provider |
| `DRIFT_LOOPS_DIR` | Workflow search path (overrides default) |
