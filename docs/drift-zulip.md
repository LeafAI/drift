# `drift-zulip` Integration Specification

## Overview

When `drift acp` starts with Zulip enabled, the bot reads a single Zulip event queue.
It forwards commands and session messages to Drift over in-process ACP connections.
Each mapped Drift account has its own connection, subscriptions and pending approvals.
The connections share the bot's outbound streaming rate limit.

## Channel & Topic Convention

All traffic lives in a single configured Zulip **stream** (default `drift`), separated by topic:

- **Control topic** (configurable via `control_topic`, default `control`):
  - Applies the sender rules below to commands and session replies.
  - Bot posts command replies and bridge health notices.
- **Session topics** (`<session_id>`):
  - Uses the **full session ID** directly as the topic name — immutable, unique, and collision-free.
  - Incoming messages in a session topic map 1:1 back to `sessionId` with no alias table or prefix parsing.
  - When `pipe <session_id>` runs, the bridge posts the session title and status as the first message in that topic.

## Control Commands

Parsed in the `control` topic (supports optional `@bot` mention prefix):

| Command | Action |
|---|---|
| `list` | Lists accessible active sessions |
| `list <directory>` | Lists accessible saved sessions in that directory |
| `list --recent [directory]` | Shows up to 10 accessible active and saved sessions, newest activity first. Omit the directory to search all projects. |
| `new <directory> [provider]` | Creates a session and starts forwarding it |
| `open <session_id>` / `pipe <session_id>` | Loads a session and forwards updates to its topic |
| `sessions` / `piped` | Lists sessions opened through this account's bridge |
| `close <session_id>` / `unpipe <session_id>` | Closes the active session in Drift and stops forwarding. Saved history remains on disk. |
| `cancel <session_id>` | Cancels the active turn |

For example, `list --recent ~/My Projects` and `list ~/My Projects --recent`
both search that exact folder. The bridge preserves spaces and expands `~`.
Listing recent sessions does not open them or start forwarding messages.

## Rate Limiting & Message Batching

Zulip enforces **200 requests/user/minute** across all API calls for the bot user.

- **Global budget:** Defaults to `160` requests/minute (`max_requests_per_min`), leaving headroom for `get_events` long-polling and burst safety.
- **Per-session coalescing:** Accumulates streaming `agent_message_chunk`, optional thoughts, and tool call transitions into a single buffer per piped session.
- **Flush window:** `1500 ms` (`flush_interval_ms`) during active streaming; immediate flush on high-priority events (`approval_request`, `error`, `turn_complete`).
- **Edit-in-place:** While an assistant turn is open and under Zulip's ~9,000-character threshold, updates the latest message via `PATCH /messages/{id}`. When the turn ends or exceeds the limit, finalizes and starts a new message.
- **Priority queue:** Critical (`approval_request`, `error`, control replies) → Normal (finalized turn output) → Low (intermediate streaming edits).
- **429 backoff:** Parses `retry-after` on HTTP `429`, pauses sending until the deadline, and continues coalescing events in memory so nothing is lost.

## Configuration (YAML)

Presence of the `zulip:` section enables the integration automatically (`enabled` defaults to `true`). Set `enabled: false` explicitly to disable it without removing the block.

```yaml
zulip:
  server_url: "https://zulip.example.com"
  bot_email: "drift-bot@zulip.example.com"
  api_key: ""                  # or read from DRIFT_ZULIP_API_KEY
  stream: "drift"
  control_topic: "control"
  allowed_user_ids: [123456, 234567]
  user_map:
    123456: alice
    234567: bob
  max_requests_per_min: 160    # safely below Zulip's 200 req/user/min limit
  flush_interval_ms: 1500
```

### Map Zulip senders to web accounts

In `~/.drift/config.yaml`, use numeric Zulip sender IDs as `zulip.user_map` keys.
Each value must match the local Drift username used for sign-in, either a key in
`web.auth.users` or a value in `web.auth.oauth.<provider>.users`. In the example,
a `new ~` command from sender `123456` opens a session as `alice`. Multiple IDs
mapped to the same username share that account's sessions and approvals.

- When either allowlist is populated, the sender must match `allowed_user_ids` or `allowed_users` (email). With both lists empty, the allowlist imposes no restriction.
- With a nonempty `user_map`, Drift also requires an explicit mapping. It ignores unmapped senders, including allowlisted senders.
- An omitted or empty `user_map` retains the shared trusted-local connection. Restrict the allowlist carefully in this mode.

Drift reads this configuration at startup. A visible drift-web page refreshes the
session list every 10 seconds and when it regains focus. Active sessions open in
background tabs without moving focus away from the selected session. The poll
itself does not extend the login idle timeout.

## Security & Resilience

- **Ownership** follows Drift's existing live ACP session rules. The mapping does not add a persistent owner to saved history after a session closes or the server restarts.
- **Stream visibility** depends on Zulip membership. Anyone able to read the stream can read forwarded content and approvals. Use a private stream with trusted members.
- **Loop prevention:** Messages authored by the bot's own `bot_email` are ignored.
- **Approval replies:** When a session has a pending permission request or question, numbered options are shown in the topic and matching numeric/keyword replies resolve it before treating text as a new prompt.
- **Event queue recovery:** Automatically re-registers the Zulip event queue on `BAD_EVENT_QUEUE_ID`.
