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
│   ├── drift-core/     # Loop engine, session management, memory manager
│   ├── drift-tools/    # 25 ACP-compatible built-in tools
│   └── drift-provider/ # aisdk.rs integration layer + provider factory
├── Cargo.toml          # Workspace root
└── rustfmt.toml
```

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
DeepSeek, Ollama, and more. Provider selection follows a priority chain:
environment variables → loop definition → global config.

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

```bash
cargo run -- --log-level info
```

## Configuration

Drift reads configuration from `~/.config/drift.yml`:

```yaml
provider:
  type: openai
  model: gpt-4

loops_dir: ~/.config/drift/
```

Loop definitions live in `~/.config/drift/` as YAML files:

```yaml
name: code_review
description: Review a pull request
goal: Identify bugs, security issues, and style violations
tools:
  - file/read
  - shell/grep
termination:
  - type: GoalCheck
    config:
      prompt: "Have you found all issues?"
  - type: MaxIterations
    config:
      max: 10
```

## License

MIT — see [LICENSE](LICENSE).
