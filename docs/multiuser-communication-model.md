# Multi-user drift: the communication model

Status: **decisions 1–9 answered (9a: option B or C; 9b: everything in one container).** What remains open is environmental, not a design choice: which isolation level a given deployment reaches. `docs/probes/drift_isolation_probe.py` measures that (§13.8). Nothing here is built except the `AgentLink` seam (§3, commit `283054f`).

Scope: one `drift` binary that can serve about 20 internet-facing users, each
isolated from the others, each with their own sandbox and their own provider
credentials. Single-user `drift` (stdio, or `--listen` on a laptop) must keep
behaving exactly as it does today.

---

## 1. Principles

1. **The supervisor holds secrets; the worker runs code.** Anything that can
   execute a model-chosen command lives in a sandbox with no credentials.
2. **The worker dials out.** A worker has no inbound port. Its only route is to
   the supervisor.
3. **Isolation is structural, not checked.** User A's frames can only ever reach
   A's worker, because that is the only socket they are on. There is no routing
   table keyed by a client-supplied id.
4. **One binary, roles by subcommand.** Single-user mode is the same code with
   both roles in one process, joined by a function call.
5. **Policy is decided and held where the model cannot reach it.** Anything
   that limits what the agent may do is enforced from the supervisor, which the
   worker cannot modify. See §8.
6. **No new wire protocol for the conversation.** Browser to worker is ACP, one
   JSON-RPC message per line, exactly as today. The supervisor pipes and
   filters it; it does not translate it.

## 2. Components

```
  Browser ──https/wss──▶ ┌──────────────────────────── SUPERVISOR ───────────────────────────┐
                         │ TLS, Origin check, login gate (drift-web-auth), web UI, keepalive │
                         │ worker registry: user ──▶ worker, lifecycle (start/stop/reap)    │
                         │ frame filter (policy), audit tap                                  │
                         │ LLM proxy: real credentials, OAuth refresh, concurrency/rate caps │
                         └───────┬─────────────────────────────┬──────────────────────┬──────┘
                    control WS   │              data WS (1/tab)│            HTTP(S)   │ LLM calls
                    (1 per user) │                             │                      │
                         ┌───────▼─────────────────────────────▼──────────────────────▼──────┐
                         │ WORKER  (one container per user, no credentials, no other route) │
                         │ ACP agent: loop, tools, shell, MCP, hooks, scripts, compaction,   │
                         │ plan, delegation, wakeups, ConnectionRegistry + ApprovalBroker    │
                         │ user volume: ~/.drift/sessions, project files                     │
                         └────────────────────────────────────────────────────────────────────┘
```

| | Supervisor | Worker |
|---|---|---|
| Trust | Trusted | Untrusted (runs model-chosen code) |
| Holds | TLS keys, user accounts, provider credentials, `auth.json`, audit log | One user's volume; a per-worker secret that identifies it |
| Does | Admit, route, filter, proxy LLM, start workers on connect and stop idle ones | Everything `drift acp` does today |
| Sees conversation text | Yes (it pipes it) | Yes |

## 3. What already exists (done, commit `283054f`)

`acp_ws.rs` is the front end. It reaches the agent through one trait:

```rust
trait AgentLink      { async fn open(&self, owner: Option<&str>) -> Box<dyn LinkConnection>; }
trait LinkConnection { async fn run(&mut self, out: LineSink, inc: LineStream); async fn close(self: Box<Self>); }
```

`InProcessLink` is today's behaviour. `close()` runs exactly once however `run`
ended, including when the transport drops `run` because the login ended or the
peer went silent. If `open` fails the browser gets a close frame with reason
`agent unavailable`.

A remote link implements the same two traits. The front end cannot tell the
difference.

## 4. The four channels

| # | Channel | Direction | Carries | Auth |
|---|---|---|---|---|
| C1 | Browser ⇄ supervisor | browser dials | Login (`/auth/*`), the web UI, then ACP over WebSocket | Cookie session via the gate (exists) |
| C2 | Supervisor ⇄ worker, **control** | worker dials, long-lived, 1 per user | `open{channel}`, `shutdown`, heartbeat carrying `busy{turns, background_tasks, pending_wakeups}` | Worker secret |
| C3 | Supervisor ⇄ worker, **data** | worker dials, 1 per browser connection | ACP lines, both ways, unmodified | Worker secret + channel id |
| C4 | Worker → supervisor, **LLM** | worker dials, many short requests | Provider HTTP requests, streamed responses | Worker secret as a header |

C2, C3 and C4 all terminate on **one supervisor port** (`wss://` / `https://`,
§4.1), told apart by path. A
worker is given exactly one reachable address, so its network policy is "this
host and port, nothing else" (plus the per-user egress proxy for whitelisted
destinations, which is a separate decision).

### 4.1 Transport security between supervisor and worker

All three worker channels use TLS (decision 6). The supervisor serves them with a
certificate issued by a private CA that it creates once and keeps; the CA
certificate is placed in the container read-only, and the worker trusts **only**
that CA for these channels. The workspace's TLS client already supports pinning
a root (`tokio-rustls` is a direct dependency), so C2 and C3 need nothing new.

**C4 needs one change.** The LLM leg goes through the provider crates, which use
`reqwest` with the bundled `webpki-roots` store and read no `SSL_CERT_FILE`, and
`aisdk` builds its own shared client with no hook for an extra root. A worker
therefore cannot reach an `https://` proxy signed by a private CA through the
existing provider code. Options:

| | How | Cost |
|---|---|---|
| (a) Loopback hop (**recommended**) | The worker runs a tiny listener on `127.0.0.1` inside its own container that forwards over C2's TLS to the supervisor. Providers use `base_url = http://127.0.0.1:PORT/...`. | One small forwarder in `drift-link`; no change to any provider code; the plaintext hop never leaves the container. |
| (b) Trust the CA in the provider HTTP clients | Add a `root_ca` setting to the provider config and apply it in each client; `aisdk`'s own clients (OpenAI-compatible, Anthropic, DeepSeek) cannot take it without a change to that dependency. | Touches 4 providers plus a fork or upstream change in `aisdk`. |
| (c) Plain `http://` on a private per-user network | No TLS on C4. | Rejected by decision 6. |

(a) satisfies "HTTPS if possible" for everything that leaves the container, and
the model-run code in the container could already read the same traffic from
inside it, so the loopback hop adds no exposure.

**Why a fresh data socket per browser connection, not a multiplexed control
socket.** Multiplexing needs framing, per-stream flow control and its own
failure handling. A socket per connection reuses the transport's ordering and
backpressure, makes `close()` mean "close this socket", and keeps the supervisor
a dumb pipe. Cost: one extra WebSocket handshake per tab, on a private network.

## 5. Identity at each hop

```
Browser ── cookie ──▶ [gate: admits, yields owner="alice"] ──▶ supervisor
supervisor ── owner="alice" ──▶ registry: alice ↦ worker W_a      (supervisor decides, never the browser)
W_a ── worker secret S_a ──▶ supervisor on C2/C3/C4                (S_a ↦ "alice", fixed at spawn)
```

- The owner is established **once**, by the gate, and never read from a frame.
- A browser cannot choose a worker. A client-supplied session id is looked up
  inside its own worker's volume, where another user's sessions do not exist.
- `S_a` is minted by the supervisor when it starts `W_a`, mapped to `alice` in
  the supervisor's registry, and handed to the worker **in a file, not the
  environment** (see below). A worker can only ever act as itself. Revoking is
  "stop the container and forget `S_a`".
- **Why not the environment.** The shell tool, hooks and MCP servers all
  inherit the worker's full environment (`Command::new("sh")` with no
  `env_clear`), so a model-run `env` would print it. The secret is therefore
  read once from a file that only the worker's own process can open (a `0400`
  file owned by a different uid than the one the shell tool runs as, or a
  descriptor opened at start and closed before any child is spawned), and the
  worker clears it from its own environment before it serves anything.
- **What leaks if it leaks anyway.** `S_a` lets the holder call the LLM proxy as
  alice and dial C2/C3 as her worker. The first is a cost and quota concern, the
  second is limited to alice's own channel. It is the same exposure as the
  model reading the user's volume, which it can by design.
- `S_a` doubles as the credential the worker's LLM client sends, via the
  existing `custom_headers` provider setting (e.g. `X-Drift-Worker: S_a`), so
  every provider type is handled the same way. The provider API key the worker
  holds is a meaningless placeholder; the spike proved the real key never needs
  to be in the container.

## 6. Flows

### 6.1 First connection of the day (cold start)

```
Browser          Supervisor                        Worker W_a (not running)
   │── login ───▶ gate admits alice
   │── wss ─────▶ link.open("alice")
   │              registry: no worker for alice
   │              start container, env S_a, URL ───▶ boots, dials C2 (control)
   │              ◀──────────────── control up ─────┤
   │              send open{channel=c1} ────────────▶ dials C3 /data/c1 with S_a
   │              pair browser socket ⇄ C3 socket
   │◀═══════════ ACP lines flow both ways, unmodified ═══════════▶ agent_component
```

If the worker is not ready within 30 s (decision 7) `open` returns
`Unavailable` and the browser gets `agent unavailable`; the UI already retries
with backoff.

### 6.2 A second tab, same user

Same as 6.1 from `open{channel=c2}` onward. Both data sockets terminate in the
**same worker process**, so both are connections of one `ServerState`. See §7
for why that matters.

### 6.3 A tab closes

```
Browser closes ─▶ supervisor closes C3(c1) ─▶ worker: run() ends ─▶ close() removes that
connection's registry entry and detaches its approval channel (existing code path)
```

The worker and its other tabs are untouched. The 60-second approval grace
period (existing) applies if that was the only tab with a pending question.

### 6.4 An LLM call

```
Worker agent loop ─▶ provider client (base_url = supervisor/llm/<name>/, header X-Drift-Worker: S_a,
                      placeholder api key) ─▶ supervisor:
   1. S_a ↦ alice ↦ alice's credential for <name>
   2. take alice's per-credential concurrency slot / rate limit
   3. replace auth headers; forward; stream the response back without buffering
   4. status codes pass through unchanged, so the worker's existing 429/5xx retry logic still works
```

The tool closures that aisdk runs inline stay in the worker; nothing but HTTP
crosses the boundary. Credential refresh (ChatGPT OAuth) happens here, under a
per-user lock, so two requests cannot burn a rotating refresh token.

### 6.5 Idle reap and wakeups (decision 4)

**A pending wakeup keeps the container alive.** The worker is stopped only when
it has been idle for **1 hour**, and idle means *all* of these are zero:

- open data sockets (tabs),
- running turns,
- background tasks and live delegations,
- **pending wakeups**.

The hour is counted from the moment the last of these ends. For a one-shot
wakeup that is when it has **fired and its turn has finished**; the idle clock
starts after that, not before it. A recurring wakeup is never "done", so it keeps
the container alive for as long as it recurs.

```
tab open, wakeup pending     → container alive (as today)
all tabs close, wakeup pending → container stays alive; the wakeup fires in it;
                                 its output is saved in the session and pushed to
                                 any tab that is connected (existing fan-out)
wakeup fires and finishes    → nothing pending: 1 h idle clock starts
1 h later, still idle        → supervisor stops the container
user connects before then    → same warm container, no cold start
```

The worker reports `busy{turns, background_tasks, pending_wakeups}` in its C2
heartbeat, so the supervisor's reaper decides from the worker's own count and
never has to know the schedule. **Nothing about wakeups is persisted or
scheduled by the supervisor**, and the supervisor never starts a container for a
wakeup: the container is already running because the wakeup is pending. This
removes the persistence step, the wake scheduler and the supervisor-side index
from the earlier proposal.

**What is lost, and when.** Wakeups remain in worker memory exactly as they are
in a single-user `drift` today, so they are lost if the container itself dies
(crash, OOM, host reboot, an operator stopping it). A supervisor restart does
not lose them: workers stay up and redial. Persisting them is possible later as
crash-recovery only; it is not needed for the behaviour above.

**An unattended turn is not a prompted one.** A wakeup firing with no tab open
has nobody to ask. From the existing code (`background_turn_prompters`, read, not
re-run): with no approver attached a permission gap is **denied at once**, and
`plan` mode still blocks mutations. So an unattended wakeup can only do what the
session's mode and allow-list already allow without asking.

**The cost of this choice.** A wakeup can be up to 24 h out (`schedule_wakeup`
accepts 60 s to 86400 s), so one pending wakeup pins a container for up to a day
and a recurring one indefinitely, with the user absent. Each firing is a model
call on the user's own credentials. That is decision 8.

## 7. Approval fan-out: the decision you asked to review

Context: when the agent wants to run a tool in `ask` mode it sends
`session/request_permission`. A user may have several tabs open. Today
(`drift-approval`, tested) the prompt goes to **all of the owner's tabs**, the
first answer wins, the others get a `permissionResolved` notice, a tab that
attaches later is shown the pending question, and a prompt nobody can answer
waits 60 s for the owner to return.

### Option A: fan-out stays in the worker (recommended)

The worker keeps `ConnectionRegistry` and the broker. Each tab is a connection
of the same `ServerState`. The supervisor is an opaque pipe.

```
agent ─▶ broker (in worker) ─▶ c1 ─▶ supervisor ─▶ tab 1
                            └▶ c2 ─▶ supervisor ─▶ tab 2
tab 2 answers ─▶ c2 ─▶ broker: first wins, sends permissionResolved on c1
```

- **Zero change** to the approval code or to the protocol; the existing
  broker tests (40) and approval e2e tests (15) keep their meaning.
- Per-connection ids stay per-connection (each data socket has its own JSON-RPC
  id space, as today).
- The supervisor can still **observe** every request and answer on the pipe for
  audit, and **gate** an answer (step-up auth) by holding a client response
  until a second factor passes, because it can see which request id an answer
  belongs to.

### Option B: fan-out moves to the supervisor

The worker would see exactly one connection per user (the supervisor), so the
supervisor must understand `session/request_permission`, copy it to every tab,
map ids between id spaces, pick the first answer, synthesise `permissionResolved`,
replay pending prompts to late tabs, and run the grace timer.

- It re-implements `drift-approval` against the wire format, in a second place.
- It couples the supervisor to ACP details that today only the agent knows.
- **Benefit:** the decision point is outside the sandbox. This is a smaller
  benefit than it looks: a prompt is a *safety* control against what the model
  does, not a boundary against a compromised worker, which can already run
  anything inside its own container whether or not it asks.

### Comparison

| | A: worker | B: supervisor |
|---|---|---|
| New code | None for fan-out | Re-implement broker + id mapping + replay |
| Reuses tested behaviour | Fully | No |
| Supervisor sees approvals (audit) | Yes, passively | Yes |
| Step-up auth before critical approvals | Yes, by gating the answer frame | Yes, natively |
| Policy: forbid `allow-always`, `critical_patterns` | Supervisor either way (§8) | Supervisor either way |
| Failure: worker dies mid-prompt | Prompt is lost, and so is the turn | Supervisor must notice and cancel |
| Risk of divergence between two implementations | None | Real |

**Recommendation: A.** B buys a decision point outside a boundary that approvals
were never meant to be.

## 8. Policy lives in the supervisor

Decision 2 was originally "policy in the worker from a read-only file". That is
withdrawn. A worker is the thing the policy constrains; if the worker applies
the policy, the worker (or whatever runs inside it) can change it. Policy is
therefore **decided and held by the supervisor.**

### 8.1 What the model can already do to a worker's own rules

Read in the code and then run against the built binary (probes in
`docs/probes/`; the last two rows are from reading the code only):

| Route | Result |
|---|---|
| `delegate` tool with `permission_mode` | **Escalates.** With `allow: ["fs:read:*"]`, a model that cannot run `shell_exec` directly in `enforce` or `plan` can call `delegate` with `permission_mode: bypass` (or `auto_approve`) and the sub-agent **runs the command with no prompt**. Reproduced in all four combinations; the control case (direct call) is denied. `delegate` is a special tool: it is not permission-checked, and the schema offers the model the whole mode enum. |
| `/mode bypass` in a `session/prompt` | **Reproduced** (`mode_and_shell_escape.py`): an `enforce` session reports `bypass` afterwards. It is a slash command inside an ordinary prompt, handled by the same function as `session/set_mode`. |
| `!<command>` in a `session/prompt` | **Reproduced** (same probe): in `enforce` with reads-only allowed, `!echo x > f` writes the file. By design, the permission system is skipped. |
| `hooks.yaml` in the user's home or project (code reading) | A hook can **deny** a call but its **allow** is ignored by the permission check (`Allow`/`Ask`/`None` fall through), so hooks cannot grant. They can run arbitrary commands, though, and the model can write the file. |
| Config on the user's volume (code reading) | `~/.drift/config.yaml` and the project config are read from the volume the model can write. A restarted worker would read whatever was written. |

The first row is the important one. The `/mode` and `!` rows need a *client* to
send the text, so a supervisor that parses prompts can stop them. The `delegate`
route is taken by the **model** on its own turn, and nothing on the wire
distinguishes it from ordinary tool use until the child has already run.

### 8.2 Where each control sits

| Control | Enforced by | How |
|---|---|---|
| Which modes exist and may be entered, `allow-always`, `critical_patterns` | **Supervisor** | The supervisor rewrites or rejects the frames that carry them (below) and holds the mode a session is allowed to be in. |
| Mode actually in force | **Supervisor verifies** | The worker already reports the effective mode on `session/new`, `session/load` and `session/set_mode` (`modes.currentModeId`); the supervisor compares it with the permitted set and closes the connection on a violation. A *delegation's* mode is not reported on any of these, which is why the `delegate` row below needs a worker fix. |
| `delegate` (and its companion `delegation_check`) | **Disabled by the supervisor's policy** | The policy file lists them in `disabled_tools`. The worker neither offers them nor runs them (§8.4). The supervisor treats any announcement of a disabled tool as proof the worker is not honouring policy and stops it (§8.3). |
| `/mode …` and `!…` inside `session/prompt` | **Supervisor** | It parses the prompt text with the same `parse_slash` / `parse_shell_escape` the worker uses (same binary, so they cannot disagree) and rejects the prompt before it reaches the worker. |
| Approval of a flagged call (step-up) | **Supervisor** | Holds the client's answer frame until the second factor passes. |
| `shell_exec`, MCP, hooks, scripts as the model's own tools | **Sandbox** | Policy cannot make these safe; the container, its mounts and its network are the boundary. |
| Config the worker reads | **Supervisor generates it** | Mounted read-only; user-volume config is ignored in multi-user mode. |

### 8.3 What a supervisor-side filter can and cannot see

The supervisor receives every client→agent frame, so it can reject:
`session/set_mode`, `session/set_config_option`, and `session/prompt` whose text
parses as `/mode <x>` or `!…`. These are exact and cannot be dodged by
re-encoding, because the supervisor and worker parse with the same function.

**Backstop for tools the worker should never run.** The supervisor also reads
`session/update` frames. A `tool_call` whose `_meta.toolName` is in the policy's
`disabled_tools` can only appear if the worker offered or ran a tool it was told
not to, so the supervisor stops the worker (and says so in the audit log)
instead of trusting its own filter to have been the only line of defence. This
turns a worker bug or compromise into a visible, contained event.

It can **not** see inside what the model decides to do, only the announcements
the worker sends back. That is why 8.2 pairs each model-reachable route with
either a worker change or the sandbox, and why the worker report in the second
row is needed: the supervisor checks the **result** (the effective mode) as well
as the **request**.

### 8.4 Worker changes this requires

Small, and all behind the `multiuser` feature or a config switch so the default
build is unchanged (the golden-wire test guards that).

**0. A worker never runs without a policy file.** `drift worker` refuses to
start if the file is missing, unreadable, unparseable, or writable by the worker's
own user, and exits non-zero (fail closed). The supervisor must provide it for
every container. This applies **only to the worker role**: a plain `drift` with
no policy file behaves exactly as it does today (decision 2). The ownership
check is a sanity check, not the protection; the read-only mount is.

**1. A policy file, written by the supervisor, mounted read-only.**

```yaml
# /run/drift/policy.yaml   (owned by root, mode 0444, on a read-only mount)
disabled_tools: [delegate, delegation_check]     # never offered, never run
permitted_modes: [enforce, ask, plan]            # bypass and auto_approve cannot be entered
allow_always: false                              # the "allow always" option is not offered
critical_patterns: ["shell:exec:rm *", ...]      # always need a fresh approval
disable_shell_escape: true                       # `!cmd` in a prompt
```

The container's mount is the only place the worker reads it from. Because the
file is on a read-only mount that the model's own commands cannot write, a
compromised or misled agent loop cannot loosen it; the supervisor, which wrote
it, is the only party that can change it (by starting a new container).

**2. `disabled_tools` is enforced at the point the tool *runs*, not only where it
is offered.** Special tools (`delegate`, `delegation_check`, `schedule_wakeup`,
`web_crawl`, …) are dispatched by name from the model's response
(`is_special_tool` → `execute_special_tool`), with no check against the list the
model was shown. A model can emit a name it was never offered (a hallucination,
or an instruction smuggled into a file it read), so hiding the tool from the
list alone would leave it callable. The worker therefore:

- omits disabled tools when it builds the tool list, **and**
- refuses a call to one before dispatch, returning an error result to the model
  and announcing nothing.

This second point is read from the code, not yet reproduced. The first test of
S2c pins it: a scripted model calls `delegate` while it is disabled and the
child must not start. Until that test exists, treat "removing it from the list is
enough" as unproven.

**3. `permitted_modes`** is applied in `apply_session_mode` (so `/mode` and
`session/set_mode` share it) and trims `delegate`'s `permission_mode` enum for
the case where delegation is allowed but escalation is not.

**4. The worker serves a config the supervisor generated**, not the user's, and
ignores `~/.drift/config.yaml` and `hooks.yaml` on the volume in multi-user
mode.

Which other special tools to put on `disabled_tools` is a policy choice, not a
code one. For reference: `schedule_wakeup` is what pins a container (decision
4); `web_crawl` makes outbound requests (governed by the egress proxy, not by
this list); `session_info_update`, `plan`, `ask_user` and `compact` are harmless.

### 8.5 Honest limits

- A supervisor that stops a worker on a violation stops the *session*, not a
  side effect already performed. That is why `delegate` is **disabled at the
  source** (8.4) and the supervisor's reaction is only a backstop: relying on
  the backstop alone would leave a race between the worker starting a child and
  the supervisor noticing.
- If the sandbox is escaped, none of this holds. Policy limits an honest-but-
  overreaching model; it is not a defence against code that has already escaped.

## 9. Failure behaviour

| Event | What happens | Survives |
|---|---|---|
| Tab closes | §6.3 | Everything else |
| Network blip on one tab | That tab's data socket drops; UI reconnects with backoff, supervisor opens a new data channel to the same worker, `session/load` replays | Session, other tabs, worker |
| Worker crashes / OOM | Control socket drops; supervisor closes all of the user's data sockets (browser shows "reconnecting"); next connect starts a new worker | Sessions on the volume; **lost:** the running turn, pending approvals and pending wakeups |
| Supervisor restarts | All sockets drop; workers redial control with backoff; browsers reconnect; **users sign in again** (login sessions stay in memory, decision 5) | Workers and volumes; **lost:** running turns |
| Wakeup comes due while the supervisor is down | Fires on time: the worker is still running and needs no supervisor to fire. Output waits in the session for the next connect | The wakeup |
| Container dies while a wakeup is pending | The wakeup is lost, as in a single-user `drift` today | The session on the volume |
| LLM upstream down or rate-limited | Status passes through; the worker's existing retry/nudge logic applies | Turn continues |
| Provider credential cannot refresh | Proxy returns the upstream 401 with a recognisable body; UI tells the user to re-upload `auth.json` | Session |
| Slow or stalled browser | The WS output queue is currently **unbounded** (`acp_ws.rs`); the supervisor pipe must be bounded and drop the connection when full, so one stalled tab cannot grow memory | Others |
| Worker secret leaked | Attacker can act as that user's worker only; revoke = stop container, forget secret | Other users |
| Worker tries another user's data | Impossible by construction: it has only its own sockets | n/a |

Known limit, unchanged by this design: a running turn lives and dies with the
connection that started it. A worker model makes the fix easier (the worker, not
the connection, could own the turn) but this proposal does not include it.

Existing behaviour to be aware of: `initialize` writes the client's capabilities
and extension tools into **process-wide** state. In a shared process that would
let user B's `initialize` overwrite A's. One worker per user removes the
cross-user hazard; two tabs of the same user still overwrite each other, as
today.

## 10. Decisions

| # | Question | Answer |
|---|---|---|
| 1 | Approval fan-out | **A: stays in the worker** |
| 2 | Where policy lives | **Supervisor** decides and writes it; the worker reads it from a read-only mount and enforces it; the supervisor verifies from the frames and stops a worker that violates it. `delegate` is **disabled** in the policy. §8 |
| 3 | One rendezvous data socket per tab, no multiplexing | **Agreed** |
| 4 | Wakeups | **A pending wakeup keeps the container alive.** The 1 h idle clock starts after nothing is pending (for a one-shot, after it fires). Fires in the live container; output goes to connected tabs and the session. No persistence, no wake scheduler (§6.5) |
| 5 | Login sessions across a supervisor restart | **In memory**; users sign in again |
| 6 | Worker ⇄ supervisor transport | **HTTPS/WSS** (§4.1). C4 needs the loopback forwarder, option (a) |
| 7 | Cold-start budget | **30 s** |
| 8 | Limits on how long and how often a wakeup may pin a container | **As proposed:** at most 10 pending wakeups per user; recurring interval of at least 5 minutes in multi-user mode; a container held only by wakeups (no tab, no turn) stops pinning about 24 h after the user was last present, and the remaining wakeups are dropped with a note in the session. All configurable. |

Follow-ups created by the answers, for S2 and S3:

- **`delegate` is disabled by policy** in multi-user mode (§8). The same hole in
  the single-user build is a separate decision (§12).
- **Policy file is mandatory for a worker, absent for plain `drift`** (§8.4 item 0).
- **Wakeups pin containers** (§6.5), so the cost of an absent user needs a ceiling.
  That is decision 8, answered "as proposed". Defaults, all configurable:
  - at most **10 pending wakeups** per user;
  - a recurring interval of at least **5 minutes** in multi-user mode (today's
    floor is 60 s);
  - a **maximum pin time**: a container held only by wakeups (no tab, no turn)
    stops pinning after, say, **24 h** since the user was last present, and the
    remaining wakeups are dropped with a note in the session. This is what bounds
    a forgotten recurring wakeup.

- **Secret delivery:** by file, cleared from the environment before serving (§5).
- **Loopback forwarder** for the LLM leg (§4.1).
- **Cold start is now 30 s**, which is longer than the UI's current patience; the
  reconnect banner should say "starting your workspace" rather than "reconnecting".

## 11. How this maps to the steps

| Step | Delivers | Needs from §10 |
|---|---|---|
| S1 | `AgentLink` seam (**done**, `283054f`) | none |
| S2 | `drift worker` role + new crate `drift-link` (feature `multiuser`): TLS control and data sockets, bridge to `agent_component`, secret-from-file, read-only config override, loopback LLM forwarder | 1, 3, 6 |
| S2c | Worker side of policy (§8.4): mandatory policy file (fail closed), `disabled_tools` enforced at dispatch, permitted modes, generated config; behind the `multiuser` feature | 2 |
| S2d | Worker `busy` report in the C2 heartbeat (turns, background tasks, **pending wakeups**) and the wakeup limits of decision 8 (pending cap, minimum recurring interval, maximum pin time), behind the `multiuser` feature so single-user wakeups are unchanged | 4, 8 |
| S3 | Supervisor role: private CA, worker registry, `RemoteLink`, **policy frame filter and effective-mode check (§8)**, audit tap, idle reaper (1 h, driven by the worker's `busy` report, §6.5), the wakeup limits of decision 8, 30 s cold-start budget; tested with plain local worker processes, no Docker | 1, 2, 4, 7, 8 |
| S4 | LLM proxy: streaming, per-credential limits, ChatGPT refresh and lock, worker secret as identity | 5 |
| then | Docker/gVisor launcher (just "start the worker in a container"), per-user credentials and `auth.json` upload, auth chain, policy and step-up | 2 |

The default build contains none of this: `drift-link` is behind the `multiuser`
feature, and without it `drift` behaves exactly as it does today (guarded by the
golden-wire test recorded from the pre-web release).

## 12. `delegate` in the default (single-user) build

**Decided: unchanged.** Without a policy file `drift` behaves as it does today,
including `delegate` accepting a model-chosen `permission_mode` (§8.1). The
protection exists only where a supervisor provides a policy file, which a
container's worker is required to have (§8.4 item 0). I am not adding a
`--policy` option to plain `drift`; if you later want one, it would be a new,
opt-in flag and would not change the default.

## 13. When drift cannot reach a container runtime

Premise: drift itself runs in an unprivileged container (non-root or all
capabilities dropped, no Docker socket, no Kubernetes API). The design above
assumed the supervisor can "start a container per user". Without a runtime it
cannot, so the isolation has to come from somewhere else. Probes are in
`docs/probes/` (`same_container_users.sh`, `same_container_hardening.sh`,
`landlock_confinement.py`, `unprivileged_confinement.py`, `uid_per_worker.py`);
everything below was run on Linux 6.8 (arm64, Docker 29 on Colima, default
seccomp profile) unless marked *not tested*.

### 13.1 Option A: the operator provisions one worker per user (not used: decision 9b requires one container)

The worker already **dials out** to the supervisor (§1, §4), and the supervisor
only needs a worker to connect, not to have created it. So the "launcher" does
not have to be the supervisor. The operator declares one worker container per
user in whatever deploys drift (compose, Kubernetes StatefulSet, Nomad), each
with its own volume, its own secret and its own resource limits:

```
deployment (operator-owned)           supervisor container (no runtime access)
  worker-alice  [vol alice, secret Sa]  ──dials out──▶  registry: Sa ↦ alice
  worker-bob    [vol bob,   secret Sb]  ──dials out──▶  registry: Sb ↦ bob
```

- **Isolation is the real one**: separate kernel namespaces, cgroup memory/CPU/pid
  limits, a separate filesystem and network policy per user, enforced by the
  orchestrator, not by drift.
- **No change to the protocol, policy or flows in §4–§9.** Only §6.1's "start
  container" step disappears: the worker is already running (cold start 0 s).
- **Cost**: users are declared by the operator, not created on demand; idle
  workers are always on (a small footprint when idle, or scaled to zero by the
  orchestrator, in which case it is the orchestrator that cold-starts them).
  The supervisor's idle reaper (§6.5) becomes advisory or is turned off.
- Fits "about 20 users" well.

### 13.2 Option B: confine workers from inside one container

If the operator cannot provision a container per user, each worker can confine
**itself** before it runs anything. Layers, in order of how much they gave in the
probes (hardened container: uid 1000, `--cap-drop ALL`, `no-new-privileges`,
read-only root, default seccomp):

| Layer | Needs | Measured effect |
|---|---|---|
| **Landlock** (files + TCP) | kernel >= 6.7 for TCP rules (>= 5.13 for files); no privilege | With the same uid, a worker read the supervisor's `0600` credentials and other workers' files and `/proc/<pid>/environ`: **all blocked** once Landlock was applied. TCP to other local ports, the internet, and `bind()`: **blocked**; connect to the one granted supervisor port: allowed. Inherited across `exec`, irreversible. |
| **seccomp** (self-applied filter) | none | Blocked UDP, raw and netlink sockets, `AF_UNIX`, `ptrace` and `process_vm_readv`, which Landlock does not cover. Ordinary `socketpair` for a worker's own processes still worked. |
| **A uid per worker** | `CAP_SETUID` + `CAP_SETGID` (+ `CAP_KILL`) on the *supervisor only* | Cross-worker file, `/proc`, signal and credential access all denied by plain Unix permissions, even without Landlock; the supervisor cannot be signalled. After the drop the worker has **zero** capabilities and cannot regain root. Docker's default set includes these three capabilities; a "drop everything" or `runAsNonRoot` deployment does not. |
| `RLIMIT_NPROC` / `RLIMIT_AS` per uid | a distinct uid | A fork bomb stopped at 39 of 40 processes while the supervisor kept forking (20/20). A 600 MB allocation failed under a 300 MB cap. `RLIMIT_AS` limits address space, not resident memory, so it over-restricts runtimes that reserve a lot of virtual memory (JVM, Go). |

What this option **cannot** do, measured or by construction:

- **Without a distinct uid, a worker can signal the supervisor and other
  workers.** `kill -0` succeeded against both even with Landlock and seccomp
  applied (the "signal" scope arrives with Landlock ABI 6, kernel >= 6.12, *not
  tested*). With only an all-capabilities-dropped, non-root container there is no
  way to get a distinct uid (user namespaces are blocked: `unshare` and
  `bubblewrap` both failed), so this gap stays.
- **No per-user cgroup**: the cgroup filesystem is read-only in the container, so
  per-user CPU and resident-memory caps do not exist. One user can exhaust the
  container's memory and take everyone, the supervisor included, down. CPU can only
  be capped per process (`RLIMIT_CPU`), not per user.
- **No per-user disk quota**: Landlock limits where a worker writes, not how much.
  A size-limited volume per user has to be provided from outside.
- **One shared kernel and one shared network namespace.** A kernel bug in a
  syscall the filters allow gives container root, and everything that container
  holds. `/proc/net`, the process list and the account list stay visible.
- **A supervisor with `CAP_SETUID` is root in the container**, which is exactly
  the thing a worker escape would want. Landlock, seccomp and the dropped uid
  protect against an honest-but-overreaching model, not against a kernel exploit.
- *Not tested:* gVisor (`runsc`) as the outer sandbox. Whether it implements
  Landlock, and how it treats the self-applied seccomp filter, must be checked
  before relying on this combination.

**Mitigation that does not need a runtime:** split into two containers started by
the operator, a **supervisor container** (TLS keys, login, provider credentials,
audit log) and a **worker-host container** (all users' workers, confined as
above). A worker escape then yields the worker host, which has every user's volume
but no credentials. The two already talk over the network (§4), so this is
configuration, not code.

### 13.3 What it changes in the plan

| | A: operator-provisioned | B: self-confinement |
|---|---|---|
| Runtime access needed by drift | none | none |
| Real per-user memory/CPU/disk/network limits | yes | no (see above) |
| New code | none beyond S2-S4 | a `confine` step in `drift worker` (Landlock + seccomp + uid drop), about the size of the probe; behind the `multiuser` feature |
| Users created on demand | no (operator adds a worker) | yes |
| Blast radius of a kernel bug | that user's container | the whole worker host (but not credentials, if split) |

Decision 9 chose B or C in one container (§13.6), so A is recorded for completeness and not planned. The policy file (§8) and the loopback LLM forwarder (§4.1) apply to
both unchanged.

### 13.4 Decision needed (answered in 13.6)

9. **Which deployment is the target?** (a) operator-provisioned workers, (b)
   self-confinement in one container, or (c) both. Under (b), is a supervisor
   with `CAP_SETUID`/`CAP_SETGID`/`CAP_KILL` acceptable in your environment? If
   not, workers share the supervisor's uid and the signalling gap in 13.2 remains.

### 13.5 Option B with a privileged supervisor container

Probe: `docs/probes/privileged_supervisor.sh` (+ helpers), run in
`docker run --privileged` on the same Linux 6.8 host. *Not tested:* Kubernetes
`privileged: true`, rootless Docker/Podman, any host other than this one.

With full capabilities the supervisor can give **each worker its own uid, cgroup,
network namespace, pid namespace, mount namespace and size-limited volume**, which
is the isolation a container per user would give, minus a separate kernel.

| Per worker | How | Measured |
|---|---|---|
| uid / gid | `setpriv --reuid N --regid N --clear-groups` | distinct uid; cross-worker files and signals denied by plain Unix permissions |
| Memory | cgroup `memory.max` (+ `memory.swap.max=0`) | a 400 MB allocation under a 150 MB cap was **OOM-killed inside the worker's cgroup** (`oom_kill 1`); the supervisor was unaffected |
| Processes | cgroup `pids.max` | forks stopped at 37 of 40 (shell and python already counted); the supervisor kept forking |
| CPU | cgroup `cpu.max` | `50000 100000` gave a measured **0.50** CPU share |
| Network | network namespace + one veth to the supervisor | reached the supervisor's address on its own veth; **blocked** from the supervisor's loopback, from another user's veth address, from the internet, and UDP. No route, no `CAP_NET_ADMIN`, cannot add a device |
| Filesystem | `pivot_root` into a minimal tmpfs root: read-only `/usr`, the worker's own volume, a 30 MB `/tmp`, four device nodes | another user's volume and the supervisor's credentials **do not exist** in the worker's view; 4 processes visible; devices: null, zero, urandom, full |
| Disk | loop-mounted ext4 image per user | 50 MB image = 42 MB usable, enforced by the filesystem |
| Privilege | `--bounding-set=-all --inh-caps=-all --no-new-privs` | caps 0, `NoNewPrivs 1`; `mount` and `ip` refused |

**One result that matters most: a uid drop alone is not enough in a privileged
container.** The control ran the worker as uid 20001 *without* dropping the
bounding set or setting `no_new_privs`. It kept the full bounding set
(`CapBnd 000001ffffffffff`), and a setuid-root binary it ran came back with
**euid 0 and every capability**. With `--bounding-set=-all --no-new-privs` the
same binary stayed at euid 20001, caps 0. The launcher must always apply both.
(The binary was a planted copy of `python3`, standing in for any setuid-root
program with a bug; the container also ships eight real ones.)

**Superseded by decision 9b (one container).** The split below into two *containers* is rejected; §13.7 and §13.8 replace it with two *processes* in separate pid+mount namespaces, and with a launcher that holds a small capability set instead of `--privileged`. The measurements in the table above still stand.

**What privilege costs.** A privileged container is close to root on the host: an
escape from it is a host compromise, and it exposes the host's devices and
cgroup tree to everything running in it. That is the opposite of what we want
from the component that holds provider credentials. So do **not** make the
credential-holding supervisor the privileged one. Proposed split (untested as a
whole; each half was tested separately above):

```
  supervisor container (unprivileged)        launcher container (privileged)
  TLS keys, login, provider credentials,     NO credentials, NO public port.
  audit log, LLM proxy, policy writer        Receives "start worker for alice" over a local socket,
  ── dials/accepts workers ──               creates uid+cgroup+netns+mntns+volume, execs `drift worker`.
        ▲                                     The worker inside dials the supervisor over its veth.
        └──────────────── worker (alice) ◀────────────────────┘
```

The launcher is small and can be reviewed line by line; the supervisor never
needs a capability. A launcher compromise still yields the host, so it must not be
reachable except from the supervisor (a local unix socket with a fixed command
set: start, stop, resource limits; never "run this command").

**What stays true.** One shared kernel: a kernel bug in a syscall the worker may
call reaches host root, in this option and in a plain container alike. gVisor
would shrink that, but Landlock/cgroup/netns inside it are *not tested*. Memory
limits are cgroup `memory.max`, so resident memory is bounded, which `RLIMIT_AS`
could not do.

### 13.6 Decision 9, as answered

**9a:** option B (launcher-built isolation) or option C (self-confinement); **9b:**
everything must live in one container. Option A (operator-provisioned
container per user) and the two-container launcher split are therefore not used.
What each deployment can reach is decided by what its container is allowed to do,
which §13.8 measures.

### 13.7 One container (decision 9b) - settled results, and what is still open

Probes: `onebox.sh`, `onebox2.sh`, `onebox3.sh`, `pivot_root_matrix.sh`,
`chroot_jail.sh`, `userns_launcher.sh`. Host: Ubuntu 24.04, Linux 6.8, arm64,
Docker 29 under Colima. **Corrections to earlier readings are marked.**

**Superseded in this section:**

- Earlier (during testing, not in this document) I read "host sysctls writable"
  as a flaw of the capability set. **That was my harness**: a container started
  with `CAP_SYS_ADMIN` has `core_pattern`, `modprobe` and `sysrq-trigger`
  read-only (`EROFS`). It only became writable when the *process itself* mounted
  a fresh `/proc` (as the `--mount-proc` flag did). Holding `CAP_SYS_ADMIN` lets a
  compromised launcher do that on purpose, so the risk is real but it is a
  capability-holder risk, not a default exposure. The same holds for mounting a
  fresh cgroup2 below.
- Earlier I called the cgroup and `pivot_root` failures "provisional". Now:

| Question | Result |
|---|---|
| Can a launcher create per-user cgroups with only `SYS_ADMIN`, no `--privileged`? | **Yes, by mounting its own cgroup2.** The container's `/sys/fs/cgroup` is read-only, but `mount -t cgroup2 none /mnt/cg` gives a read-write view; with `+memory +pids +cpu` delegated, `memory.max=64M` OOM-killed a 200 MB allocation (`oom_kill 1`). So memory, process and CPU caps do not require `--privileged`. |
| `pivot_root` | **Refused only by Docker's default seccomp profile.** With `seccomp=unconfined` or `--privileged` it works; with default seccomp it fails with `EPERM` even holding `SYS_ADMIN` (kernel gates it on a capability set the default profile withholds). A bind-mounted minimal root plus `chroot` gives the same isolation under default seccomp (below). |
| Docker's **default AppArmor** profile (`docker-default`) | **Blocks the whole approach.** Under it, with `SYS_ADMIN` added, `mount` of tmpfs/proc/cgroup2 fails ("cannot mount ... read-only"), `unshare -m` fails ("cannot change root filesystem propagation") and `ip netns add` fails. The container needs `apparmor=unconfined` (or a custom profile that allows mounts) as well as the capabilities. |
| Loop devices (size-limited volumes) | **Not available**: no `/dev/loop*` in a non-privileged container; `mount -o loop` is refused. A size-limited `tmpfs` per user works (`size=16m`: write of 40 MB stops at the cap), but it is memory-backed and counts against the container's RAM. Disk quotas for real files need the operator to mount one volume per user from outside. |
| Does a root **launcher process** next to an **unprivileged supervisor process** protect the supervisor's credentials? | **Only if they are in separate pid + mount namespaces.** In the *same* namespaces, a compromised launcher that holds `SETUID` and `CHOWN` read the supervisor's environment and credentials (by becoming its uid, or `chown`-ing the file) even though `SYS_PTRACE`/`DAC_OVERRIDE` were withheld. In separate namespaces it could not find the supervisor (1 process visible) or its tmpfs (`ENOENT`). From the entrypoint's pid namespace it could see the supervisor but `open(/proc/PID/ns/mnt)`, `/proc/PID/root` and `setns` were all `EACCES`. |
| Worker with bind-mounted minimal root + `chroot` + netns + pid ns + uid + no caps (`chroot_jail.sh`) | Other users' volumes and `/run/supervisor` do not exist (`ENOENT`); `/usr` read-only; 30 MB tmpfs `/tmp` stopped a 40 MB write; the classic chroot escape, `mount`, and `setuid(0)` all `EPERM`; reached only the supervisor on its own veth; internet unreachable; **1 visible process** (own pid namespace). |
| **Unprivileged launcher using user namespaces** (zero capabilities, non-root) | **Blocked on this host.** `unshare -U` works but writing `uid_map` fails: Ubuntu 24.04 ships `kernel.apparmor_restrict_unprivileged_userns=1`. On a host with that sysctl at 0 it would likely work and would need *no* capability and no AppArmor relaxation, which is much safer; **not tested** because changing it changes the VM that also runs your other containers. |

**What this means for a single container.** Two realistic profiles:

1. **Capabilities profile** (works here): the container is started with
   `SYS_ADMIN NET_ADMIN SETUID SETGID KILL CHOWN SYS_CHROOT SETPCAP` plus
   `apparmor=unconfined` (and `seccomp` default is fine thanks to the chroot
   route). The launcher is a separate **process** in its own pid + mount
   namespaces, with the capabilities; the supervisor is another process, an
   unprivileged uid, in its own namespaces, holding the credentials; each worker
   is built by the launcher (uid, cgroup, netns+veth, mount ns + chroot, tmpfs
   volume or operator volume, no capabilities, `no_new_privs`).
   Trade-off: `SYS_ADMIN` plus no AppArmor confinement is a large grant. A launcher
   compromise is container root with the ability to mount a fresh `/proc` and
   write host-global sysctls, i.e. a path to the host. The launcher must therefore
   be tiny, take no input except a fixed command set from the supervisor, and be
   in its own pid/mount namespaces.
2. **Unprivileged profile** (option C, §13.2): non-root, no capabilities, default
   AppArmor and seccomp. No per-user cgroups, no namespaces, no signal isolation
   from the supervisor. Landlock + seccomp + (if available) rlimits.
   Smaller grant, weaker limits.

**Open for the host you deploy on** (I can only test this one):

- whether `kernel.apparmor_restrict_unprivileged_userns` is 0 or can be set to 0
  (then a third profile appears: zero capabilities, non-root, user namespaces);
- whether your runtime lets you set `apparmor=unconfined` and add `SYS_ADMIN`;
- kernel version for Landlock features (TCP rules need 6.7+, signal scoping 6.12+).

### 13.8 Measuring what a deployment can reach: `drift_isolation_probe.py`

Because the achievable isolation depends on the container's flags, the host
kernel and the host's AppArmor settings, drift should measure it, not assume it.
`docs/probes/drift_isolation_probe.py` (Python 3 standard library, Linux only) is
run inside the container, as the user drift will run as:

```
python3 drift_isolation_probe.py            # report
python3 drift_isolation_probe.py --json     # for tooling
python3 drift_isolation_probe.py --require 2   # exit 1 below level 2: usable as a startup gate
python3 drift_isolation_probe.py --aggressive  # also enforce a memory limit on a throwaway cgroup
```

**How it stays trustworthy.** It *attempts* each layer in a forked child and
reports what happened; it never infers from capability bits, because AppArmor,
seccomp and sysctls each refuse actions the capabilities allow (§13.7). A missing
helper tool is reported as `?` (not tried), never as a refusal. A refusal carries
its cause where it can be told (seccomp, AppArmor, a sysctl, a missing
capability, masked `/proc`, no loop devices). It writes nothing to `/proc/sys` or
`/sys`; it creates only throwaway directories and namespaces and removes them
(checked: 0 leftover directories or cgroups after a run, ~0.5 s).

**What it reports**: 17 checks, a level, the usable launcher profiles, the ordered
list of restrictions `drift worker` should apply there, the gaps that remain, a
*compensating policy* (the less the environment can confine, the less the agent
is allowed to do), and how to raise the level.

| Level | Meaning | Profiles |
|---|---|---|
| 0 | Nothing confines a worker. Do not host untrusted users. | none |
| 1 | Self-confinement: Landlock (files, TCP) + seccomp + dropped capabilities. Shared kernel view, no namespaces, no per-user CPU/memory cap. | L |
| 2 | Per-user namespaces (private root, own pid and network namespace), no per-user cgroup limits. | U |
| 3 | Per-user namespaces **and** cgroup limits (memory, pids, CPU). | P, or U with cgroups |

Profiles: **U** zero-capability user-namespace launcher; **P** capability launcher
(a tiny separate process in its own pid + mount namespaces holding `SYS_ADMIN`,
`NET_ADMIN`, `SETUID`, `SETGID`, `KILL`, `CHOWN`, `SYS_CHROOT`, `SETPCAP`);
**L** each worker confines itself.

**Measured matrix** (Ubuntu 24.04, Linux 6.8 arm64, Docker 29 under Colima;
`isolation_probe_matrix.sh` checks each row against these expectations and exits
non-zero on a mismatch; all 7 pass):

| # | Container flags | Level | Profile |
|---|---|---|---|
| 1 | docker default (root) | 1 | L |
| 2 | non-root, `--cap-drop ALL`, `no-new-privileges`, read-only | 1 | L |
| 3 | + `SYS_ADMIN` & co, **default AppArmor** | 1 | L (pid/net ns work, mounts refused) |
| 4 | + `SYS_ADMIN` & co, `apparmor=unconfined` | 3 | P |
| 5 | + `seccomp=unconfined` as well | 3 | P (`pivot_root` also works) |
| 6 | `--privileged` | 3 | U, P, L |
| 7 | non-root, zero caps, seccomp+AppArmor unconfined, host sysctl `apparmor_restrict_unprivileged_userns=1` | 1 | L |
| 7' | row 7 with the host sysctl at **0** (temporarily; restored to 1 and verified) | **2** | **U** |
| 7'' | row 7' plus `systempaths=unconfined` | 2 | U, plus a working per-worker `/proc` |

Facts this produced that the plan depends on:

- **Profile U needs no capability but needs two things from the platform**:
  `seccomp=unconfined` (Docker's default seccomp blocks `unshare`; with the
  default profile and the sysctl at 0 it stays at level 1) and the host sysctl at
  0. It reached level 2, not 3: in that row the cgroup check failed for a non-root user. I did **not** test a platform-delegated cgroup subtree, so whether profile U can reach level 3 that way is untested; the probe would show it (`cgroup_write`).
- **Docker's default AppArmor profile is the single biggest blocker** for the
  capability route (row 3 vs 4): with it, mounts and `unshare -m` fail even with
  every capability the launcher needs.
- **A worker's own `/proc`** (so it sees only its own processes) needs
  `systempaths=unconfined` in both routes; without it a fresh procfs is refused
  because Docker masks 12 paths under `/proc`. The probe reports this as a gap
  with the remedy.
- **Row 7 is the case to watch**: it is the most restrictive realistic
  deployment and it lands at level 1. Whether it can be raised depends on a host
  setting, not on drift.

**Defects the verification found in the probe itself** (kept here because they
were the kind that would have given a wrong answer):
a first version offered profile U on no row at all, because the check stopped
before building the worker root; it also reported "denied" for the expected
read-only error; it hid a `cgroup_limits` result behind the cgroup v2
"no internal processes" rule (controllers can only be enabled once the
container's own processes sit in a leaf), and a cleanup change briefly broke the
cgroup check. Each was found by comparing the probe with a direct measurement,
not by reading the code.

**Not covered by the probe**: kernel bugs in permitted syscalls (nothing here
helps), gVisor, Kubernetes-specific admission policies (PodSecurity can forbid
`SYS_ADMIN` outright), and whether the *launcher* is correct. The probe says what
the environment allows, not that drift uses it correctly.

#### How the restriction plan is used

`drift worker` reads the probe's result at startup and refuses to serve below the
level the operator configured (`--require`, default 1). Then it applies, in this
order, only the restrictions that were measured to work: own uid and gid;
**drop the capability bounding set and set `no_new_privs` before `exec`** (a uid
change alone lets a setuid-root binary regain root, measured in §13.5); private
mount namespace with a minimal root; own pid and network namespace; Landlock
(files, and TCP to the supervisor only); seccomp (no ptrace, no `AF_UNIX`, UDP,
netlink or raw sockets); a per-user cgroup. What the environment cannot do is
compensated in the **policy file** the supervisor writes (§8): `delegate` is
always disabled; at level 1 `ask` mode is not offered and every shell, file write
or fetch needs a fresh approval; at level 0 only read-only tools remain; without
cgroup limits wakeups are tightened (at most 3 pending, recurring no more often
than every 15 minutes).

### 13.9 Your concerns, and where each is answered

| Concern | Answer | Status |
|---|---|---|
| Drift runs in an unprivileged container with no runtime access | The supervisor does not start containers. Workers are built inside the one container by a launcher (§13.5, §13.7) or confine themselves (§13.2) | Designed; **not built** |
| Use a Unix account per user instead of a container | Measured (§13.2): protects files, `/proc/<pid>/environ` and ptrace, but not network, CPU/memory, disk or the kernel. Becomes adequate only with the layers in §13.8 | Answered with measurements |
| Option B or C; everything in one container | Adopted (§13.6). The two-container split is rejected | Decided |
| Can a privileged supervisor give each user a different uid | Yes, and a cgroup, network and mount namespace too (§13.5). A uid alone is not enough: capabilities must be dropped and `no_new_privs` set | Measured |
| "Detect privilege options to decide how secure we can achieve, then restrict the agent" | `drift_isolation_probe.py` (§13.8): measures, scores, and emits the restriction plan and a compensating policy | **Built and verified** on 9 container profiles; the `drift worker` code that consumes it is **not built** |
| The worker must not be able to modify its own policy | Policy is written by the supervisor, read-only mount; the supervisor also checks announcements and stops a violating worker (§8) | Designed; **not built** |
| The model can escape through `delegate` | Reproduced against the real binary (§8.1). Disabled by policy in multi-user mode. **Single-user `drift` is unchanged**, as you decided | Confirmed; mitigation designed |
| Is hiding `delegate` from the tool list enough | **Unproven.** Special tools dispatch by name; S2c's first test must show a disabled `delegate` cannot start a child | **Open, with a defined test** |
| Wakeups should keep the container alive | Adopted (§6.5, decision 4), with limits (decision 8) | Decided |
| Provider credentials must not reach the sandbox | Credential-injecting proxy proven in a throwaway spike (7/7); the real proxy and the loopback forwarder for HTTPS are not built | Spike only |
| What does a compromised launcher cost | Container root plus, with `SYS_ADMIN`, a path to host-global sysctls via a fresh `/proc` (measured). The launcher must be tiny, in its own pid+mount namespaces, and take a fixed command set | Measured; mitigation designed |
| Will the default build still behave as before | Golden-wire test against the pre-web binary; `AgentLink` change passed it | Verified (S1) |

What is **not** answered, and I do not want the table above to suggest otherwise:
the multi-user server does not exist yet. What exists is the `AgentLink` seam, the
design, the probes and the isolation probe. The next code is S2 (`drift-link`,
`drift worker`, TLS sockets) and S2c (policy, with the `delegate` test first).
