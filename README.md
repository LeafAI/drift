# Drift

A composable AI agent framework built in pure Rust. Drift runs as an
[ACP (Agent Client Protocol)](https://github.com/agentclientprotocol)
agent over stdio, using [aisdk.rs](https://github.com/jonaskahn/aisdk.rs)
for multi-provider LLM support (70+ providers).

## Architecture

```
drift/
├── crates/
│   ├── drift/          # Binary entrypoint + CLI (clap)
│   ├── drift-core/     # Loop engine, session management, persistence, memory
│   ├── drift-tools/    # 17 ACP-compatible built-in tools + MCP client
│   └── drift-provider/ # aisdk.rs integration layer + provider factory
├── Cargo.toml          # Workspace root
└── rustfmt.toml
```

### Built-in Tools (17)

**File operations:**
- `file_read`, `file_write`, `file_append`, `file_delete`, `file_copy`, `file_move`
- `file_edit`, `file_exists`, `file_info`, `file_glob`, `file_grep`, `file_search`

**Directory operations:**
- `directory_create`, `directory_list`

**Shell & Web:**
- `shell_exec`, `web_fetch`, `web_download`

### Loop Engine

Loops are the atomic work units in Drift. Each loop is defined in YAML and contains:

- **Tools** — ACP-compatible tools available during execution
- **MCP tools** — External MCP server tools
- **Primary goal** — The objective the loop aims to achieve
- **Progress prompts** — Checkpoints for measuring progress
- **Termination detection** — GoalCheck, NoToolCalls, MaxIterations
- **Termination confirmation** — Human-in-the-loop approval
- **Memories** — Incremental per-loop memory with deduplication

### Provider Bridge

Drift wraps aisdk.rs to support 70+ LLM providers including OpenAI, Anthropic,
DeepSeek, Ollama, and more. Provider selection is configured via CLI arguments or
environment variables.

## Quick Start

### Prerequisites

- Rust toolchain (edition 2024)

### Build

```bash
cargo build --release
```

### Test

```bash
cargo test --workspace
```

### Run

Start the ACP server (default mode):

```bash
cargo run -- --log-level info
```

With custom provider:

```bash
cargo run -- serve --provider anthropic --model claude-sonnet-4-6
```

### Agent Loops

List available loops:

```bash
cargo run -- loops --list
```

Run a loop with a custom goal:

```bash
cargo run -- loops --run code_review --goal "Review the src directory"
```

## Usage

### Serve Command

Starts the ACP server for agent-client communication over stdio.

```
drift serve [OPTIONS]

Options:
  --provider <TYPE>     Provider type (openai, anthropic, deepseek, llama)
  --model <NAME>        Model name
  --api-key <KEY>       API key (or use OPENAI_API_KEY env var)
  --base-url <URL>      Base URL for the API
```

### Loops Command

Manage and run pre-defined agent loops.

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

### Loop Definitions

Create loop definitions in a `loops/` directory as YAML files:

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

## Data Persistence

Session data is stored at `~/.drift/` with project-specific directories.

## License

MIT — see [LICENSE](LICENSE).
