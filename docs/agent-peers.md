# Outbound agents and authentication

Status: `agent_peers`, `agent_open`, `agent_session`, `agent_prompt`, and `agent_close` are offered to the model. Token, password, and OAuth dials are implemented. A listen secret still admits a machine client when `web.auth` is on; a wrong secret is `401` and is not accepted on `/auth/*`. Google, GitHub, and GitLab sign-in is authorization code with PKCE. The provider subject is bound to a local user and success sets `drift_session`. Outbound OAuth uses a `127.0.0.1` loopback. Refresh tokens live only in `~/.drift/agent-oauth.json` and are used before the user is asked again. A prompt whose `_meta.brotherDepth` is 1 or more cannot call `agent_open`.

This document is the spec for two related pieces:

1. How a drift WebSocket listener admits a client (password, listen secret, and Google / GitHub / GitLab OAuth).
2. How this drift, acting as an ACP client, talks to another drift (`agent_open`, `agent_session`, `agent_prompt`, `agent_close`, `agent_peers`) without the model ever seeing a credential.

## Admission

A WebSocket client is admitted on the HTTP upgrade of `GET /acp`. Text frames are one JSON-RPC message each. `GET /status` stays open.

When `web.auth` has password credentials or configured OAuth providers, the gate is installed. It accepts either proof, and does not fall through:

1. A valid `drift_session` cookie admits the socket as that username. Password login and OAuth both end in this cookie. Browser requests still pass the Origin check.
2. Otherwise, if `--listen-secret` is set, `?token=` admits the socket as a machine client with no username. The compare is constant-time. A wrong token is `401`, not a second chance at the cookie.
3. Otherwise `401`.

The listen secret is the non-interactive credential. Leaving it unset disables listen-secret authentication; cookie-authenticated clients remain supported. A missing `Origin` is still allowed for a non-browser client. `POST /auth/login` and refresh/logout require the CSRF header; OAuth navigations use state and PKCE. The listen secret is never accepted on those routes.

OAuth is authorization code with PKCE (S256). Presets are Google, GitHub, and GitLab. The provider subject is bound to a configured local user. Success sets `drift_session`. The provider access token is not the drift session.

### OAuth-only configuration

The password table is independent of the OAuth account mappings. Mapping a
provider subject to a logical Drift username does not require a password
record with that name. Unmapped subjects are denied, and no account is
automatically registered. To disable password authentication, omit
web.auth.users or set it to an empty map while retaining the OAuth mappings:

```yaml
web:
  auth:
    users: {}
    oauth:
      public_url: https://drift.example.com
      github:
        client_id: YOUR_CLIENT_ID
        client_secret: YOUR_CLIENT_SECRET
        users:
          "12345678": admin
```

Register https://drift.example.com/auth/oauth/github/callback with the
provider. Google and GitLab use the corresponding provider name in the
callback path; Google subjects are OpenID sub values, and GitHub/GitLab
subjects are numeric user IDs. Map accounts to the same logical name only
when they should share a Drift identity. Do not set a listen secret if
OAuth should be the exclusive remote authentication method. The public
home page is at /, the privacy policy at /privacy, and the workspace at
/app. GET /auth/methods returns only the enabled mechanisms.

A refresh token is requested when the provider can issue one:

- Google: `access_type=offline` and consent so a refresh token is returned.
- GitLab: the token response includes `refresh_token`.
- GitHub: only for an app that issues expiring user-to-server tokens. A classic OAuth app access token is used until it dies, then the user is prompted again.

A rotated refresh token replaces the stored one. Refresh failure is `authentication expired` and does not include the token body.

## What the model is allowed to know

The model names a target and a method. It does not name a secret, and it does not see the login steps. Secrets never appear in:

- the tool result fed back to the model
- `messages.json` or the trajectory
- the provider request body
- a `session/update`
- logs of the credential response

`ask_user` is the wrong tool. Its answer is stored and sent to the model.

## `agent_open`

```json
{ "address": "127.0.0.1", "port": 8701, "auth": "token", "description": "planner brother" }
```

`address` is a hostname or an IP. No scheme, userinfo, path, or query. An IPv6 address is wrapped in brackets. `port` is 1–65535. `auth` is `token`, `password`, `google`, `github`, or `gitlab`. `description` is optional, at most 200 characters, and is a label. The tool text tells the model not to put a secret in it. `tls` is optional. It defaults off for `localhost`, `127.0.0.1`, and `::1`, and on otherwise. A non-loopback plaintext dial is labeled unencrypted on the user card.

New credentials require interactive approval for the exact endpoint and method. An existing authenticated connection or valid saved OAuth refresh token can be reused without a new prompt.

| `auth` | User action | Process action |
| --- | --- | --- |
| `token` | Types the listen secret into a masked field | `GET /acp?token=…` |
| `password` | Types a username and a masked password | `POST /auth/login`, then the upgrade sends the cookie |
| `google`, `github`, `gitlab` | Approves in the browser | A loopback redirect delivers the remote session cookie to this process |

In terminal chat, the browser sign-in notice waits for the callback without
reading stdin. Press Ctrl-C to cancel; do not type a numbered answer.
The authorization wait expires after three minutes.

Outbound WebSocket connections use TLS for `wss://` and honor
`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, and `NO_PROXY` (including
lowercase variants). Use an HTTP CONNECT proxy URL, for example
`HTTPS_PROXY=http://127.0.0.1:1080`. HTTP login/refresh requests honor
the same environment variables. An optional `proxy` parameter on
`agent_open` (or `--proxy <url>` on `/peer open`) overrides those
environment variables for that peer and is saved in `agent-peers.yaml`
without credentials. Default HTTPS/HTTP ports are omitted from the
Origin header.

A dismissed card writes nothing. HTTP 401 is `authentication failed` with no response body.

On success the process runs `initialize` only, then stores the socket in memory. No remote session is created. The model receives only:

```json
{ "agent_key": "a1", "address": "127.0.0.1", "port": 8701, "tls": false, "auth": "token", "description": "planner brother", "connected": true }
```

The same address, port, TLS flag, and auth method return the existing key. A new description replaces the old one. A different auth method is a different peer.

The key is not a secret and not a bearer token for the remote. It is the id of a record in `~/.drift/agent-peers.yaml`.

## agent_session, agent_prompt and agent_close

All require agent_key and an open connection. None accepts credentials.

### agent_session

Pass an explicit action. This tool does not accept prompt or notify.

| Action | ACP method | Additional arguments |
| --- | --- | --- |
| list | session/list | optional cwd, cursor, state |
| new | session/new | remote cwd |
| attach | _cc.leafai/session/attach | session_id (must already be active) |
| detach | _cc.leafai/session/detach | session_id |
| resume | session/resume | session_id |
| load | session/load | session_id |
| abort | session/cancel | session_id |
| close | session/close | session_id |
| delete | session/delete | session_id |

A connection may attach to multiple sessions. Drift advertises the attachment
extension in initialize's agentCapabilities._meta under
cc.leafai/sessionAttachment (version 1). Session/list includes both memory-only
and persisted sessions with _meta.active, _meta.running and _meta.connectionCount.

Explicit attach only subscribes to an existing in-memory session; it neither
restores state nor replays history, triggers lifecycle hooks, changes the
working directory, or interrupts the current turn. Same-owner observers
receive live updates but are not added to the interactive approval/client-tool
channels. A later prompt uses the regular interactive registration. Explicit
detach removes only this connection's subscription to the named session, never
closes or cancels it. Unknown or closed sessions cannot be attached. An
already attached connection is not duplicated.

### agent_prompt

Use the same messaging arguments as the local prompt tool, plus agent_key:

```json
{"agent_key":"a1","session_id":"SID","prompt":"Review the implementation.","mode":"async"}
```

`mode` works as it does for the local prompt tool:

| `mode` | The call returns | The reply |
|---|---|---|
| `async` (default) | at once, with a `task_id` | is added to this conversation when it arrives, and wakes the agent |
| `sync` | when the peer finishes | is the call's result |
| `notify` | at once, with a `request_id` | is not returned |

A pending `async` reply is a background task: it is listed by `/task`, counts
against the task limit, and `task_stop` stops waiting for it without stopping
the remote turn. It does not survive a restart of the sender. The reply is marked
as another agent's words, and a very long one is cut.

For a standard ACP peer that does not advertise Drift's queue extension, use
`async` or `sync`; `notify` is refused. A turn that another agent started can
only use `notify`, which is also its default, so that agents cannot wait for
each other or keep waking each other.

The client attaches an active remote session when the extension
is advertised, otherwise resumes an existing session. A persisted but
inactive session is resumed. Missing IDs are rejected; only the explicit new
action creates a session in the peer tools. A peer without the extension can
still use standard resume/load. A new prompt queues behind an in-flight turn
under Drift's existing prompt semantics; attach alone never does. For load,
the connection attaches and the agent emits history notifications; the tool
returns the load response rather than replaying that history into the local
model.

Concurrent RPC responses are routed by request ID; prompt text is routed by
session ID. Prompts to the same session are serialized; cancellation sends a
notification without waiting for that session's prompt lock. The remote
assistant text and stop reason enter the local transcript; credentials do not.

A disconnected peer must be reopened with agent_open. No failed prompt is
silently retried because it may already have executed remotely. OAuth
reconnection uses the stored refresh token when available.

agent_close disconnects the socket, preserving the peer record, credentials
and remote sessions. A subsequent agent_open reuses the same handle for
the same address, port, TLS flag and authentication method.

A prompt with brother depth set cannot open a new peer. The four tools are
special tools and cannot be invoked by code_exec.

## Peer cache

`~/.drift/agent-peers.yaml`, mode `0600`, written by an atomic replace. Missing file means no peers. A failed login writes nothing. A parse error reported to the model is the fixed text `agent-peers.yaml is invalid` and does not quote the file, so a hand-edited secret cannot bounce back into the transcript.

```yaml
peers:
  - key: a1
    description: planner brother
    address: 127.0.0.1
    port: 8701
    tls: false
    auth: token
    last_used: 2026-12-11T21:51:00Z
```

Unknown fields are rejected. Legacy remote_session_id fields are read for compatibility and discarded on save.

The record is written on successful agent_open; it has no remote session binding.

## `agent_peers`

No prompt and no dial.

```json
{
  "peers": [
    {
      "agent_key": "a1",
      "description": "planner brother",
      "address": "127.0.0.1",
      "port": 8701,
      "tls": false,
      "auth": "token",
      "last_used": "2026-12-11T21:51:00Z",
      "connected": false,
      "attached_sessions": []
    }
  ]
}
```

`connected` means this process has a live socket. Connected peers report attached_sessions and negotiated ACP capabilities.

## Refresh tokens

Refresh tokens are not peer metadata and are not credentials the peer file is allowed to hold.

They are stored only in `~/.drift/agent-oauth.json`, mode `0600`, keyed by `agent_key`. That file is the same kind of side file as `~/.drift/chatgpt_auth.json`. No tool reads it into a result. Its `Debug` output lists keys and not token values.

The access token and the remote session cookie stay in memory for the life of the socket. Passwords and listen secrets are not written to either file.

## Loopback OAuth

For `google`, `github`, and `gitlab`, this process binds `127.0.0.1` on an ephemeral port for the one `agent_open` in progress. The user opens the remote authorize URL. The remote may redirect to that loopback only (literal `127.0.0.1` or `::1`, exact path, single use, state bound to this attempt). The loopback page tells the user to close the tab and does not show the session value. The value is stored on the in-memory connection and sent as the cookie on the upgrade.

## Human-facing peer slash commands

The same connection manager is exposed in terminal chat and ACP clients via
the deterministic /peer command. These operations do not invoke the local LLM.
Peer handles and connections are shared with agent_open, agent_peers,
agent_session, agent_prompt and agent_close in the same Drift process.

| Command | Effect |
| --- | --- |
| /peer list | List remembered connections (alias: /peer) |
| /peer open ADDRESS PORT AUTH | Open and authenticate; optionally --tls, --no-tls, --description LABEL |
| /peer open a1 | Reconnect a remembered peer using its saved endpoint and auth method |
| /peer close a1 | Disconnect without closing the remote sessions |
| /peer a1 list | List sessions (alias: /peer a1) |
| /peer a1 list --active | List in-memory sessions, including idle sessions |
| /peer a1 list --running | List sessions with a prompt in progress |
| /peer a1 list --cwd PATH | Filter by remote working directory; paths containing spaces can be quoted |
| /peer a1 new CWD | Create a new remote session |
| /peer a1 attach SID | Subscribe to an existing live session |
| /peer a1 detach SID | Remove this connection's subscription |
| /peer a1 resume SID | Restore an existing session without replay |
| /peer a1 load SID | Load an existing session and display its text history |
| /peer a1 send SID MESSAGE | Prompt the specified session and wait for the response |
| /peer a1 send SID --notify MESSAGE | Prompt and return after acknowledged acceptance |
| /peer a1 abort SID | Abort only the running turn (cancel remains an alias) |
| /peer a1 close SID | Close the remote session, preserving persisted history |
| /peer a1 delete SID | Permanently delete after explicit interactive confirmation |

Never put credentials in a slash command. Token and password authentication
use masked terminal input or ACP credential prompts. OAuth uses the existing
browser callback and refresh flow; reopening a remembered peer reuses its
handle, not a previously bound session. All list pages are followed by the
slash command. For agent_session, the list action accepts optional state values
all, active, and running, and preserves the returned pagination cursor.

For terminal chat, /peer a1 enter SID switches the terminal to a named remote
session. Ordinary input is sent to that session without entering the local
model history. Live text updates are shown while the view is active,
including updates initiated by another client. /cancel or Ctrl-C sends a
remote cancellation. /leave (or /peer leave) returns to the local session,
without closing the remote session or disconnecting the peer. The view is
terminal-only: ACP clients use the explicit send operation. Peer connections
do not forward remote permission or filesystem/terminal requests; these are
rejected or cancelled, so approve remote work through an appropriate remote
client. Interactive mode requires the regular terminal editor, not /input's
shared keyboard mode.

Load requests issued by these peer commands include the optional
cc.leafai/replayBeforeResponse metadata flag so a supporting Drift server
provides a deterministic replay completion boundary. Older peers may return
before replay and therefore not provide all text history in the command's
result. Existing ACP clients retain their original response ordering.

### Opt-in local session sharing

Run these commands on the Drift instance that serves the local session:

| Command | Effect |
| --- | --- |
| /peer allow | Share the current local session |
| /peer allow SID | Share another active local session you own |
| /peer deny | Revoke peer access to the current local session |
| /peer deny SID | Revoke a particular local session's sharing grant |
| /peer allowed | List your shared local session IDs |

Local sessions are private by default. Drift peer clients advertise their
role during ACP initialization; the same policy also applies to explicit
attachment and legacy peer-origin prompts. Their session/list only returns
shared sessions, with the shared flag in metadata. Attach, detach, load,
resume, prompt, cancel, close, delete and session configuration operations
are checked on the serving agent, not just on the calling side.

Sharing remains restricted to the same authenticated owner. A session
explicitly created through a peer's new action is shared automatically so
that the peer can use it and reconnect to it. The serving user can revoke it.

Deny removes the grant, detaches peer connections from that session, and
sends a revocation notification. It does not disconnect unrelated sessions,
cancel an already-running turn, delete history, or close the local session.
Previously received data cannot be recalled. The client clears its attachment
cache and an interactive remote view stops displaying new messages.

The whitelist is intentionally in memory, scoped to the serving Drift process;
it survives peer disconnects but resets on server restart. Standalone chat
and a separately launched ACP service do not share a runtime. Run allow/deny
in the serving process via its local or ordinary ACP frontend. Normal ACP
frontends keep their existing owner access; the peer role marker is not a
separate credential or a security boundary against a client holding the
ordinary frontend's credentials.

## Session prompt queues and asynchronous communication

Every executing session has one FIFO queue shared by ordinary ACP prompts,
terminal prompts, input-source lines, scheduled wakeups and background
follow-ups. Pending requests never replace the active cancellation token.
A queue accepts up to 64 pending entries per session. Queue state is
process-local and is not persisted across restart.

- /abort (or /cancel) aborts only the current turn, leaving queued requests
  intact. ACP uses session/cancel; /peer a1 abort SID forwards it.
- /queue lists pending request IDs and their source, /queue remove ID removes
  one pending request, and /queue clear discards the pending queue.
- /prompt SID MESSAGE queues a literal message to another accessible active
  local session. The model can use session_list to discover such sessions
  and prompt to communicate with them. prompt takes mode: async (default),
  sync or notify, as described under agent_prompt. Synchronous wait cycles
  and self-targets are rejected. Local tools enforce the same owner; peer
  originated turns also require the target to be shared.
- agent_prompt takes the same mode. /peer a1 send SID
  --notify MESSAGE is its asynchronous terminal equivalent; human sends
  without --notify remain synchronous. A queue-capable peer advertises
  cc.leafai/sessionQueue version 1, and accepts the
  _cc.leafai/session/enqueue RPC with sessionId, prompt and notify. Acknowledged
  messages survive a sender disconnect; acceptance is not completion.
  Older peers without the capability retain synchronous ACP session/prompt,
  and reject mode notify rather than simulating reliable acceptance.
- The web composer always sends an ordinary prompt. Pending messages submitted
  by that browser connection have a lightning action that promotes the same
  ticket to the queue head and aborts the active turn atomically. The capability
  advertises _cc.leafai/session/promote and queueProgress. A stale promotion
  does not abort any turn; peer clients cannot promote. Progress is opt-in via
  cc.leafai/queueRequest and correlated to the submitting connection. Queue
  rows are not a persistent cross-client queue view.
- session/list reports queueLength alongside active and running. The queue
  completion notification carries the request ID and terminal status.
- Close/delete abort the active turn and discard pending requests before
  changing the session lifecycle. Abort does not roll back external effects.

Local session discovery currently covers active sessions only. Restoring
inactive local sessions safely requires durable ownership metadata.


### Migration from agent_talk

The former mixed-purpose model tool agent_talk has been replaced, not
advertised as an alias. Replace management calls with agent_session and an
explicit action (use abort in place of cancel). Replace messaging calls
with agent_prompt, removing the action field. If a caller depended on
synchronous completion, set mode to sync; the default is async. Update saved tool allowlists to name agent_session and/or
agent_prompt according to the required capabilities. The human-facing
/peer command syntax and ACP wire methods are unchanged.


## Session thinking level (ACP)

For providers/models with native thinking controls, session/new, session/load and
session/resume advertise _meta.thinkingLevel; _cc.leafai/provider/list reports
active.thinkingLevel. Set it via the standard session/set_config_option:

    {"sessionId":"SID","configId":"reasoning_effort","value":"high"}

The response acknowledges the selection. Options are model-specific and include
default, none (Off), on, minimal, low, medium, high, xhigh or max where supported. Default
uses the provider configuration or upstream default. A selection unsupported by
a newly selected/fallback model uses that model's default instead.

- OpenAI Responses and ChatGPT subscription: reasoning.effort.
- OpenAI-compatible reasoning models (including Gemini and GPT-OSS): reasoning_effort.
- DeepSeek and GLM 5.2+: native thinking/effort controls, with model-specific levels.
- Kimi K3: top-level reasoning_effort (low/high/max); Xiaomi MiMo and older
  GLM/Kimi hybrid models: native On/Off, not artificial depth levels.
- Alibaba Model Studio Qwen: enable_thinking + thinking_budget on older hybrid
  models, or reasoning_effort on newer models. Anthropic-compatible Qwen\n  endpoints use native thinking.budget_tokens or output_config.effort.
- Claude Sonnet 5.5/5, Opus 5/4.7/4.8, Haiku 5.5 and Fable/Mythos 5
  offer low, medium, high, xhigh and max; Sonnet/Opus 4.6 offer max but
  not xhigh, and Opus 4.5 offers low, medium and high.
- Claude models supporting effort, over API-key, native bearer, or compatible
  Messages transports: output_config.effort. Older budget-only Claude models
  are not advertised until signed thinking-block replay is supported.

For a custom gateway or model alias, set provider config thinking_control to
reasoning_effort, deepseek, qwen_budget, qwen_effort, anthropic_effort,
thinking_toggle, or disabled. The override must match the endpoint's native
protocol; it is not a prompt-based simulation. Upstream model restrictions
still apply. The configured reasoning_effort supplies the default.
The setting is stored per session and applied on each model request without
mutating the shared provider. No attachment or composer styling changes.

## Session attachments

Drift advertises ACP promptCapabilities.image and embeddedContext. A client
can append standard image content blocks (base64, MIME type, optional URI)
and resource blocks with inline UTF-8 text to session/prompt. Attachments
are admitted in the same queue as their accompanying prompt; attachment-only
prompts are allowed. Attached prompts are literal, not slash or shell commands.

The web picker accepts PNG, JPEG, WebP, GIF and UTF-8 text/source documents,
including pasted images. Limits are eight files, 4 MiB per image, 256 KiB
per text document and 8 MiB aggregate encoded attachment payload. Resource
URIs are labels only, never fetched or treated as server paths. Binary
embedded resources (including PDFs and office files) and resource links
are rejected rather than silently omitted. Native media is still subject
to the selected provider/model's modality support; audio is not advertised
by the browser. Images are validated and capped before generation.

User media is retained in the persisted session messages and reloaded on
resume. Text document contents are included in the user message. This
version stores the bounded media inline, increasing session storage size;
tool-result media remains transient. The attachment picker does not
require or introduce the mobile composer styling PR.
