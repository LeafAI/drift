# Built-in & File-Based Agents for drift — Design Spec

**Date:** 2026-06-21
**Status:** Approved (pending written-spec review)

## Goal

Give drift a notion of named **agents**, where an agent is a system prompt with an
identity. Ship two built-in agents (`coding`, `general`), default to `coding`, and
let users supply their own agents as Markdown files — in a format compatible with
Claude Code subagents and a vendor-neutral location — selecting the active agent
per session via a CLI flag or a config default.

## Motivation

Today the ACP session system prompt is hardcoded as
`"You are a helpful AI assistant. Respond concisely and accurately."` in three
places in `crates/drift/src/acp_server.rs` (lines 483, 796–797, 984–986), and the
workflow session-creation paths add **no** system message at all. There is no way
to give drift a coding-focused persona or to let a user pick a different persona.

## Non-Goals (YAGNI)

- Per-agent tool restriction (`tools:` frontmatter is parsed but not enforced).
- Per-agent model override (`model:` frontmatter is parsed but not applied).
- Runtime agent switching mid-session (active agent is fixed at session creation).
- Claude Code-style subagent **delegation/dispatch** (drift's "agent" is just the
  active system prompt, not a spawnable worker).
- Defining agent prompts inside `config.yaml` (explicitly rejected — agents are
  files).

## Agent Definition Format

A Markdown file with YAML frontmatter, identical to Claude Code subagents so
existing `.claude/agents/*.md` files are reusable verbatim:

```markdown
---
name: coding
description: General software engineering agent
tools: file_read, file_edit, shell_exec    # optional, parsed but unused
model: inherit                              # optional, parsed but unused
---
You are drift, an interactive CLI software-engineering agent...
(system prompt body — everything after the frontmatter block)
```

**Fields used now:** `name` (the identifier matched by `--agent`/`default_agent`),
and the Markdown **body** (the system prompt). `description`, `tools`, and `model`
are parsed and tolerated for forward-compatibility but otherwise ignored.

**Parsing rules:**
- Frontmatter is the block delimited by a leading `---` line and a closing `---`
  line. Parsed with `serde_yaml` (already a workspace dependency via `config.rs`).
- The system prompt is the file content after the closing `---`, trimmed.
- A file is **skipped with a `tracing::warn!`** (fail-soft per file) if: it has no
  frontmatter block, `name` is missing/empty, or the body is empty. One malformed
  file must never abort startup or discovery of the others.
- `name` collisions across roots are resolved by precedence (below), not by error.

## Discovery Roots & Precedence

Discovery scans these roots; on a `name` collision the highest-precedence
definition wins (lower roots are shadowed):

1. `./.agents/*.md` — project, vendor-neutral
2. `./.claude/agents/*.md` — project, Claude Code
3. `~/.agents/*.md` — user, vendor-neutral
4. `~/.claude/agents/*.md` — user, Claude Code
5. Built-in (`coding`, `general`), compiled into the binary

Rule: **project beats user beats built-in**, and within a level **vendor-neutral
`.agents/` beats `.claude/agents/`**. So portable `.agents/` files work across
tools, existing `.claude/agents/` files still work, and either can override a
built-in by reusing its name. `./` is the process current working directory; `~`
is `dirs::home_dir()`. A missing root directory is simply empty (not an error).

## Built-in Agents

Two agents are embedded into the binary via `include_str!` from
`crates/drift/src/agents/builtin/`:

- **`coding`** (`coding.md`) — the default active agent. Its system prompt is
  **adapted from** Claude Code's published system prompt: identity, conciseness/tone,
  "doing tasks" guidance, security awareness, and code-style rules are kept, but all
  tool-specific text is rewritten to reference drift's **actual** tools
  (`file_read`, `file_write`, `file_edit`, `file_glob`, `file_grep`, `file_search`,
  `directory_list`, `directory_create`, `file_move`, `file_copy`, `file_delete`,
  `file_append`, `file_exists`, `file_info`, `shell_exec`, `script_exec`,
  `web_fetch`, `web_download`, plus namespaced MCP `server__tool` calls). No
  references to Claude Code-only constructs (TodoWrite, subagents, hooks).
- **`general`** (`general.md`) — a short, general-purpose assistant prompt
  (roughly the spirit of the current hardcoded string, expanded slightly).

The embedded files use the same frontmatter format as user files and are parsed by
the same parser, so the format has exactly one code path.

## Active-Agent Resolution

Resolution order (highest precedence first):

1. `drift acp --agent <name>` CLI flag
2. `default_agent: <name>` scalar in `~/.drift/config.yaml`
3. Built-in default `coding`

If the resolved name matches no discovered agent, startup **fails fatally** with an
error listing all discovered agent names (fail-closed, consistent with `config.rs`'s
"malformed config is fatal" stance). When no `--agent` and no `default_agent` are
given, `coding` is always present (built-in), so resolution never fails by default.

## Components & Data Flow

### New module: `crates/drift/src/agents.rs`

```rust
/// A resolved agent: an identity + its system prompt.
pub struct Agent {
    pub name: String,
    pub system_prompt: String,
}

/// Parse one agent file's contents. Returns None (caller warns) when the file
/// lacks frontmatter, has no `name`, or has an empty body.
pub fn parse_agent(contents: &str) -> Option<Agent>;

/// Discover all agents across the precedence-ordered roots, merged so the
/// highest-precedence definition for each name wins. Always includes built-ins
/// as the lowest-precedence layer.
pub fn discover_agents(cwd: &Path, home: Option<&Path>) -> HashMap<String, Agent>;

/// Resolve the active agent from (flag, config default) against discovered
/// agents. Err(String) when the requested name is unknown (message lists names).
pub fn resolve_active_agent(
    agents: &HashMap<String, Agent>,
    flag: Option<&str>,
    config_default: Option<&str>,
) -> Result<Agent, String>;
```

Discovery layers from lowest to highest precedence (later inserts overwrite
earlier), so the final map holds the winning definition per name:
built-ins → `~/.claude/agents` → `~/.agents` → `./.claude/agents` → `./.agents`.

### `config.rs`

Add one field to `DriftConfig`:

```rust
/// Name of the agent to activate when CLI `--agent` is omitted.
#[serde(default)]
pub default_agent: Option<String>,
```

### `main.rs`

- Add `--agent <name>` to `AcpArgs` (`#[arg(long)] agent: Option<String>`).
- In `run_acp()`: after loading `cfg`, discover agents and resolve the active one:
  ```rust
  let agents = agents::discover_agents(&std::env::current_dir()?, dirs::home_dir().as_deref());
  let active = agents::resolve_active_agent(&agents, args.agent.as_deref(), cfg.default_agent.as_deref())
      .map_err(|e| /* fatal */)?;
  let system_prompt = active.system_prompt;
  ```
- Thread `system_prompt: String` into `AcpServer::new(...)` as a new parameter.

### `acp_server.rs`

- Add `pub system_prompt: String` to `ServerState`.
- Add a `system_prompt: String` parameter to `AcpServer::new` and store it in the
  state (after `permissions`, to keep the 9→10 arg change localized).
- Replace the three hardcoded `Message::System("You are a helpful AI assistant...")`
  literals (lines ~483, ~796–797, ~984–986) with
  `Message::System(state.system_prompt.clone().into())`.
- **Inject into workflow paths too.** Today, the workflow branches
  (`create_session_with_workflow`, `create_session_with_id_and_workflow` in
  `handle_new_session`, `ensure_session`, `pre_restore_session`,
  `handle_prompt_request`) add no system message. After creating a workflow
  session, add `Message::System(state.system_prompt.clone())` as the first message
  so `--agent` applies whether or not a `--loop` workflow is active.
- `handle_new_session` currently adds no system message on either branch — it must
  add the active agent's system prompt after session creation.
- Per-step workflow `system_prompt` (config key read at `acp_server.rs:2074`, `2385`)
  is unchanged: it layers on top at runtime as it does today; the agent prompt is the
  session-level base.

## Error Handling

- Malformed/empty agent file → skip with warning (fail-soft, per file).
- Unknown `--agent`/`default_agent` name → fatal startup error listing available
  agents (fail-closed).
- Missing root directory → treated as empty.
- Built-ins always parse (covered by a test), so the `coding` default is always
  resolvable.

## Testing

Unit tests in `agents.rs`:
- `parse_agent`: valid file → `Some` with correct name + trimmed body; missing
  frontmatter → `None`; missing/empty `name` → `None`; empty body → `None`; extra
  frontmatter fields (`description`/`tools`/`model`) tolerated.
- `discover_agents` (using `tempfile` dirs for cwd/home): built-ins present when no
  files; `.agents/` overrides `.claude/agents/` at same level; project overrides
  user; user file overrides built-in by reusing a name.
- `resolve_active_agent`: flag wins over config default wins over `coding`; unknown
  flag name → `Err` whose message lists names; unknown config default → `Err`.
- Built-ins: `coding` and `general` both parse, are non-empty, and `coding`'s prompt
  references drift tools (e.g. contains `file_edit`) and contains no Claude
  Code-only token (e.g. no `TodoWrite`).

Integration tests in `acp_server.rs` tests:
- Session creation injects the active agent's system prompt as the first
  `Message::System` — in both the non-workflow and workflow paths.

## Files Changed

| File | Action |
|------|--------|
| `crates/drift/src/agents.rs` | **New** — parser, discovery, resolver, `Agent` |
| `crates/drift/src/agents/builtin/coding.md` | **New** — embedded coding prompt |
| `crates/drift/src/agents/builtin/general.md` | **New** — embedded general prompt |
| `crates/drift/src/main.rs` | Edit — `mod agents;`, `--agent` flag, discovery+resolve in `run_acp`, thread prompt into `AcpServer::new` |
| `crates/drift/src/config.rs` | Edit — add `default_agent: Option<String>` |
| `crates/drift/src/acp_server.rs` | Edit — `system_prompt` field+param, replace 3 hardcoded prompts, inject in workflow paths |
| `crates/drift/Cargo.toml` | Edit — `tempfile` dev-dep if not already present |
| `USAGE.md` | Edit — document agents, `--agent`, `default_agent`, discovery roots |

## Verification

1. `rtk proxy cargo test -p drift` — all tests pass.
2. `rtk proxy cargo test --workspace` — no regressions.
3. Manual: `drift acp` (default) injects coding prompt; `drift acp --agent general`
   injects general prompt; `drift acp --agent nope` fails listing names; a
   `~/.claude/agents/foo.md` becomes selectable as `--agent foo`.
