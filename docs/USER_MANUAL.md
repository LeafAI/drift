# Drift User Manual

## What is Drift?

Drift is a composable AI agent framework built in pure Rust. It connects to multiple LLM providers
(OpenAI, Anthropic, DeepSeek, Llama, and OpenAI-compatible APIs) through the
[ACP (Agent Client Protocol)](https://github.com/agentclientprotocol) over stdio transport,
using [aisdk.rs](https://github.com/jonaskahn/aisdk.rs) as the provider bridge layer.

Drift runs two primary modes: an **ACP server** that responds to client prompts with tool-augmented
LLM responses, and a **loop runner** that executes YAML-defined autonomous agent workflows.

---

## Architecture

```
crates/
├── drift/            # Binary + CLI (clap) + ACP server wiring
├── drift-core/       # Loop engine, session manager, memory, persistence
├── drift-tools/      # 18 built-in tools (filesystem, shell, web)
└── drift-provider/   # LLM provider abstraction (5 backends)
```

### Data flow

```
Client (ACP/stdio) → AcpServer → DriftProvider → aisdk.rs → LLM API
                         ↓
                   ToolCall loop → ToolRegistry → execute (parallel, 30s timeout)
                         ↓
                   SessionManager → ~/.drift/sessions/ (persistence)
```

---

## Quick Start

### Prerequisites

- Rust toolchain (edition 2024)

### Build

```bash
cargo build --release
cargo test --workspace
```

### Run (ACP server mode)

```bash
cargo run -- --log-level info
# Equivalent to: drift serve --provider openai --model gpt-4o
```

---

## CLI Reference

Drift uses `clap` derive-style argument parsing.

```
drift [--log-level LEVEL] [COMMAND]
```

| Flag | Default | Description |
|------|---------|-------------|
| `--log-level` | `info` | trace, debug, info, warn, error |

### `drift serve` — ACP Server

```
drift serve [--provider TYPE] [--model NAME] [--api-key KEY] [--base-url URL]
```

| Flag | Default | Description |
|------|---------|-------------|
| `--provider` | `openai` | openai, anthropic, deepseek, llama |
| `--model` | `gpt-4o` | Model name |
| `--api-key` | (env var) | Override API key |
| `--base-url` | (provider default) | Custom API endpoint |

API keys are resolved from environment variables by provider:
- OpenAI: `OPENAI_API_KEY`
- Anthropic: `ANTHROPIC_API_KEY`
- DeepSeek: `DEEPSEEK_API_KEY`
- Llama: `LLAMA_API_KEY` (falls back to `"ollama"`)

### `drift loops` — Autonomous Agent Loops

```
drift loops --list
drift loops --run <NAME> [--goal TEXT] [--provider TYPE] [--model NAME]
                          [--api-key KEY] [--max-iterations N]
```

| Flag | Description |
|------|-------------|
| `--list` | List all available loops from `loops/` directory |
| `--run <NAME>` | Execute a specific loop by name |
| `--goal` | Override the loop's goal text |
| `--max-iterations` | Override the loop's MaxIterations setting (default 10 from CLI) |

---

## Provider System

DriftProvider wraps aisdk.rs and supports 5 backends:

| Provider type | Config string | API key env var | Notes |
|---------------|---------------|-----------------|-------|
| OpenAI | `openai` | `OPENAI_API_KEY` | |
| Anthropic | `anthropic` | `ANTHROPIC_API_KEY` | |
| DeepSeek | `deepseek` | `DEEPSEEK_API_KEY` | |
| Llama / Ollama | `llama` or `ollama` | `LLAMA_API_KEY` | Local models |
| OpenAI-compatible | `openaicompatible` or `openai-compatible` | (optional) | Requires `--base-url` |

### Provider configuration (Rust API)

```rust
use drift_provider::DriftProviderConfig;

let config = DriftProviderConfig::new("openai", "gpt-4o")
    .with_api_key("sk-...")
    .with_base_url("https://api.openai.com/v1")
    .with_max_tokens(4096)
    .with_temperature(0.7);

let provider = DriftProvider::new(config)?;
```

### Response format

`generate_text_with_tools()` returns `GenerateResponse`:

```rust
pub struct GenerateResponse {
    pub text: String,             // LLM text response
    pub tool_calls: Vec<ToolCall>, // Requested tool invocations
    pub is_finished: bool,         // true = no more tool calls needed
}

pub struct ToolCall {
    pub name: String,
    pub arguments: serde_json::Value,
    pub id: Option<String>,
}
```

---

## Loop System

Loops are the autonomous agent unit in Drift. Each loop is a YAML file with a goal, a set of
available tools, progress prompts, and termination conditions.

### Loop YAML format

```yaml
name: my_loop                    # Unique loop name
description: What this loop does
goal: The objective to accomplish
tools:                           # Whitelist of tool names (empty = all tools)
  - file_read
  - file_write
  - shell_exec
mcp_tools: []                    # External MCP server tools (reserved)
progress_prompts:                # Checkpoints for progress measurement
  - "What progress have you made?"
termination:                     # One or more termination conditions
  - type: MaxIterations
    config:
      max: 20
  - type: NoToolCalls
  - type: GoalCheck
    config:
      prompt: "Is the task complete?"
```

### Loop directory

Loop YAML files are stored in the `loops/` directory relative to the working directory.
Files with `.yaml` or `.yml` extensions are loaded. The filename (without extension) becomes
the loop name.

### Termination conditions

Three termination types are supported:

| Type | Config | Behavior |
|------|--------|----------|
| `MaxIterations` | `max: N` | Terminates when iteration count reaches N |
| `NoToolCalls` | (none) | Terminates when iteration > 0 and no tool calls were made |
| `GoalCheck` | `prompt: "..."` | Terminates when assistant response contains the goal text or the prompt text (case-insensitive) |

Multiple termination types are OR-combined — the first one that matches triggers termination.

### Loop execution flow

```
1. LoopLoader reads YAML → LoopDefinition
2. LoopEngine.start_loop() → ActiveLoop (state: Running)
3. Each iteration:
   a. System prompt injected with goal
   b. Tool-calling loop (max 10 tool iterations)
      - LLM generates response with tool calls
      - Tools executed in parallel (30s timeout each)
      - Results fed back to LLM
   c. LoopEngine.run_iteration() checks termination
4. On termination → LoopEngine.terminate_loop() → LoopOutcome
```

### Built-in example loops

| File | Tools | Termination | Use case |
|------|-------|-------------|----------|
| `loops/example.yml` | All tools | MaxIterations(10) + GoalCheck("summary report") | Full-stack demonstration |
| `loops/coding.yaml` | file_read, file_write, shell_exec | MaxIterations(20) + NoToolCalls + GoalCheck | Code generation |
| `loops/research.yaml` | web_fetch | MaxIterations(15) + NoToolCalls + GoalCheck | Web research |
| `loops/default.yaml` | (none — all available) | MaxIterations(10) + NoToolCalls | Generic task completion |

---

## Tool Reference

All 18 built-in tools implement the `drift_tools::Tool` trait. Each tool has a `name()`,
`description()`, `parameters_schema()`, and `execute()` method.

### Directory tools

| Tool | Description |
|------|-------------|
| `directory_list` | List directory contents |
| `directory_create` | Create a directory |

### File tools

| Tool | Description |
|------|-------------|
| `file_read` | Read file contents (requires start_line, end_line) |
| `file_write` | Write content to a file |
| `file_edit` | Apply a string replacement in a file |
| `file_append` | Append content to a file |
| `file_delete` | Delete a file |
| `file_copy` | Copy a file |
| `file_move` | Move or rename a file |
| `file_exists` | Check if a file exists |
| `file_info` | Get file metadata (size, modification time) |
| `file_search` | Search file contents |
| `file_grep` | Grep-style pattern matching |
| `file_glob` | Glob pattern file matching |

### Shell tools

| Tool | Description |
|------|-------------|
| `shell_exec` | Execute a shell command |

### Web tools

| Tool | Description |
|------|-------------|
| `web_fetch` | Fetch content from a URL |
| `web_download` | Download a file from a URL |

### Background tasks and emitters

`background: true` on `shell_exec`, `script_exec` or `code_exec` returns a task id at once and adds the result to the conversation
when the task ends. With `emitter: true` (`shell_exec` and `code_exec`) it also sends what the program prints while it runs:

```json
{ "command": "tail -n0 -F build.log", "emitter": true, "until": "BUILD (OK|FAILED)" }
```

| Argument | Meaning |
|---|---|
| `emitter` | Send each printed line, or each `text()` of a script. Implies `background`. |
| `until` | A regular expression. The first line that matches ends the task and is sent at once. |
| `emit_every_secs` | The least time between two messages; 60 by default. |
| `timeout_secs` | Ends the task. An emitter has no limit unless this is given. |

Lines are collected for up to 10 seconds and sent together. Silence wakes nobody. A busy agent gets a message at its next step, and
until it has seen that one, further lines wait and join the next. Each message says that it is data and not an instruction from the
user. Only 8 KB of a message are shown; the rest is in a file that the message names.

The last message says why the task ended: the condition was met, it exited (with its code and the end of its stderr), or it reached
its time limit. A program should flush every line: many buffer their output when it is not a terminal (`grep --line-buffered`,
`python3 -u`).

**Stopping one.** `/task` lists tasks and `/task cancel <id>` stops one; the agent is told, but not woken. The agent can stop a task
of its own session with `task_stop`. Either way the command and all it started are killed, and what was not sent is dropped. Emitters
also stop when their session is closed or drift exits. The agent is told which ones at its next turn, and nothing is started again
by itself.

### Which tools the model is shown

Every tool's definition is sent with every request. `tools.mode: compact` in `~/.drift/config.yaml` sends the tools most work
needs, and `use_tool`, which names all the others by group and reaches them:

```yaml
tools:
  mode: compact        # default: full, every tool with its definition
  always: [delegate]   # more tools to keep in the list
```

The model asks `use_tool` for a tool's definition once, then runs the tool through it. The worker policy, permissions, approvals,
hooks and the client all see the tool that runs, not `use_tool`. A call that lacks a required parameter runs nothing and is
answered with the definition.

The list is fixed when a session first asks the model, so the provider's prompt cache stays valid. An MCP server with more than 10
tools is reached through `use_tool`; one that connects later is announced with the next tool result. Compaction and a restart make
the list anew. A workflow step always gets the tools it names, and `tools.mode` does not change workflows.

### Tool execution model

- Tools are executed in **parallel** via `tokio::spawn` + `futures::future::join_all`
- Each tool has a **30-second timeout** — exceeding this returns an error result
- Tool **panics are caught** — panicked tools return error results, other tools continue
- Result order is **preserved** — results map 1:1 with input tool calls
- Missing tools return an error result (does not crash the server)

---

## Session Persistence

Drift persists session data under `~/.drift/sessions/`.

### Directory structure

```
~/.drift/sessions/<sanitized-project-path>/<session-uuid>/
├── metadata.json          # SessionMetadata { id, name, model, created_at, status }
└── trajectory.jsonl       # One TrajectoryEvent per line
```

Project paths are sanitized by replacing `/` with `-` (e.g., `/Users/alice/projects/foo`
becomes `-Users-alice-projects-foo`).

### Session status

| Status | Description |
|--------|-------------|
| `Active` | Session is currently in use |
| `Completed` | Session finished successfully |
| `Failed` | Session terminated with an error |

### Trajectory events

Each line in `trajectory.jsonl` is a JSON object with a `type` tag:

```json
{"type":"user","timestamp":"2026-05-24T10:00:00Z","content":"Hello"}
{"type":"assistant","timestamp":"2026-05-24T10:00:05Z","content":"I'll help with that."}
{"type":"tool_use","timestamp":"2026-05-24T10:00:05Z","tool_name":"file_read","arguments":{"path":"/tmp/test.txt"},"tool_call_id":"call-1"}
{"type":"tool_result","timestamp":"2026-05-24T10:00:06Z","tool_name":"file_read","content":{"content":"..."},"is_error":false,"tool_call_id":"call-1"}
```

---

## ACP Server

The ACP server communicates over stdio using the `agent-client-protocol` crate. It handles
three request types:

### Initialize

Responds with protocol version and agent capabilities. No auth required.

### New Session

Creates a new session with a unique UUID. Returns the session ID for subsequent prompt requests.

### Prompt Request

The main interaction flow:

1. Client sends a prompt with text content blocks and a session ID
2. Server creates or reuses a session
3. Server records the user message
4. **Tool-calling loop** begins:
   - LLM generates a response (up to 10 iterations)
   - If the response includes tool calls, they are executed
   - Results are fed back to the LLM
   - Loop continues until `is_finished=true` or max iterations reached
5. Final response is sent back as a notification chunk
6. Prompt response with `StopReason::EndTurn` is returned

### Server state

```rust
pub struct ServerState {
    pub loop_engine: Arc<Mutex<LoopEngine>>,
    pub provider: Arc<Mutex<DriftProvider>>,
    pub tool_registry: Arc<ToolRegistry>,
    pub session_manager: SessionManager,
}
```

---

## Using Drift Programmatically

### Minimal ACP server

```rust
use drift::acp_server::AcpServer;
use drift_core::SessionManager;
use drift_provider::DriftProviderConfig;
use drift_tools::ToolRegistry;

let config = DriftProviderConfig::new("openai", "gpt-4o")
    .with_api_key(std::env::var("OPENAI_API_KEY")?);
let tool_registry = ToolRegistry::new();
let session_manager = SessionManager::new();

let server = AcpServer::new(config, tool_registry, session_manager)?;
server.run().await?;  // Blocks on stdio transport
```

### Programmatic agent loop

```rust
use drift_core::{LoopDefinition, TerminationConfig};

let loop_def = LoopDefinition {
    name: "my_task".into(),
    description: "Custom task".into(),
    goal: "Write a hello world in Rust".into(),
    tools: vec!["file_write".into(), "shell_exec".into()],
    mcp_tools: vec![],
    progress_prompts: vec![],
    termination: vec![
        TerminationConfig::MaxIterations { max: 5 },
        TerminationConfig::GoalCheck { prompt: "task complete".into() },
    ],
};

let result = AcpServer::run_agent_loop_with_definition(
    server_state,
    "my-session-id",
    loop_def,
).await?;
```

### Loop from YAML

```rust
use drift_core::LoopDefinition;

let yaml = r#"
name: my_loop
description: A custom loop
goal: Analyze the codebase
tools:
  - file_read
  - file_grep
termination:
  - type: MaxIterations
    config:
      max: 10
"#;

let def = LoopDefinition::from_yaml(yaml)?;
```

### Session manager with persistence

```rust
use drift_core::SessionManager;

let session_manager = SessionManager::with_persistence(
    dirs::home_dir().unwrap().join(".drift"),
    "my-project".to_string(),
);

let session = session_manager.create_session("My Task".to_string()).await;
session_manager.add_message(&session.id, message).await?;
let messages = session_manager.get_messages(&session.id).await?;
```

### Tool registry

```rust
use drift_tools::{ToolRegistry, FileReadTool, ShellExecTool};

let mut registry = ToolRegistry::new();
registry.register("file_read", FileReadTool);
registry.register("shell_exec", ShellExecTool);

let tool_names = registry.list();
let tool = registry.get("file_read");
```

---

## Configuration Files

### Loop definition files

Stored in the `loops/` directory (relative to CWD). Format: YAML with `.yaml` or `.yml`
extension. See the Loop System section above.

---

## Error Handling

All errors use `thiserror` for structured error types:

| Error type | Crate | Purpose |
|------------|-------|---------|
| `DriftProviderError` | drift-provider | Provider init, unsupported types, missing config |
| `AcpServerError` | drift | Protocol errors, session not found, tool errors |
| `CoreError` | drift-core | Loop execution, session management, YAML parsing |

---

## Testing

```bash
# Run all tests
cargo test --workspace

# Run tests for a specific crate
cargo test -p drift-core
cargo test -p drift-provider
cargo test -p drift

# Build with no warnings
cargo build --workspace
```

Test coverage:
- **drift-core**: 37 tests (loop engine, loader, session, persistence)
- **drift-provider**: 31 tests (config, provider, registry, tool conversion)
- **drift**: 28 tests (CLI parsing, ACP server, tool execution, loop integration)

---

## License

MIT
