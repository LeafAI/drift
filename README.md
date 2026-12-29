# 🌊 🌊 🌊 Drift About

[![CI](https://github.com/LeafAI/drift/actions/workflows/ci.yml/badge.svg)](https://github.com/LeafAI/drift/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A composable AI agent framework built in pure Rust. Drift runs as an
[ACP (Agent Client Protocol)](https://github.com/agentclientprotocol)
agent over stdio, using [aisdk.rs](https://github.com/jonaskahn/aisdk.rs)
for multi-provider LLM support (70+ providers). It also provides an
interactive terminal chat mode and a purpose-built scripting language
for rapidly customizing agent behavior.

![Drift terminal demo](assets/demo.gif)

![Drift home page](assets/home-page.png)

![Drift web UI live diffs and tool trace](assets/live-diffs-and-tools.gif)

<details>
<summary>More Web UI &amp; Multi-Agent Demos (OAuth 2.0, Agent Peers, Voice I/O, Guardrails)</summary>

**Google, GitHub &amp; GitLab OAuth 2.0 Sign-In**
![Drift OAuth 2.0 sign-in](assets/oauth2-login.png)

**Remote Agent Peers over OAuth 2.0 WebSocket (`agent_open`, `agent_session`, `agent_prompt`)**
![Remote agent peers over WebSocket](assets/agent-peers-ws.gif)

**Sibling Session Coordination (`prompt`)**
![Sibling session prompt tool](assets/brother-session-prompt.gif)

**Multilingual Voice Dictation (`Auto`, `EN`, `中文`, `粵語`, `日本語`, `한국어`, `ES`, `FR`, `DE`)**
![Multilingual voice dictation](assets/voice-dictation.gif)

**Hands-Free Readback (`_speak` ACP Client Tool)**
![Hands-free _speak readback](assets/speak-aloud.gif)

**Human-in-the-Loop Approval Guardrails**
![Approval guardrails](assets/approval-guardrails.gif)

**Slash Commands &amp; Multi-Session Tabs**
![Composer slash commands and tabs](assets/composer-and-tabs.gif)

</details>

## Why Drift?

- **Self-contained & resource-sensitive**: Single pure-Rust runtime that hosts multiple sessions in one low-memory process, with multi-consumer support so several clients (terminal, browser UI, ACP wrappers) can attach to the same live session.
- **Provider & subscription flexibility**: Supports 70+ LLM providers—including both Claude and ChatGPT subscriptions as well as API keys—without changing client-side tools.
- **Zero-loss Claude Code migration**: Transform existing Claude Code sessions into Drift sessions without losing conversation history or context.
- **ACP & MCP native**: Speaks ACP over stdio or WebSocket (`drift acp`) and connects to external MCP servers out of the box, making it straightforward for ACP wrappers and editors to integrate.
- **Pluggable `/input` channels**: Embed external input streams with `/input <cmd> [args]` (for example `/input whisper serve ...` for voice/mic interaction), turning any line-oriented stdout into live session turns.
- **4-tier scoped memory**: Separate `system`, `user`, `project`, and `session` memory levels give fine-grained, user-friendly control over what is remembered and prioritized.
- **Symlink-friendly skills & cross-model `delegate`**: Manage shared skills via symlinks under `~/.agents/skills/` (`ln -s ...`) instead of copy-pasting, and use the built-in `delegate` tool to run sub-agent sessions on different models.
- **Kernel sandboxing & deterministic workflows**: Linux worker self-confinement (`Landlock`, `seccomp`, capabilities), YAML workflow loops with explicit termination and human-in-the-loop approval, and Ed25519-signed `.drift` scripts.

## Architecture

```
drift/
├── crates/
│   ├── drift/                  # Binary entrypoint, CLI, ACP server, chat mode
│   ├── drift-core/             # Workflow engine, session management, persistence, memory, compaction
│   ├── drift-tools/            # 18 built-in ACP tools + MCP client
│   ├── drift-provider/         # aisdk.rs integration layer + provider factory
│   ├── drift-approval/         # Multi-channel approval broadcast
│   ├── drift-link/             # Supervisor-to-worker TLS/ACP transport
│   ├── drift-confine/          # Linux worker self-confinement (Landlock, seccomp, caps)
│   ├── drift-web/              # Bundled React browser UI (optional `web` feature)
│   ├── drift-web-auth/         # Cookie-session login & argon2id auth (optional `web-auth` feature)
│   ├── drift-script-ai/        # AI bindings: ACP, LLM, MCP, workflow, memory
│   ├── drift-script-signing/   # Ed25519 script signing and verification
│   └── drift-lsp/              # Language Server Protocol for Drift Script
├── BUILD.md                    # Cargo features, build recipes, and test guide
├── Cargo.toml                  # Workspace root
└── rustfmt.toml
```

### Built-in Tools (18)

**File operations:**
- `file_read`, `file_write`, `file_append`, `file_delete`, `file_copy`, `file_move`
- `file_edit`, `file_exists`, `file_info`, `file_glob`, `file_grep`, `file_search`

**Directory operations:**
- `directory_create`, `directory_list`

**Shell & Web:**
- `shell_exec`, `script_exec`, `web_fetch`, `web_download`

Additional tools are dynamically available from connected **MCP servers**
(see [MCP Configuration](#mcp-configuration) below).

### Workflow Engine

Workflows (loops) are the atomic work units in Drift. Each workflow is
defined in YAML and contains:

- **Tools** — ACP-compatible tools available during execution
- **MCP tools** — External MCP server tools
- **Primary goal** — The objective the workflow aims to achieve
- **Progress prompts** — Checkpoints for measuring progress
- **Termination detection** — GoalCheck, NoToolCalls, MaxIterations
- **Termination confirmation** — Human-in-the-loop approval
- **Memories** — Incremental per-workflow memory with deduplication

Defining agent capabilities as structured workflows — with explicit
termination conditions, progress checkpoints, and optional human
confirmation — makes agent behavior more reliable and predictable than
loose skill-based approaches where completion is left to the model's
discretion.

### Provider Bridge

Drift wraps aisdk.rs to support 70+ LLM providers including OpenAI, Anthropic,
DeepSeek, Ollama, and more. Provider selection is configured via CLI arguments,
environment variables, or `~/.drift/config.yaml`.

## Quick Start

### Prerequisites

- Rust toolchain (edition 2024)

### Install & Build

Download a prebuilt binary for Linux or macOS from the
[nightly release](https://github.com/LeafAI/drift/releases/tag/nightly-latest),
or install directly with Cargo:

```bash
cargo install --git https://github.com/LeafAI/drift drift
```

Or build from source:

```bash
cargo build --release
```

See [BUILD.md](BUILD.md) for optional Cargo features (`web`, `web-auth`, `multiuser`), minimal builds, and feature-gated tests.

Nightly packages include the embedded Web UI and web authentication; Bun is not required to run them. Source builds are lean by default (terminal chat and ACP only); use `--features chat,headless-browser,web,web-auth,zulip,vault` for the same functionality.

For browser sign-in, OAuth-only deployments, remote agent connections and session sharing, see [Agent peers and authentication](docs/agent-peers.md).

### Test

```bash
cargo test --workspace
```

### Run

When stdin is a terminal, drift starts in **interactive chat mode**
by default:

```bash
./target/release/drift
```

When stdin is not a terminal (piped), drift starts in **ACP server mode**:

```bash
echo '{"jsonrpc":"2.0",...}' | ./target/release/drift
```

Or start either mode explicitly:

```bash
drift chat                        # Interactive terminal
drift acp                         # ACP JSON-RPC server over stdio
```

With a custom provider:

```bash
drift --provider anthropic --model claude-sonnet-4-6
```

## CLI Commands

### `drift chat` — Interactive Terminal Chat

Starts an interactive REPL with line editing (rustyline), colored output,
and session persistence.

**Features:**
- Color-coded output (respects `NO_COLOR` / `TERM=dumb`)
- `/help` — list available commands (shared with ACP mode)
- `/compact` — summarize older messages to free context
- `/recent [n]` — list recent messages
- `/mark n[,n..]` — protect messages from auto-compaction
- `/unmark n[,n..]` — allow messages to be compacted again
- `!<command>` — run a shell command directly (process-group isolated; Ctrl-C kills only the running command, does nothing when idle)
- Session resume via `--session <ID>` and `--cwd <DIR>`
- Auto-connects to MCP servers configured in `mcp.yaml`

```
drift chat [OPTIONS]

Options:
  -p, --provider <PROVIDER>     Provider type
  -m, --model <MODEL>           Model name
      --session <SESSION>       Resume an existing session by ID
      --cwd <CWD>               Working directory for session resolution
      --agent <AGENT>           Named agent (system prompt) to activate
      --loop <LOOP>             Workflow loop name
      --stream                  Stream LLM output incrementally
      --no-session-persistence  Disable session persistence
```

### `drift acp` — ACP Agent Server

Runs the ACP agent server for JSON-RPC communication over stdio.
Shares the same options as `drift chat` (minus the terminal-specific features).
This is the default mode when stdin is not a terminal.

Pass `--listen <ADDR>` to serve ACP over WebSocket instead of stdio: each
JSON-RPC message travels as one WS text frame, so browser clients can connect
directly. Add `--listen-secret <SECRET>` to require `?token=<SECRET>` in the
connection URL (an unauthenticated `GET /status` health endpoint is always
available).

```bash
drift acp --listen 127.0.0.1:8700 --listen-secret mysecret
# client connects to ws://127.0.0.1:8700/acp?token=mysecret
```

A client that starts its agent as a child process, such as an editor, can use a daemon that already runs instead of starting one:

```sh
drift acp --stream --attach                    # the daemon at 127.0.0.1:8765
drift acp --attach wss://host.example/acp      # or any other
```

`--session <id>` works the same with and without `--attach`: the client's first `session/new` resumes that session and is sent
its history; later ones make new sessions, and an unknown id is an error. A resumed session keeps the folder it was made in.

When the relay ends, or is killed, its session ends as it would with `drift acp` itself: the running turn, background
commands, wake-ups and delegations stop, and the session stays on disk to be resumed. This is so even
while another client, such as a web page, is watching: it can go on with the session from there. A session that was already
open elsewhere when the relay loaded or resumed it is only left, and goes on.

A launcher that sets variables for its agent, such as a task's token, can hand them on to that session:

```sh
drift acp --attach --attach-env 'MULTICA_*,TMPDIR,PATH'
```

The daemon gives them to the commands, scripts' tool calls, tool hooks and `!` escapes of that session and of its
delegations, and to nothing else. It keeps them in memory, drops them when the connection ends, and takes them only from a
program on its own machine. MCP servers, the `shell` module of Drift Script and workflow steps do not get them.
Options mean the same before and after `acp`, except that `--attach` written just before it needs its `=`, as in
`--attach=127.0.0.1:8765`.

The process only relays stdio to the daemon: sessions, configuration, the vault, tools and whether output is streamed are the
daemon's. It exits with an error if there is no daemon or the connection is lost.

On Linux and macOS, `drift acp --listen` also opens `~/.drift/run/acp-<port>.sock`, which only the same system user can use and
which wants no login; `--attach` uses it for a daemon on its own machine. With `web.auth`, the sessions opened there belong to
the first of `web.auth.host_owners`, or to the only user there is, who can see and use them in the browser. The port wants a
login as before. Whose a session is, is saved with it, so it stays theirs when it is closed or drift restarts; sessions saved
without an owner are for the host owners. This keeps web users out of each other's sessions in the browser, not on the machine:
they all run as the daemon's system user, whose programs can read every session and can use the socket. Where users must be kept
apart, use `multiuser`. A daemon elsewhere can be attached to only without a login: set `DRIFT_ATTACH_SECRET` to its
`--listen-secret`.

### `drift notify` — Telling you when the daemon needs you

`notify.command` in `~/.drift/config.yaml` is a command of your own that `drift acp --listen` runs when it starts and waits for
`drift vault unlock`, and, on Linux, when the system kills one of its commands for lack of memory. The systemd service also runs
it when it has ended by itself. It is run by `sh`, with the message in `$DRIFT_MESSAGE` and on standard input, and `locked`,
`out-of-memory`, `stopped` or `test` in `$DRIFT_EVENT`:

```yaml
notify:
  command: securl zulip send --server zulip --channel ops --topic drift --text "$DRIFT_MESSAGE"
  # or: mail -s "drift: $DRIFT_EVENT" me@example.com
```

`drift notify` sends a test message. The command is used while the vault is locked, so it cannot refer to secrets in it. It has 30
seconds; if it fails, the log says so.

### `drift run` — Drift Script Runner

Executes a `.drift` script file with full AI bindings (ACP, LLM, MCP,
workflow orchestration, memory management).

```
drift run [OPTIONS] [SCRIPT] [SCRIPT_ARGS]...

Options:
      --check                    Parse and validate only, do not execute
      --list                     List all .drift files in the current directory tree
      --provider <PROVIDER>      Provider type
      --model <MODEL>            Model name
      --env [<KEY=VALUE>...]     Environment variables passed to the script
      --allow-untrusted          Allow scripts with invalid or missing signatures
      --trace                    Trace each statement execution (like set -x)
      --trace-json               Show full JSON for trace results
      --trace-llm                Debug output for LLM requests
```

**Example:**
```bash
drift run my-agent.drift --provider anthropic --model claude-sonnet-4-6
```

### `drift loops` — Workflow Management

Manage and run pre-defined workflow loops.

```
drift loops [OPTIONS]

Options:
  --list                List available loops
  --run <NAME>          Run a specific loop
  --goal <TEXT>         Goal for the loop (overrides config)
  --max-iterations <N>  Maximum number of iterations
  --provider <TYPE>     Provider type
  --model <NAME>        Model name
```

### `drift mcp` — MCP Server Configuration

Manage MCP server connections used by the agent.

```
drift mcp <COMMAND> [--global]

Commands:
  add       Add an MCP server configuration
  remove    Remove an MCP server configuration
  list      List all configured MCP servers
  show      Show details for a specific MCP server
  enable    Enable an MCP server
  disable   Disable an MCP server
  tools     List tools available from a connected MCP server
```

Use `--global` to manage the global config (`~/.drift/mcp.yaml`) instead
of the project-level config.

### `drift session` — Session Trajectories

Export session trajectories for external analysis.

```
drift session export [OPTIONS]
```

### `drift keygen` / `drift sign` — Script Signing

Generate Ed25519 key pairs and sign `.drift` script files for
tamper verification.

```bash
drift keygen                          # Generate key pair
drift sign <script.drift>            # Sign a script
drift run --allow-untrusted <script>  # Skip signature verification
```

## Workflow Definitions

Create workflow definitions in a `loops/` directory as YAML files:

```yaml
name: code_review
description: Review source code for bugs and issues
goal: Identify bugs, security issues, and style violations in the codebase
tools:
  - file_read
  - file_grep
  - shell_exec
termination:
  - type: GoalCheck
    config:
      prompt: "Have you completed the review?"
  - type: MaxIterations
    config:
      max: 10
```

## Drift Script

Drift Script is a purpose-built scripting language for AI agent workflows.
It provides a JavaScript-like syntax with native bindings to:

- **ACP sessions** — create, list, send/receive messages
- **LLM providers** — chat completion, streaming
- **MCP tools** — call external tool servers
- **Workflow engine** — define and orchestrate multi-step workflows
- **Memory management** — add, list, update, delete user/project memories (deduplicated by content hash, persisted to `~/.drift/`)
- **Standard library** — filesystem, shell, HTTP, JSON, process, console

Scripts can dynamically register custom tools, custom LLM providers, and
request middleware — enabling rapid agent customization without
recompiling the drift binary.

```bash
# Run a script
drift run agent.drift

# Validate without executing
drift run --check agent.drift

# Run with tracing
drift run --trace agent.drift
```

## Data Persistence

Session data is stored at `~/.drift/` with project-specific directories:

- `~/.drift/sessions/` — session state and message history
- `~/.drift/memories.yaml` — user-level persistent memories
- `~/.drift/projects/<cwd>/memories.yaml` — project-level memories
- `~/.drift/config.yaml` — provider configuration
- `~/.drift/mcp.yaml` — global MCP server configuration

## Distribution

Nightly prebuilt binaries (`.tar.gz` + `.sha256` for Linux `x86_64`/`aarch64`
and macOS `arm64`/`x86_64`) and `.deb` packages for Debian/Ubuntu (`x86_64` and
`aarch64`) are built daily via GitHub Actions and published as a rolling
`nightly` release. Only the latest nightly build is kept — previous builds are
replaced automatically.

## Documentation

- [BUILD.md](BUILD.md) — Cargo features, build recipes, and test guide
- [USAGE.md](USAGE.md) — Detailed CLI, ACP, session, and configuration guide
- [API.md](API.md) — ACP JSON-RPC & HTTP/WebSocket API reference
- [DRIFT-SCRIPT.md](DRIFT-SCRIPT.md) — Drift Script language and AI bindings
- [FEATURES.md](FEATURES.md) — Supported features and runtime architecture
- [CONTRIBUTING.md](CONTRIBUTING.md) — Development workflow and code style
- [SECURITY.md](SECURITY.md) — Private vulnerability reporting

## License

MIT — see [LICENSE](LICENSE).
