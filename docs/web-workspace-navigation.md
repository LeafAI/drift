# Drift Web workspace navigation

The left sidebar now provides global navigation alongside the quick-access recent-session list. Navigating to a workspace page does not stop or detach an ACP session, and the chat composer remains mounted (including unsent drafts and attachments). Selecting a recent session returns to chat. The right inspector has Files and Changes tabs. Open Plan, Scheduler and Delegations from the left sidebar.

## Fullscreen

Select **Enter fullscreen** beside **Settings** in the sidebar to show the entire workspace in native browser fullscreen. On narrow screens, open the sidebar drawer first. Switch pages or collapse the sidebar without leaving fullscreen. Press **Esc** or select **Exit fullscreen** to return. The button appears only when the browser allows fullscreen. The expand control in the Changes panel still affects that panel alone.

## Refreshing or disconnecting

The web client sends `cc.leafai/keepRunning` with prompts. Once the in-process
server accepts them, refreshing, closing the browser, or losing the network
leaves running and queued turns on the server. Reconnecting loads the session
and its history without submitting the prompt again. A turn stops when it
finishes or needs user input. Pending approvals remain subject to
`permissions.approval_grace_seconds` (60 seconds by default). Unanswered
requests are never automatically approved by a disconnect.

Stop still cancels the current turn. Logout and login expiry cancel work
from that login. A server restart loses in-flight work. Other ACP clients
keep connection-scoped behavior unless they opt in.

## Pages

- **Overview**: Available session count, running loaded sessions, pending approvals, upcoming timers and delegation activity from loaded sessions.
- **Sessions**: Search by title, session ID or working directory; filter active sessions; open or delete sessions.
- **Plan** groups tasks by open session. Filter by status, refresh the list, or return to a session from its plan.
- **Scheduler** shows live session timers, schedule management controls, and execution history.
- **Delegations** shows calls from loaded sessions. Use **Scan saved sessions** to include older calls without opening those sessions.
- **Agents & Peers**: Live saved peer inventory and connection statuses from the host's ACP peer store, alongside observed session delegations. Authenticated multi-user sessions see only peers currently attached to their authorized session; unrelated host-level connections are hidden.
- **Projects**: Group known sessions by their actual working directories. Each project offers a **New session** action with that folder preselected. Project grouping is derived from session metadata, not a separate project database.
- **Skills**: Live installed skill names from Drift's local search paths and installed plugin registry. Only names and source labels are returned; not skill contents.
- **MCP Servers**: Project/global MCP configurations merged with live connected tool names from Drift's MCP manager. Sensitive config fields are never exposed. A server with no live tools is marked `Configured`, not falsely marked connected.
- **Providers & Models**: Shows actual configured providers and the existing provider chooser. It does not expose stored keys.
- **Settings**: Current theme, browser voice toggle and the selected session's ACP permission mode (when available). Permission changes are per session.

The existing inline session list and session-tab interactions are retained. The workspace pages do not request model generations; timer queries are read-only. Session approvals still block interaction behind the approval dialog. On compact screens the sidebar opens as a drawer and closes when a workspace page is selected.

## Verification

From `crates/drift-web/ui` run `bun run typecheck && bun test`; from the repository root run `cargo build -p drift --features web,web-auth`. Browser smoke tests should cover all left navigation entries, mobile drawer navigation, session creation, and draft retention when switching between a session and Overview.

## Integration inventory API

`_cc.leafai/workspace/inventory` is a read-only ACP extension. It requires `{ "sessionId": "..." }` and checks the same session-ownership boundary as `_cc.leafai/session/scheduler` before loading any metadata. Responses include `scope`, `skills`, `mcpServers`, and `peers`. Only names, source labels, transport types, enabled state, live tool names, saved peer address/port/auth *type*, and connection flags are returned; neither skill bodies nor MCP credentials, commands, environment variables, or peer tokens are returned.

**Privacy:** For authenticated multi-user servers, the API returns the session's project-local skills and MCP configuration only, and reports only peers attached to that session, not the host-wide peer list or installed plugin/global configuration. In an unauthenticated single-host configuration it additionally reports host-global installed skills, MCP configurations and saved peers. The UI polls while the relevant inventory page is visible. These pages remain read-only; changes still occur through Drift's existing CLI/configuration methods.

## Create a session in a project folder

Every **New session** entry point in Drift Web now opens the same folder dialog, including the sidebar, Overview/other workspace pages, empty grid slots, and **New with provider**. Choose a previously used project folder or enter an **absolute directory path on the Drift server**. The form cannot submit with a blank or relative path. The provider-specific flow selects the project folder first, then offers the model/provider dialog. The folder picker is intentionally a server-path selector, not the browser's local `showDirectoryPicker`, which would be incorrect for a remote Drift server.

The backend now canonicalizes and verifies the directory exists before any ACP session or MCP side effects occur; nonexistent paths and files return a useful `-32602` error. The standard ACP compatibility fallback for an empty `cwd` is retained for older non-Web ACP clients, but Drift Web never uses that fallback. Existing sessions are unchanged.

## Browse or create project folders on the Drift server

The **New session → Browse server folders…** control uses the read-only `_cc.leafai/workspace/project_dirs` ACP extension. It lists only ordinary (non-hidden, non-symlink) directories, up to 150 per level, and navigates within the root. The initial **Server workspace** root is only accessible to an unauthenticated host-mode client; signed-in clients must select an existing active, session-owned project root. Host-mode clients can also browse the recorded roots of old persisted sessions. This prevents arbitrary server filesystem discovery by other accounts. A user can always type an absolute path for an existing project instead, and `session/new` checks it before creation.

Within a browsed directory, **+ New folder** invokes `_cc.leafai/workspace/project_mkdir` using a single safe child directory name and requires a direct user action. The backend validates session ownership and confines creation to the same root. Only directory creation is supported; it cannot rename, delete, or modify other files. After creation the browser navigates into the new folder, where **Use this folder** selects it for the new session. The browser never exposes file contents or stored provider credentials.

## Persistent project registry

Drift persists first-class, session-independent project records in
`<drift_home>/projects/registry.json` (`schemaVersion: 1`) using an exclusive
OS file lock plus atomic temp-file rename so concurrent creates remain
consistent and zero-session projects survive restarts.

ACP extension methods (scoped to the authenticated connection owner):

- `_cc.leafai/project/list` (`{ includeArchived?: boolean }`) — lists the caller's projects.
- `_cc.leafai/project/get` (`{ id: string }`) — returns a single owned project (not-found for foreign IDs).
- `_cc.leafai/project/create` (`{ directory: string, name?: string, description?: string }`) — canonicalizes the directory and enforces uniqueness within the owner scope.
- `_cc.leafai/project/update` (`{ id: string, name?: string, description?: string, archived?: boolean }`) — updates mutable fields and archive state atomically.

- Projects page supports registering existing or newly created server directories via `ProjectCreateDialog` (`_cc.leafai/project/create`) with a required name and optional description, without creating a session.

### Access control

- Every `project/*` RPC derives the owner strictly from the authenticated server
  connection context (`epoch.owner()`); any client-supplied `owner` field is
  ignored.
- Directory inputs must be absolute paths without `..` traversal components or
  NUL bytes and are canonicalized before persistence.
- `ProjectStore::revalidate_dir` checks at use time that a project directory
  still exists, is a directory, and resolves to the same canonical target.
- Mutations (`create`, `update`, `archive`, `unarchive`) emit structured
  `drift::audit::project` log entries containing only `action`, `owner`,
  `project_id`, and `revision` (no secrets or file contents).

### Schema migration, corruption handling, and recovery

- `projects/registry.json` uses `schemaVersion: 2` (adding monotonic
  `revision` for optimistic concurrency on updates).
- Legacy `schemaVersion: 1` files migrate deterministically to `v2` (defaulting
  missing `revision` to `1`). `ProjectStore::migrate()` performs an atomic,
  idempotent on-disk rewrite.
- Unsupported schema versions and corrupted JSON **fail closed** without
  overwriting or resetting `registry.json`.
- Writes use an exclusive OS file lock, atomic temp-file rename, `0700`/`0600`
  permissions on Unix, and parent-directory `sync_all`.
- **Backup & recovery**: Copy `<drift_home>/projects/registry.json` (or call
  `ProjectStore::create_backup()` to write a private `registry.json.bak-<ts>`
  snapshot). If a file is reported corrupt, inspect and preserve it before
  restoring from a known-good backup.
- Launching a session from a registered project passes `_meta.projectId` on `session/new`, validating owner and archive state server-side while preserving legacy `cwd`-only ACP clients.

### Project archiving

Authorized owners can **Archive** or **Restore** a project from the **Projects**
list or detail view without deleting project files or session history. Archived
projects are hidden by default behind the **Show archived** toggle, existing
sessions remain accessible (running agents are not terminated), and creating a
new session in an archived project is rejected server-side both by `projectId`
and by matching canonical directory until restored.

### Historical project discovery

Use **Discover historical** on the **Projects** page (`_cc.leafai/project/discover`) to
scan owner-scoped historical sessions for accessible working directories.
Directories are canonicalized and deduplicated by owner and path, while missing
or invalid paths are skipped with explicit reasons. Explicit import
(`_cc.leafai/project/import`) is idempotent (repeated runs create no duplicates) and links
unassociated historical sessions within the caller's owner scope.

### Project configuration

Open **Configure** from a project's detail view to set optional non-secret
defaults for **instructions**, **skills**, **MCP servers**, **default
provider**, and **default model**. Unset fields inherit global defaults using
strict precedence: **explicit session selection > project defaults > global
defaults**. Values are validated against path traversal and secret-like
patterns (credentials remain in existing credential stores). Project
instructions apply to **new sessions only**, leaving existing sessions
unchanged.
