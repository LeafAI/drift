# Memory Management Enhancement — Design Spec

## Goal

Connect drift's existing memory infrastructure to the chat/ACP modes, introduce a 4-scope memory hierarchy (global → user → project → session), and give the LLM autonomous read/write access to memories — so accumulated knowledge actually influences agent behavior.

## Current State

### What works today
- `MemoryEntry` (`crates/drift-core/src/memory.rs:16`): `{id: UUID, content: String, timestamp: u64}`
- `MemoryManager`: flat list, SipHash dedup, YAML persistence, CRUD API (`append`, `get`, `update`, `delete`, `list`, `save`, `load`)
- `MemoryBinding` (`crates/drift-script-ai/src/memory.rs`): 2-scope (user/project), paths at `~/.drift/memories.yaml` and `~/.drift/projects/<sanitized-cwd>/memories.yaml`
- Drift Script `memory.user.*` / `memory.project.*` bindings: add/list/get/update/delete with auto-save
- Memory injection into `llm.chat()` calls via `build_memory_messages()` — prepended as system message

### What's broken or missing
- **Chat/ACP modes have zero memory integration** — `MemoryBinding::load()` is never called, memories are never injected into system prompts, the LLM has no memory tools
- **`Session.memory` is dead code** — always empty, `#[serde(skip)]`, `update_session_memory()` / `get_session_memory()` have zero production callers
- **No `/memory` slash commands** — user can't inspect or manage memories interactively
- **Storage layout is split** — memories at `~/.drift/projects/` while sessions at `~/.drift/sessions/`, two separate path derivation systems
- **Only 2 scopes** (user/project) — no global (org-wide) or session (ephemeral) level
- **Workflow engine has no memory** — README claims per-loop memory but it's unimplemented

## Architecture: 4-Scope Memory Hierarchy

```
global    /etc/drift/memories.yaml                              ← org-wide, read-only for LLM
user      ~/.drift/memories.yaml                                ← personal, cross-project
project   ~/.drift/sessions/-path-to-project/memories.yaml      ← project knowledge, cross-session
session   ~/.drift/sessions/-path-to-project/<session_id>/memories.yaml   ← ephemeral, session-scoped
```

### Scope semantics

| Scope | Lifetime | Who writes | Who reads | Typical content |
|-------|----------|-----------|-----------|-----------------|
| global | Permanent, machine-wide | Admin (root) only | All drift instances | Org coding standards, security policies |
| user | Permanent, per-user | LLM autonomously, user via `/memory` | All sessions for that user | Personal preferences, communication style |
| project | Permanent, per-project | LLM autonomously, user via `/memory` | All sessions in that project | Architecture decisions, domain knowledge |
| session | Session lifetime | LLM autonomously | Only the current session | Working context, temporary discoveries |

### Injection order

When building the system prompt, memories are layered:

```
global memories → user memories → project memories → session memories
```

All four scopes are concatenated into a single `Relevant memories:` block prepended to the system message. Content-hash deduplication across scopes: if the same content appears in multiple scopes, only the most-specific copy is included.

### LLM write access

The LLM can autonomously read and write memories via registered tools. No human approval required — the LLM is trusted to manage memory as it sees fit.

**Proposed defaults for the 4 open design questions:**

1. **Default write scope**: `project` — most memories are project-specific. The `memory_add` tool accepts an explicit `scope` parameter (`user` / `project` / `session`). Global scope is **read-only** for the LLM (admin-managed, requires root).

2. **Memory promotion**: Dedicated `memory_promote(id, target_scope)` tool — atomically copies a memory from its current scope to a higher scope and deletes the original. Cleaner than manual delete+add, avoids losing the entry if the add fails.

3. **Session-end consolidation**: No automatic step. The LLM can use `memory_promote` during the session to save important session memories to project/user scope. No forced review gate at session end — keeps it lightweight.

4. **Read precedence**: All scopes are additive context (not configuration overrides). Same-content dedup across scopes keeps the prompt lean. The LLM sees all unique memories and decides relevance — no scope "wins" over another.

## Detailed Design

### Phase 1: Wire memory into chat/ACP

#### 1.1 Memory loading on session start

In both `chat.rs` and `acp_server.rs`, during `ServerState` construction:

```rust
// New field on ServerState:
pub memory: MemoryBinding,  // 4-scope binding

// During init:
let memory = MemoryBinding::with_cwd(cwd);  // resolves all 4 paths
memory.load().await?;                        // load from disk (silently ok if missing)
```

`MemoryBinding` needs to be extended from 2-scope to 4-scope:

```rust
pub struct MemoryBinding {
    global: MemoryManager,   // /etc/drift/memories.yaml (read-only)
    user: MemoryManager,     // ~/.drift/memories.yaml
    project: MemoryManager,  // ~/.drift/sessions/-path-to-project/memories.yaml
    session: MemoryManager,  // ~/.drift/sessions/-path-to-project/<session_id>/memories.yaml
}
```

Path derivation for project/session uses the existing session path logic (`~/.drift/sessions/<derived-cwd>/`), just adding `memories.yaml` at the project level and `<session_id>/memories.yaml` at the session level.

#### 1.2 Memory injection into system prompt

After the agent's system prompt is built, append memories:

```rust
let memory_text = state.memory.as_layered_prompt();
let full_prompt = format!("{}\n\n{}", agent.system_prompt, memory_text);
```

`as_layered_prompt()` concatenates all 4 scopes with headers:

```
## Memories

### Global
- memory content
- memory content

### User
- memory content

### Project
- memory content

### Session
- memory content
```

Empty scopes are omitted. If no memories exist at all, the section is omitted entirely.

#### 1.3 Memory ACP tools

Register 4 new tools in the tool registry (same pattern as `compact`/`ask_user`):

**`memory_add`**
```json
{
  "scope": "project",          // "user" | "project" | "session" (global rejected)
  "content": "Always use Result<T, E> instead of unwrap()"
}
```
Creates a `MemoryEntry`, appends to the target scope's `MemoryManager`, auto-saves. Returns `{id, scope, content}`.

**`memory_list`**
```json
{
  "scope": "project"           // optional; omit to list all scopes
}
```
Returns `[{id, scope, content, timestamp}, ...]`.

**`memory_delete`**
```json
{
  "scope": "project",
  "id": "uuid-here"
}
```
Deletes from the target scope, auto-saves. Global scope deletions are rejected.

**`memory_promote`**
```json
{
  "source_scope": "session",
  "source_id": "uuid-here",
  "target_scope": "project"    // must be strictly broader (session→project, project→user)
}
```
Atomically copies content to target scope (with dedup), deletes from source, auto-saves both.

#### 1.4 `/memory` slash commands

Add to `slash.rs`:

| Command | Behavior |
|---------|----------|
| `/memory` or `/memory list` | List all memories across all scopes, grouped by scope |
| `/memory list user` | List memories in a specific scope |
| `/memory add [scope] <text>` | Add a memory (default scope: project) |
| `/memory delete <scope> <id>` | Delete a memory by ID |
| `/memory promote <source-scope> <id> <target-scope>` | Promote a memory to a broader scope |
| `/memory search <query>` | Grep across all memories by content substring |

Output format for list:

```
Global (2 memories):
  [abc123] Always use strict typing

User (3 memories):
  [def456] Prefer small commits

Project (5 memories):
  [ghi789] Auth uses JWT with 15min expiry

Session (1 memory):
  [jkl012] Current task: review memory system
```

### Phase 2: 4-scope storage layout migration

#### 2.1 New path scheme

Replace the current `MemoryBinding` path resolution:

| Current | New | Notes |
|---------|-----|-------|
| `~/.drift/memories.yaml` (user) | `~/.drift/memories.yaml` (user) | **Unchanged** |
| `~/.drift/projects/<sanitized>/memories.yaml` (project) | `~/.drift/sessions/-path-to-project/memories.yaml` (project) | Directory restructure, lazy fallback |
| *(not implemented)* | `/etc/drift/memories.yaml` (global) | New scope |
| *(not implemented)* | `~/.drift/sessions/-path-to-project/<session_id>/memories.yaml` (session) | New scope |

The session-level path reuses the same `~/.drift/sessions/` tree that session persistence already uses — just with a `memories.yaml` at the project folder level and `memories.yaml` inside each timestamped session folder.

#### 2.2 Path derivation

Project memory path should derive from the same logic used for session storage. Currently `SessionStore` uses a `derive_project_path(cwd)` function. The new `MemoryBinding` should reuse that:

```rust
fn project_memory_path(cwd: &Path) -> PathBuf {
    derive_project_path(cwd).join("memories.yaml")
}

fn session_memory_path(cwd: &Path, session_id: &str) -> PathBuf {
    derive_project_path(cwd).join(session_id).join("memories.yaml")
}
```

#### 2.3 Backward compatibility

User-level memory (`~/.drift/memories.yaml`) path is unchanged — no migration needed.

Project-level memory path changes directory structure (`~/.drift/projects/<sanitized>/` → `~/.drift/sessions/<derived>/`). On load, if the new path doesn't exist but the old path does, fall back to reading from the old path:
- New path exists → use it (normal case)
- New path missing, old path exists → read from old path, save to new path on next write (lazy migration)
- Neither exists → start empty

No explicit migration code or file copying needed. The old `~/.drift/projects/` directory can be cleaned up manually by the user when convenient.

#### 2.4 Global scope

`/etc/drift/memories.yaml` is loaded at init time. If the file doesn't exist or isn't readable, global scope is empty (no error). Write operations to global scope are rejected with a clear error message.

### Phase 3: Memory lifecycle

#### 3.1 Cross-scope deduplication

When loading memories from disk, compute content hashes across all 4 scopes. If the same content appears in multiple scopes, keep only the most-specific copy during injection (session > project > user > global). The less-specific copies remain on disk but are not injected into the prompt — avoids wasting context window on redundant information.

#### 3.2 Session cleanup

When a session ends (process exit or explicit close), session-scoped memories can optionally be cleaned up. Two strategies:

- **Default**: session memories persist on disk (useful for reviewing what happened in past sessions)
- **Config option**: `memory.cleanup_session_on_exit: true` deletes the session `memories.yaml` on clean exit

#### 3.3 Memory capacity

Each scope should have a soft capacity limit (configurable, defaults):

| Scope | Default capacity |
|-------|-----------------|
| global | 50 |
| user | 200 |
| project | 500 |
| session | 100 |

When a scope exceeds its capacity, the `memory_add` tool returns a warning and the oldest memories (by timestamp) are candidates for review. No automatic deletion — the LLM or user decides what to prune.

#### 3.4 Dead code removal

As part of Phase 1, remove:
- `Session.memory` field and its `#[serde(skip)]` annotation
- `SessionManager::update_session_memory()` and `get_session_memory()` (and their tests)
- `MemoryManager::get_all()` (duplicate of `list()`)

## File Changes Summary

### Phase 1
- **Modify**: `crates/drift-core/src/memory.rs` — add `as_layered_prompt()`, capacity field
- **Modify**: `crates/drift-script-ai/src/memory.rs` — extend `MemoryBinding` to 4 scopes, add `promote()`
- **Modify**: `crates/drift-script-ai/src/lib.rs` — update builder for 4-scope memory
- **Modify**: `crates/drift/src/acp_server.rs` — load memory on init, inject into system prompt
- **Modify**: `crates/drift/src/chat.rs` — load memory on init, inject into system prompt
- **Modify**: `crates/drift/src/main.rs` — register `memory_add`/`memory_list`/`memory_delete`/`memory_promote` tools
- **Modify**: `crates/drift/src/slash.rs` — add `/memory` command family
- **Remove**: `crates/drift-core/src/session.rs` — dead `Session.memory` field and unused methods

### Phase 2
- **Modify**: `crates/drift-script-ai/src/memory.rs` — new path derivation, lazy fallback for old project paths
- **Modify**: `crates/drift-core/src/persistence.rs` — share path derivation with memory

### Phase 3
- **Modify**: `crates/drift/src/config.rs` — add `MemoryConfig` (capacity limits, cleanup options)
- **Modify**: `crates/drift-core/src/memory.rs` — cross-scope dedup, capacity enforcement

## Testing Strategy

- Unit tests for `MemoryBinding` 4-scope loading, path derivation, migration
- Unit tests for `as_layered_prompt()` with various scope combinations
- Unit tests for `memory_promote` atomicity (target write succeeds before source delete)
- Unit tests for cross-scope dedup during injection
- Integration tests for `/memory` slash commands
- Integration tests for memory ACP tools (add/list/delete/promote)
- Integration test: memory loaded at session start appears in system prompt
- Integration test: global scope is read-only (write rejected)
