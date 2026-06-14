# Drift — Project Feature Overview

Drift is a composable AI agent framework written in pure Rust. It speaks the [Agent Client Protocol](https://agentclientprotocol.com) natively, supports multiple LLM backends, exposes a custom scripting language (Drift Script) with AI primitives, and ships with an LSP server for editor integration.

## Architecture

```
Workspace: 9 crates, ~38,000 lines of Rust, 1,234 tests

  drift (binary)
  ├── drift-core          Session lifecycle, persistence, workflow engine, permissions, memory
  ├── drift-provider      LLM abstraction (OpenAI, Anthropic, DeepSeek, Llama, OpenAI/Anthropic-compatible)
  ├── drift-tools         18 built-in tools + MCP client management
  ├── drift-script        Interpreter: parser, compiler, VM for Drift Script language
  ├── drift-script-ai     AI bindings for scripts: Conversation, LLM chat, MCP, ACP, memory, workflow
  ├── drift-script-stdlib Standard library: fs, shell, http, json, string, object, os, process, console, log
  ├── drift-script-signing Ed25519 script signing and verification
  └── drift-lsp           Language Server Protocol: completion, hover, goto-def, diagnostics
```

## Crate Inventory

### drift-core (2,600 lines, 202 tests)

Core types and infrastructure shared across the project.

| Module | Lines | Key items |
|--------|-------|-----------|
| `session` | 1026 | `Session`, `SessionManager` (22 methods), create/restore/close lifecycle |
| `persistence` | 1053 | `SessionStore`, `SessionMetadata`, `TrajectoryEvent`, `StoredMessage`, JSONL/MD export |
| `workflow` | 2005 | `WorkflowEngine`, `WorkflowDefinition`, 8 step types, transition rules |
| `workflow_validation` | 316 | Structural validation (required steps, dangling transitions, config keys) |
| `memory` | 520 | `MemoryManager` — deduplicated persistent key-value store for agent memory |
| `permissions` | 566 | `PermissionSet` — allow/deny pattern matching for `fs:read`, `fs:write`, `shell:exec`, `http:fetch`, `mcp:connect`, `acp:create`, `llm:chat` |
| `observers` | 366 | `StepObserver` trait — step lifecycle hooks for workflows |

### drift-provider (2,632 lines, 68 tests)

LLM provider abstraction built on `aisdk.rs`.

| Provider | Backend | Notes |
|----------|---------|-------|
| OpenAI | aisdk `OpenAI<DynamicModel>` | |
| Anthropic | aisdk `Anthropic<DynamicModel>` | |
| DeepSeek | aisdk `Deepseek<DynamicModel>` | |
| Llama / Ollama | aisdk `Llama<DynamicModel>` | |
| OpenAI-compatible | aisdk `OpenAICompatible<DynamicModel>` | Custom base_url required |
| Anthropic-compatible | Custom reqwest client | Handles non-strict API responses; SSE streaming parser |

Key types: `DriftProvider`, `DriftProviderConfig`, `ProviderRegistry`, `TextGenerator` (trait), `MockProvider`, `GenerateResponse`, `ToolCall`, `ToolResult`.

Utilities: `RetryConfig` (exponential backoff), `RateLimiter` (token bucket).

### drift-tools (4,936 lines, ~123 tests)

Tool registry with permission checking and MCP client management.

**18 Built-in Tools:**

| Category | Tools |
|----------|-------|
| File read | `file_read` (line range), `file_search` (regex), `file_grep` (recursive, gitignore-aware), `file_glob` (glob pattern), `file_info`, `file_exists` |
| File write | `file_write`, `file_append`, `file_edit` (line range replacement), `file_copy`, `file_move`, `file_delete` |
| Directory | `directory_create` (-p behavior), `directory_list` |
| Shell | `shell_exec` (sh -c) |
| Script | `script_exec` (inline Drift Script) |
| Web | `web_fetch` (HTTP GET), `web_download` (streaming save) |

**MCP Client:** `McpClientManager` manages stdio/HTTP MCP server connections. Tools are namespaced as `server__tool`. Supports `list_tools`, `list_server_tools`, `execute_tool`. Config loaded from project or global `mcp_servers.yaml`.

**Permissions:** `ToolRegistry` applies `PermissionSet` checks. Tools declare required permissions via `Tool::required_permissions()`.

### drift-script (language interpreter, 105 tests)

Custom scripting language parsed via `oxc` (JavaScript parser), with 3-layer execution:

| Layer | File | Lines |
|-------|------|-------|
| Parser (JS/TS → AST) | `parser.rs` | Uses oxc |
| Compiler (AST → Chunk) | `compiler.rs`, `chunk.rs` | Bytecode generation |
| VM (Chunk → execution) | `vm.rs` | Stack-based virtual machine |
| Interpreter | `interpreter.rs` | Orchestrates parse→compile→execute |

**Language features:**
- `let`/`const` bindings, `function` declarations (sync + `async`)
- `if`/`else`, `while`, `for..of` loops, `return`, `throw`/`try`/`catch`/`finally`
- `export`/`import` module system, `typeof` operator
- Object literals with shorthand properties, array literals, template literals
- Property access (dot + bracket), method calls, computed member expressions
- Arrow functions, spread/rest patterns
- `await` for async execution
- `true`, `false`, `null`, `undefined` values

### drift-script-ai (176 tests)

AI primitive bindings exposed to Drift Script. Each module provides a global object accessible in scripts.

| Module | Global | Methods | Lines |
|--------|--------|---------|-------|
| `llm` | `llm` | `chat()`, `stream()`, `structured()`, `embed()`, `countTokens()`, `conversation()`, `tools` | 26 tests |
| `mcp` | `mcp` | `connect()`, `disconnect()`, `disconnectAll()`, `listServers()`, `tools()`, `call()` | 13 tests |
| `acp` | `acp` | `create()`, `listSessions()`, `closeAll()`, `send()`, `receive()` | 6 tests |
| `workflow` | `workflow` | `define()` | 13 tests |
| `tools` | `tools` | `call()`, `list()` | 5 tests |
| `memory` | `memory` | `user()` (get/set/delete/list/clear), `project()` | 13 tests |
| `extensions` | `extensions` | `tool()`, `provider()`, `llm()` | 21 tests |
| `lib` | — | `DriftScriptAi` builder, `create_conversation_object` | 19 tests |
| `file_read_cache` | — | Transparent read caching for `file_read` tool calls | 10 tests |

**Conversation object:** `llm.conversation()` creates a `Conversation` with `.send()`, `.messages()`, `.memory()`, `.clearFileReadCache()`, `.fileReadCacheStats()` methods. The conversation wraps an aisdk session with tool calling, MCP integration, and ACP sub-session support.

### drift-script-stdlib (112 tests)

Standard library bindings available in all Drift Script environments.

| Module | Global | Bindings | Tests |
|--------|--------|----------|-------|
| `fs` | `fs` | `read()`, `write()`, `append()`, `copy()`, `move()`, `delete()`, `exists()`, `info()`, `glob()`, `grep()`, `readLines()`, `join()` | 34 |
| `string` | `string` | `indexOf()`, `contains()`, `split()`, `trim()`, `startsWith()`, `endsWith()`, `replace()`, `replaceAll()`, `replaceRegex()`, `replaceAllRegex()`, `slice()`, `length()`, `toLowerCase()`, `toUpperCase()` | 19 |
| `http` | `http` | `get()`, `post()` | 15 |
| `json` | `json` | `parse()`, `stringify()` | 11 |
| `shell` | `shell` | `exec()`, `spawn()` | 10 |
| `log` | `log` | `info()`, `error()`, `warn()`, `debug()` | 6 |
| `object` | `Object` | `keys()`, `values()`, `entries()` | 5 |
| `process` | `process` | `cwd()`, `chdir()` | 4 |
| `os` | `os` | `sleep()`, `exit()` | 4 |
| `console` | `console` | `log()`, `error()`, `warn()`, `info()` | 4 |

### drift-script-signing (44 tests)

Ed25519-based code signing for Drift Script files.

| Module | Tests | Purpose |
|--------|-------|---------|
| `keygen` | 9 | Generate key pairs; store in `~/.drift/keys/` |
| `sign` | 13 | Attach Ed25519 signature as `// @sig:` comment line |
| `verify` | 22 | Verify signatures against trusted keys; supports `--allow-untrusted` override |

### drift-lsp (1,712 lines, 28 tests)

TCP-based LSP server (default `127.0.0.1:2099`) providing:

| Capability | Description |
|------------|-------------|
| Completion | 37 items (21 keywords + 16 globals); member completions on `.`; snippet insert for functions |
| Hover | Static keyword/global documentation; member-level detail |
| Go-to definition | Scope-aware symbol index; import path resolution |
| Document symbols | Nested tree of variables and functions with export annotations |
| Diagnostics | Parse errors as you type (publish on change) |

### drift (binary, 7,516 lines, 323 tests including integration)

The main CLI binary with 6 subcommands:

| Subcommand | Purpose |
|------------|---------|
| `acp` (default) | ACP agent server — 10 implemented client→agent methods |
| `run` | Execute Drift Script files |
| `loops` | List and run workflow loops |
| `mcp` | Manage MCP server config (add/remove/list/show/enable/disable/tools) |
| `session` | Export session trajectories (JSONL/Markdown) |
| `keygen` | Generate Ed25519 signing keys |
| `sign` | Sign Drift Script files |

Key modules: `acp_server.rs` (4,459 lines — ACP handlers, workflow execution, tool calling loop), `main.rs` (1,810 lines — CLI, tool registry, MCP auto-connect), `run.rs` (834 lines — script execution, AI binding injection), `config.rs` (190 lines — `~/.drift/config.yaml` resolution), `debug_proxy.rs` (223 lines — LLM request/response tracing).

## ACP Protocol Support

### Supported (10/10 stable methods)

| Method | Handler | Notes |
|--------|---------|-------|
| `initialize` | `handle_initialize` | Advertises agent capabilities: `load_session`, `SessionCapabilities` (list/resume/close) |
| `session/new` | `handle_new_session` | Creates a session with workflow if loaded |
| `session/load` | `handle_load_session` | Shared `ensure_session()` path: restores from disk or creates fresh |
| `session/prompt` | `handle_prompt_request` | Main conversation loop — tool calling or workflow execution; trajectory recording; auto-save |
| `session/list` | `handle_list_sessions` | Reads `metadata.json` for each persisted session |
| `session/resume` | `handle_resume_session` | Shared `ensure_session()` path |
| `session/close` | `handle_close_session` | Saves final messages, marks `Completed`, drops from memory |
| `session/set_mode` | `handle_set_session_mode` | Updates `mode` in persistent `metadata.json` |
| `session/set_config_option` | `handle_set_config_option` | Updates key-value in `config` map in persistent `metadata.json` |
| `authenticate` | `handle_authenticate` | No-op — Drift runs locally |

### Unsupported (behind feature flags)

These 4 methods are gated behind `agent-client-protocol` feature flags pending spec stabilization:

| Method | Feature flag |
|--------|-------|
| `session/delete` | `unstable_session_delete` |
| `session/fork` | `unstable_session_fork` |
| `session/set_model` | `unstable_session_model` |
| `logout` | `unstable_logout` |

## CLI Reference

### `drift acp` (default)

```
drift acp [--provider <name>] [--model <name>] [--api-key <key>] [--base-url <url>]
          [--loop <name>] [--session <sid>] [--no-session-persistence]
```

Running `drift` with no subcommand enters `acp` mode with defaults.

### `drift run`

```
drift run <script.drift> [--provider <name>] [--model <name>]
          [--env KEY=VALUE]... [--allow-untrusted] [--trace] [--trace-llm]
          [script_args]...
```

### `drift mcp`

```
drift mcp add <name> [--transport stdio|http] [--command <cmd>] [--args <arg>...] [--url <url>]
drift mcp remove <name>
drift mcp list [--global]
drift mcp show <name>
drift mcp enable <name>
drift mcp disable <name>
drift mcp tools <name>
```

### `drift session`

```
drift session export <id> [--format jsonl|md] [--project <name>] [--output <path>]
```

### `drift loops`

```
drift loops --list
drift loops --run <name> [--provider <name>] [--model <name>]
```

### `drift keygen`

Generates an Ed25519 key pair to `~/.drift/keys/`.

### `drift sign`

```
drift sign <script.drift>
```

## Session Persistence

| Feature | Details |
|---------|---------|
| `metadata.json` | `id`, `name`, `created_at`, `model`, `status` (Active/Completed/Failed), `project_name`, `mode`, `config` |
| `trajectory.jsonl` | `user`, `assistant` (with `reasoning_content`), `tool_use`, `tool_result` events |
| `messages.json` | `Vec<StoredMessage>` (system/user/assistant/tool) for machine resume |
| Auto-save | Messages + trajectory written after each prompt response |
| Restore | Via `session/load`, `session/resume`, and implicit in `session/prompt` |
| Close | `session/close` persists final state, marks `Completed`, drops from memory |
| `--no-session-persistence` | Skips all disk I/O; sessions stay in-memory |
| Export | JSONL (raw trajectory) and Markdown (human-readable) formats |

## Workflow Engine

The workflow engine (`drift-core::workflow`) supports 8 step types:

| Step Type | Description |
|-----------|-------------|
| `Initialize` | Inject system prompt + goal messages |
| `AgentTurn` | LLM generation with tool-calling loop (configurable max iterations) |
| `ShellCommand` | Spawn subprocess, capture stdout/stderr |
| `HttpCall` | GET/POST/PUT/DELETE/PATCH/HEAD/OPTIONS with headers and body |
| `McpCall` | Execute MCP server tool |
| `AcpSession` | Spawn independent sub-session with LLM |
| `Evaluate` | LLM-evaluated goal check (returns `goal_met` boolean) |
| `Script` | Execute inline Drift Script |

Features: Directed-graph transitions (built-in conditions + regex + `==` matching), step observers, timeout enforcement (per-step and global), max-iteration capping, workflow validation.

## Test Coverage

| Crate | Tests | Key areas |
|-------|-------|-----------|
| drift-core | 202 | Session, persistence, workflow, memory, permissions, observers |
| drift-provider | 68 | Provider config, registry, tool conversion, retry, rate limiting, SSE parsing |
| drift-tools | 123 | All 18 tools, MCP client, config CRUD, permissions |
| drift-script | 105 | Parser, compiler, VM, interpreter, module system |
| drift-script-ai | 176 | LLM, MCP, ACP, conversation, memory, workflow, file_read_cache |
| drift-script-stdlib | 112 | fs, string, http, json, shell, log, object, process, os, console |
| drift-script-signing | 44 | Key generation, signing, verification, tamper detection |
| drift-lsp | 28 | Completion, hover, goto-def, diagnostics, document symbols |
| drift (unit) | 162 | ACP handlers, CLI parsing, config resolution, script config, run args |
| drift (integration) | 161 | AI bindings, Drift Script comprehensive, workflow engine E2E |
| **Total** | **1,234** | 21 test suites, 1 ignored, 1 filtered |
