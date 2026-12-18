# `drift-zulip` Integration Specification

## Overview

`drift-zulip` is a standalone, workspace-member Rust crate that bridges `drift` sessions to a Zulip stream via a Zulip bot. It acts strictly as a **peer ACP client** over WebSocket (`ws://127.0.0.1:8765/acp`), leaving terminal and web clients untouched.

This enables emergency control and remote operation of `drift` sessions through Zulip.

## Architecture

```text
Zulip Server (Stream: #drift)
  ├── Topic: "control"      ◄── Bot commands (list / pipe / unpipe / piped / cancel)
  ├── Topic: "<session_id>" ◄── Piped session A (bidirectional)
  └── Topic: "<session_id>" ◄── Piped session B (bidirectional)
           │  ▲
   Zulip Event Queue (long-poll)   Zulip REST API (rate-limited batcher)
           ▼  │
   crates/drift-zulip
   ├── config.rs    (YAML config, env overrides, validation)
   ├── client.rs    (reqwest wrapper: register_queue, get_events, send_message, update_message)
   ├── batcher.rs   (per-session coalescer, edit-in-place, global token bucket ≤ 160 req/min, 429 backoff)
   ├── router.rs    (control commands, full session_id topic routing, approval replies)
   ├── format.rs    (ACP updates → compact Zulip Markdown)
   └── bridge.rs    (orchestrates ACP WS client, Zulip poll loop, and batcher)
           │  ▲
     ACP WebSocket (ws://127.0.0.1:8765/acp)
           ▼  │
     drift acp server (existing)
```

## Channel & Topic Convention

All traffic lives in a single configured Zulip **stream** (default `drift`), separated by topic:

- **Control topic** (configurable via `control_topic`, default `control`):
  - Accepts commands from `allowed_users` only.
  - Bot posts command replies and bridge health notices.
- **Session topics** (`<session_id>`):
  - Uses the **full session ID** directly as the topic name — immutable, unique, and collision-free.
  - Incoming messages in a session topic map 1:1 back to `sessionId` with no alias table or prefix parsing.
  - When `pipe <session_id>` runs, the bridge posts the session title and status as the first message in that topic.

## Control Commands

Parsed in the `control` topic (supports optional `@bot` mention prefix):

| Command | Action |
|---|---|
| `list` / `sessions` | Lists sessions with full `id`, `title`, `status`, and `piped` flag |
| `pipe <session_id>` | Subscribes and forwards session events to topic `<session_id>` |
| `unpipe <session_id>` / `close <session_id>` | Detaches the session from Zulip forwarding (does not delete the session) |
| `piped` | Lists currently piped session IDs |
| `cancel <session_id>` | Sends `session/cancel` to abort an active turn |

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
  allowed_users:
    - "rick@example.com"
  max_requests_per_min: 160    # safely below Zulip's 200 req/user/min limit
  flush_interval_ms: 1500
```

## Security & Resilience

- **Allowlist:** Only messages from `allowed_users` (email) are processed in `control` and session topics.
- **Loop prevention:** Messages authored by the bot's own `bot_email` / `sender_id` are ignored.
- **Approval replies:** When a session has a pending permission request or question, numbered options are shown in the topic and matching numeric/keyword replies resolve it before treating text as a new prompt.
- **Event queue recovery:** Automatically re-registers the Zulip event queue on `BAD_EVENT_QUEUE_ID`.
