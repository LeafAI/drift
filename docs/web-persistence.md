# Drift Web Persistent Backend (`web.sqlite3`)

Drift Web uses a pure-Rust SQLite3-compatible embedded store powered by [`turso`](https://github.com/tursodatabase/turso) (`0.8.4`, `default-features = false`) — no C `libsqlite3-sys` dependency. The database file lives at `<data_root>/web.sqlite3` (typically `~/.drift/web.sqlite3` or the configured persistence base directory) with `0600` permissions on Unix.

## Architecture & Module Map

- **`crates/drift-web/src/store.rs`**: Pure-Rust `turso` store (`WebStore`), schema migrations (`WEB_SCHEMA_VERSION = 1`), owner scoping (`OwnerScope`), typed records, optimistic revision checks, idempotency keys, backup/integrity checks, and audit redaction (`redact_audit_text`).
- **`crates/drift/src/web_workspace.rs`**: ACP extension dispatch handlers wired from `crates/drift/src/acp_server.rs` immediately after `crate::projects::is_project_method(m)`. Lazily opens and caches `Arc<WebStore>` per `data_root`.

## Toolchain Note

`turso 0.8.4` pulls `branches 0.4.6`, which currently fails to compile on `rustc 1.102.0-nightly` due to the removed `core::intrinsics::abort()` intrinsic. Build and test with the stable toolchain:

```bash
cargo +stable test -p drift-web store
cargo +stable build -p drift --features web,web-auth
cargo +stable check -p drift --no-default-features
```

## Ownership & Isolation Model

Every table stores an `owner_key` column:

| Authenticated Context (`epoch.owner()`) | `owner_key` | Notes |
| --- | --- | --- |
| `None` (local host stdio / unauthenticated socket) | `"__host__"` | Host scope (`HOST_OWNER_KEY`) |
| `Some(username)` (web-auth account) | `username` | Isolated per user; cannot read or mutate other owners |

Owner identity is always derived strictly from `epoch.owner()` on the server — never from client request parameters.

## Schema (`WEB_SCHEMA_VERSION = 1`)

| Table | Purpose | Key Constraints / Indexes |
| --- | --- | --- |
| `schema_migrations` | Applied migration versions | `version INTEGER PRIMARY KEY` |
| `owner_settings` | Typed owner defaults + forward-compatible `extra` JSON | `owner_key PRIMARY KEY`, optimistic `revision` |
| `session_meta` | Custom title, archive state/timestamp, provider/model overrides, tags | `(owner_key, session_id) PRIMARY KEY`, `idx_session_meta_owner_archived` |
| `schedules` | Persistent schedule definitions (Batch 04 ready) | `id PRIMARY KEY`, `idx_schedules_owner_due` |
| `schedule_runs` | Idempotent run intents & attempt history | `UNIQUE (owner_key, schedule_id, occurrence_key)` |
| `delegation_intents` | Idempotent delegation intents & status tracking (Batch 05 ready) | `UNIQUE (owner_key, request_id)`, `idx_delegation_intents_owner_status` |
| `activity_events` | Redacted audit trail and optional usage metrics | `idx_activity_events_owner_recent`, default retention `5_000` |

## ACP Extension Methods

All methods are rejected for peer clients and dispatched via `crate::web_workspace::handle_dispatch`:

- `_cc.leafai/workspace/capabilities` — returns `{ engine: "turso-pure-rust-sqlite3", schemaVersion, ownerScoped, isHost, methods }`.
- `_cc.leafai/workspace/settings_get` — returns `OwnerSettings` (defaults if unset).
- `_cc.leafai/workspace/settings_save` — patches `OwnerSettings` with optional `expectedRevision` optimistic concurrency check; preserves unknown keys in `extra`; records `settings.updated` activity event.
- `_cc.leafai/workspace/session_meta_list` — lists `SessionMetaRecord` items filtered by optional `archived`, `limit` (clamped 1..500), and `offset`.
- `_cc.leafai/workspace/session_meta_update` — upserts `SessionMetaRecord` with optional `expectedRevision`; records `session_meta.updated` activity event.
- `_cc.leafai/workspace/session_meta_bulk_archive` — archives or unarchives a list of `sessionIds` in a single transaction, returning per-item `{ id, ok, revision, error }` outcomes.
- `_cc.leafai/workspace/activity_list` — returns recent `ActivityEvent` records and optional aggregated `UsageSummary` (`includeUsageSummary: true`).

Example request (`_cc.leafai/workspace/settings_save`):

```json
{
  "method": "_cc.leafai/workspace/settings_save",
  "params": {
    "expectedRevision": 1,
    "defaultThinkingEffort": "high",
    "explicitApprovalRequired": true,
    "extra": { "uiDensity": "compact" }
  }
}
```

Revision conflicts return ACP invalid params with `{ "code": "conflict", "expectedRevision": ..., "currentRevision": ... }`.


### Runtime Integration Methods (Batch 04)

- `_cc.leafai/workspace/schedule_list` — lists owner-scoped schedules sorted by `next_run_at`.
- `_cc.leafai/workspace/schedule_create` — creates a persistent schedule (`once`, `interval`, or `calendar`).
- `_cc.leafai/workspace/schedule_update` — edits schedule fields or transitions status (`running`, `paused`, `cancelled`) with optimistic `expectedRevision` checking; cancelled schedules cannot be resumed.
- `_cc.leafai/workspace/schedule_trigger` — commits an idempotent run intent keyed by `(owner, scheduleId, occurrenceKey)` and returns `{ run, inserted }`.
- `_cc.leafai/workspace/schedule_runs_list` — returns bounded run history for a schedule or owner.
- `_cc.leafai/workspace/schedule_recover` — transitions stale `pending`/`running` runs from a prior crash to `unknown` rather than blindly replaying uncertain dispatches.
- `_cc.leafai/workspace/delegation_list` — lists owner-scoped delegation intents filtered by optional `parentSessionId` and `status`.
- `_cc.leafai/workspace/delegation_create` — commits an idempotent delegation intent keyed by `(owner, requestId)`.
- `_cc.leafai/workspace/delegation_update_status` — transitions delegation status; direct cancellation is restricted to `queued` work and terminal states cannot be overwritten.
- `_cc.leafai/workspace/delegation_retry` — creates a linked retry attempt (`attempt + 1`) for a failed, cancelled, or unknown delegation, deduplicated by `requestId`.

## Migrations, Backup, Restore & Rollback

- **Forward compatibility**: Opening a database whose `schema_migrations` max version is greater than `WEB_SCHEMA_VERSION` fails closed with `WebStoreError::IncompatibleVersion` and leaves the file untouched.
- **Backup**: `WebStore::backup_to(dest)` writes a consistent copy to `dest`.
- **Integrity check**: `WebStore::integrity_check()` validates database health before accepting operations.
- **Rollback**: Stop Drift Web, restore the backed-up `web.sqlite3` file (preserving `0600` mode), and restart the previous binary.

## Batch 04 / Batch 05 Integration Notes

- **Schedules (Batch 04)**: Use `WebStore::create_schedule`, `WebStore::list_schedules`, and `WebStore::record_schedule_run_intent` with deterministic `occurrence_key` values to guarantee at-most-once occurrence intent creation.
- **Delegations (Batch 05)**: Use `WebStore::record_delegation_intent` with caller-supplied `request_id` values for idempotent intent recording across retries.
