# Interactive Terminal Chat Mode — Design

**Date:** 2026-07-10
**Status:** Approved (pending implementation plan)

## Goal

Give drift a genuine human-usable interactive chat experience in a terminal.
Today, running bare `drift` (or `drift acp`) always speaks ACP JSON-RPC over
stdio — if a human types plain text into it, they get raw/garbled behavior,
since the server expects newline-delimited JSON-RPC requests, not chat text.
Add a terminal chat mode that reuses drift's existing session/tool-calling
machinery, so a person can run `drift` in a real terminal and have a normal
back-and-forth conversation: type a message, see the assistant's streamed
reply, see tool calls as they run, answer permission prompts inline, use
slash commands — without any ACP client in between.

## Background

drift's core agent logic already lives in `crates/drift/src/acp_server.rs`
and is protocol-agnostic at its center:

- `ServerState` holds everything a turn needs: provider, tool registry, MCP
  client manager, session manager (with optional on-disk persistence),
  workflow definition, compaction config, permission runtime, system prompt,
  turn timeout.
- `AcpServer::generate_with_compaction` / `run_tool_calling_loop` drive a
  full turn: call the LLM, execute tool calls (including the special
  `plan`/`ask_user`/`compact` tools), retry through context-window
  compaction, and — on a configured `turn_timeout` — retry-with-cap when the
  plan has open items rather than silently ending.
- Progress during a turn is reported through a plain
  `Option<UnboundedSender<SessionNotification>>` — `SessionNotification` is
  the ACP wire type, but nothing stops another consumer from reading the
  same channel and rendering it differently instead of serializing it to
  JSON-RPC.
- Permission decisions and the `ask_user` special tool are already behind
  ACP-agnostic traits in `drift-tools`: `PermissionPrompter` and
  `UserPrompter`. The ACP path implements them as `AcpPermissionPrompter` /
  `AcpUserPrompter` (`crates/drift/src/acp_permission.rs`), which send
  `session/request_permission` over JSON-RPC and block on the client's
  reply. A terminal implementation of the same two traits is a drop-in
  replacement — no changes needed to the tool-calling loop itself.
- Slash commands (`/compact`, `/recent`, `/mark`, `/unmark`) are dispatched
  through `crate::slash::dispatch`, independent of transport.
- Session persistence, restore-by-`--session`, and `--cwd`-based project
  resolution (`crates/drift/src/main.rs`, `pre_restore_session` in
  `acp_server.rs`) are already transport-agnostic; chat mode reuses them
  unchanged.

What's missing is purely a front end: no TTY detection, no plain-text input
loop, and no terminal rendering of the event stream above.

## Decisions

These were settled during brainstorming and are binding for the plan:

1. **Invocation — TTY auto-detection on bare `drift`.** `drift` with no
   subcommand checks `std::io::IsTerminal` on stdin: a TTY launches the new
   chat client; a non-TTY (pipe, as ACP clients use) keeps today's ACP
   JSON-RPC behavior unchanged. `drift acp` remains available explicitly for
   anyone who wants ACP mode even from a real terminal (e.g. manual
   protocol testing). All existing `AcpArgs` flags (`-p`/`--provider`,
   `-m`/`--model`, `--api-key`, `--base-url`, `--loop`,
   `--no-session-persistence`, `--session`, `--cwd`, `--stream`, `--agent`)
   apply identically to chat mode — one shared arg struct, no separate flag
   surface to maintain.

2. **Architecture — reuse, don't duplicate.** A new
   `crates/drift/src/chat.rs` module builds the same `ServerState` the ACP
   path builds (same provider setup, tool registry, MCP auto-connect from
   `mcp.yaml`, persistent `SessionManager`, permission runtime, system
   prompt) and calls directly into the existing
   `AcpServer::generate_with_compaction` / `run_tool_calling_loop`. No
   duplication of tool-calling, compaction-retry, or timeout-retry logic.
   The only new code is: (a) a renderer that reads `SessionNotification`
   off the existing channel and prints human-readable text instead of
   JSON, and (b) `TerminalPermissionPrompter` / `TerminalUserPrompter`
   implementing the existing `PermissionPrompter` / `UserPrompter` traits
   by printing a prompt and blocking on stdin.

3. **Permission prompts — inline in the terminal.** When a tool call needs
   permission, print the tool name and arguments and a blocking prompt
   offering the same four options ACP exposes: `[y]` allow once, `[a]`
   allow always (for this session), `[n]` reject once, `[N]` reject always
   (for this session). Mirrors the existing ACP `RequestPermissionRequest`
   options (`AllowOnce`/`AllowAlways`/`RejectOnce`/`RejectAlways`) so
   permission semantics don't diverge between the two front ends. The
   `ask_user` special tool (mid-turn question to the human) reuses the same
   blocking-prompt pattern via `TerminalUserPrompter`.

4. **Session resume — `--session`/`--cwd` supported.** Chat mode accepts
   the same `--session <id>` and `--cwd <dir>` flags as `drift acp`, using
   the identical restore path (`pre_restore_session`), so a conversation
   started via an ACP client (or a previous chat run) can be resumed from
   the terminal and vice versa.

5. **MCP servers — auto-connect from `mcp.yaml`.** Since there is no ACP
   client to pass a per-session MCP server list via `session/new`, chat mode
   connects every enabled server from the project/global `mcp.yaml` at
   startup — the same servers `drift mcp list` shows, and the same
   auto-connect behavior the ACP path already has at the config level.

6. **Line editing — `rustyline`.** Input uses `rustyline` for arrow-key
   command history, `Ctrl-R` search, and correct handling of pasted
   multi-line text, rather than a bare `stdin().read_line()` loop. Small,
   well-established dependency; meaningfully better for a REPL people type
   into repeatedly.

## Terminal Rendering

Each `SessionNotification` variant drift's core loop already emits maps to
a specific terminal rendering. (Several schema variants — `Plan`,
`UserMessageChunk`, `CurrentModeUpdate`, `ConfigOptionUpdate`,
`SessionInfoUpdate` — are never constructed by drift today and are out of
scope here.)

| Event | Terminal rendering |
|---|---|
| `AgentMessageChunk` | Printed directly — streamed token-by-token if `--stream`, otherwise printed once at turn end |
| `AgentThoughtChunk` | Printed with a dimmed `·` prefix, e.g. `· thinking: ...` |
| `ToolCall` (start) | `→ running <tool>(<args>)` |
| `ToolCallUpdate` (done) | `✓ <tool>` or `✗ <tool>: <error>` plus a truncated result preview |
| `UsageUpdate` | Suppressed by default; shown only with a `--verbose` flag |
| Permission request (`ask` mode) | Blocking inline prompt per Decision 3 |
| `ask_user` special tool | Blocking inline prompt via `TerminalUserPrompter` |
| Turn end, `StopReason::EndTurn` | Return to the `>` prompt |
| Turn end, `StopReason::Cancelled` | Print `(cancelled)`, return to the `>` prompt |

`AvailableCommandsUpdate` (slash command advertisement) needs no terminal
rendering — the chat client already knows the fixed slash-command list at
compile time via `crate::slash::command_specs()`; it doesn't need to be
told over a channel.

## REPL Loop

```
> <user types a line, Enter submits>
<rendered events per the table above>
> <next prompt>
```

- **Ctrl-C during a turn** cancels that turn only, via the same
  `CancelToken` mechanism the ACP `session/cancel` path already uses, and
  returns to the prompt — it does not exit the process.
- **Ctrl-C at an empty prompt**, **Ctrl-D**, or typing `exit`/`quit` ends
  the chat session and the process.
- **Slash commands** (`/compact`, `/recent`, `/mark`, `/unmark`) work
  identically to ACP mode, dispatched through the same `slash::dispatch`.
- Session persistence follows the same rules as ACP mode: messages, plan,
  and metadata are saved to `~/.drift/sessions/<project>/<session-id>/`
  after each turn (unless `--no-session-persistence` is passed), keyed by
  the project name derived from (or overridden by) `--cwd`.

## Non-Goals (YAGNI)

- No full-screen TUI (no `ratatui`/`crossterm` alternate-screen UI) — plain
  sequential terminal output, like a normal REPL.
- No new slash commands beyond what ACP mode already has.
- No streaming of `UsageUpdate` into the default view — verbosity is opt-in.
- No change to `drift acp`'s behavior or flags — chat mode is strictly
  additive; existing ACP clients (Zed, this Claude Code session, etc.) are
  unaffected.
- `drift run --inspect` (the unimplemented REPL-after-script flag) is a
  separate, narrower feature and is not addressed by this design.

## Testing

- Unit tests for TTY-detection branching (mockable via a trait or explicit
  `--chat`/`--acp` override flags for test harnesses that can't fake a TTY).
- Unit tests for the `SessionNotification` → terminal-text rendering
  function, given synthetic notifications.
- An integration test driving `TerminalPermissionPrompter`/
  `TerminalUserPrompter` against scripted stdin input, verifying the
  correct `PromptDecision` results from each of the four keys.
- An end-to-end test (spawning the real binary, matching the existing
  `crates/drift/tests/acp_e2e.rs` style) that runs chat mode with piped
  stdin/stdout against a mock LLM server and asserts the printed transcript
  contains the expected rendered turns — this is the equivalent of
  `acp_e2e.rs` for the new front end.
