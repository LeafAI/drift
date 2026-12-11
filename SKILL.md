---
name: drift
description: Install, configure, run, and troubleshoot Drift — the pure-Rust composable AI agent framework (terminal chat, ACP server, Web UI, workflows, MCP servers, and Drift Script). Use when a user asks how to install drift, set up LLM providers or MCP servers, run chat/ACP/web/scripts, or get help with drift.
---

# 🌊 Drift

Drift is a composable AI agent framework built in pure Rust. It runs as an ACP (Agent Client Protocol) agent over stdio or WebSocket, supports 70+ LLM providers (including API keys as well as Claude and ChatGPT subscriptions), and includes an interactive terminal chat, a bundled React Web UI, YAML workflow loops, MCP server integration, and Drift Script (`.drift`).

## 1. Install Drift

Choose the installation method that fits your environment:

### Option A: Prebuilt Nightly Binaries (Fastest)
Download `.tar.gz` + `.sha256` archives (Linux `x86_64`/`aarch64`, macOS `arm64`/`x86_64`) or `.deb` packages (Debian/Ubuntu) from the nightly release:
- https://github.com/LeafAI/drift/releases/tag/nightly-latest

### Option B: Install with Cargo
Requires a Rust toolchain supporting Edition 2024:
```bash
cargo install --git https://github.com/LeafAI/drift drift
```

### Option C: Build from Source (Including Web UI)
```bash
git clone https://github.com/LeafAI/drift.git
cd drift

# Default build (interactive terminal chat + headless browser fetch)
cargo build --release -p drift

# With bundled browser Web UI & cookie authentication (requires Bun: https://bun.sh)
cargo build --release -p drift --features web,web-auth
```
See `BUILD.md` for all Cargo feature flags (`chat`, `headless-browser`, `web`, `web-auth`, `multiuser`) and minimal builds.

### Installing This Skill
Agents that support `~/.agents/skills/` can link or install this repository skill directly:
```bash
ln -s /path/to/drift ~/.agents/skills/drift
```

## 2. Configure Providers (`~/.drift/config.yaml`)

Create `~/.drift/config.yaml` to define reusable `credentials`, `providers`, and a `default_provider`:

### Anthropic (Claude Subscription via `claude setup-token`)
1. Generate a setup token:
   ```bash
   claude setup-token
   ```
2. Add the token under `credentials` with `auth_type: bearer` and reference it in a custom provider:
   ```yaml
   default_provider: claude

   credentials:
     anthropic:
       api_key: <TOKEN_FROM_CLAUDE_SETUP_TOKEN>
       auth_type: bearer

   providers:
     claude:
       type: anthropic
       model: claude-sonnet-4-6
       credential: anthropic
       context_window: 1000000
       max_tokens: 100000
   ```

### ChatGPT (Subscription via `drift auth chatgpt-login`)
1. Generate the ChatGPT auth file (saved to `~/.drift/chatgpt_auth.json` by default):
   ```bash
   drift auth chatgpt-login
   ```
2. Reference the auth file in a custom `openai-chatgpt` provider:
   ```yaml
   providers:
     chatgpt:
       type: openai-chatgpt
       model: gpt-5
       chatgpt_auth_path: ~/.drift/chatgpt_auth.json
       context_window: 500000
       compaction:
         auto_compact_threshold: 0.85
         max_context_tokens: 250000
   ```

### API Key, Compatible Endpoints, Local Models & Optional Proxy Profiles
```yaml
profiles:
  proxy:
    https_proxy: http://127.0.0.1:1080

providers:
  deepseek:
    type: deepseek
    model: deepseek-chat
    api_key: <DEEPSEEK_API_KEY>
    base_url: https://api.deepseek.com/v1
    context_window: 1048576

  custom_openai:
    type: openai-compatible
    model: <MODEL_NAME>
    api_key: <API_KEY>
    base_url: https://api.example.com/v1
    stream_include_usage: true
    profiles: [proxy] # optional: apply a named proxy profile

  custom_anthropic:
    type: anthropic-compatible
    model: <MODEL_NAME>
    api_key: <API_KEY>
    base_url: https://api.example.com/anthropic/v1

  local_llama:
    model: llama-3.1-70b
    base_url: http://localhost:11434/v1 # local endpoint, no api_key needed
```

Select a configured provider by name at runtime:
```bash
drift --provider claude
drift --provider chatgpt
```

## 3. Quick Start & Common Workflows

### Interactive Terminal Chat
Running `drift` in a terminal starts interactive chat by default (same as `drift chat`):
```bash
drift
drift --provider anthropic --model claude-sonnet-4-6
drift chat --session <ID> --cwd /path/to/project --stream
```
Useful in-chat commands:
- `/help` — list available slash commands
- `/compact` — summarize older messages to free context
- `/recent [n]` — list recent messages
- `/mark n[,n..]` / `/unmark n[,n..]` — protect or unprotect messages from compaction
- `!<command>` — run a shell command directly in an isolated process group

### ACP Server & Browser Web UI
When stdin is piped (or invoked explicitly with `drift acp`), Drift speaks ACP JSON-RPC over stdio. To serve ACP over WebSocket (and the bundled Web UI when built with `--features web`):
```bash
drift acp --listen 127.0.0.1:8700 --listen-secret mysecret
```
- Health endpoint: `GET http://127.0.0.1:8700/status`
- WebSocket endpoint: `ws://127.0.0.1:8700/acp?token=mysecret`
- Browser UI (with `--features web`): open `http://127.0.0.1:8700/#token=mysecret` (or sign in via `web.auth.users` when `--features web-auth` is enabled).

### MCP Server Management
```bash
drift mcp list [--global]
drift mcp add <NAME> ... [--global]
drift mcp show <NAME> [--global]
drift mcp enable <NAME> | disable <NAME> [--global]
drift mcp tools <NAME>
```
Use `--global` to manage `~/.drift/mcp.yaml` instead of the project-level config.

### Workflow Loops & Drift Scripts
```bash
drift loops --list
drift loops --run <NAME> --goal "Review recent changes" --max-iterations 10

drift run agent.drift --provider anthropic --model claude-sonnet-4-6
drift run --check agent.drift   # Validate syntax without executing
drift run --trace agent.drift   # Trace execution
drift keygen && drift sign agent.drift
```

## 4. Configuration & Data Locations

Drift stores persistent state under `~/.drift/`:
- `~/.drift/config.yaml` — LLM provider, model, credentials, and web/auth configuration
- `~/.drift/chatgpt_auth.json` — ChatGPT OAuth auth file generated by `drift auth chatgpt-login`
- `~/.drift/mcp.yaml` — global MCP server configuration
- `~/.drift/sessions/` — saved sessions and message history
- `~/.drift/memories.yaml` — user-level persistent memories
- `~/.drift/projects/<cwd>/memories.yaml` — project-level memories

## 5. Getting Help & Troubleshooting

1. **CLI & In-App Help**:
   - Run `drift --help` or `drift <subcommand> --help` (e.g., `drift chat --help`, `drift acp --help`, `drift run --help`).
   - Inside `drift chat`, run `/help` to see active slash commands.
2. **Repository Documentation**:
   - `README.md` — overview, quick start, and architecture
   - `USAGE.md` — detailed CLI, ACP, session, and configuration guide
   - `BUILD.md` — Cargo features, build recipes, and test commands
   - `API.md` — ACP JSON-RPC and HTTP/WebSocket API reference
   - `DRIFT-SCRIPT.md` — Drift Script language and AI bindings
   - `SECURITY.md` — private vulnerability reporting
3. **Common Quick Checks**:
   - **Web UI won't start / `web.auth.users` rejected**: rebuild with `--features web,web-auth` (requires `bun` at build time).
   - **Untrusted `.drift` script error**: sign with `drift sign <script.drift>` or pass `--allow-untrusted` for local testing.
   - **Provider or auth issues**: verify `~/.drift/config.yaml` (`auth_type: bearer` for `claude setup-token`, or `chatgpt_auth_path` for `drift auth chatgpt-login`) or pass `-p/--provider` and `-m/--model` explicitly.
4. **Ask for Help / Report Issues**:
   - Open an issue at https://github.com/LeafAI/drift/issues with `drift --version`, your OS/architecture, exact command, and redacted config/logs.
