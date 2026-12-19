# Drift Web workspace navigation

The left sidebar now provides global navigation alongside the quick-access recent-session list. Navigating to a workspace page does not stop or detach an ACP session, and the chat composer remains mounted (including unsent drafts and attachments). Selecting a recent session returns to chat. The right inspector remains session-scoped, with Files, Changes, Plan, Delegations, and Scheduler tabs.

## Pages

- **Overview**: Available session count, running loaded sessions, pending approvals, upcoming timers and delegation activity from loaded sessions.
- **Sessions**: Search by title, session ID or working directory; filter active sessions; open or delete sessions.
- **Scheduler**: Live `schedule_wakeup` timers grouped by active session. The Web page refreshes every 15 seconds while visible. The existing `/task` commands remain responsible for cancellations, and prompts can schedule new timers.
- **Delegations**: Existing session-grouped, bordered delegation panel aggregated across currently loaded sessions. Open older sessions to load their delegation history.
- **Agents & Peers**: Observed delegation activity and guidance for the `agent_peers` tool. Live remote-peer inventory awaits a dedicated server API.
- **Projects**: Group known sessions by their actual working directories. Project grouping is derived from session metadata, not a separate project database.
- **Skills**: Configuration guidance. Installed-skill discovery requires a future server API; no inventory is invented.
- **MCP Servers**: Configuration guidance. Connection inventory and management require a future server API; no connection state is invented.
- **Providers & Models**: Shows actual configured providers and the existing provider chooser. It does not expose stored keys.
- **Settings**: Current theme, browser voice toggle and the selected session's ACP permission mode (when available). Permission changes are per session.

The existing inline session list and session-tab interactions are retained. The workspace pages do not request model generations; timer queries are read-only. Session approvals still block interaction behind the approval dialog. On compact screens the sidebar opens as a drawer and closes when a workspace page is selected.

## Verification

From `crates/drift-web/ui` run `bun run typecheck && bun test`; from the repository root run `cargo build -p drift --features web,web-auth`. Browser smoke tests should cover all left navigation entries, mobile drawer navigation, session creation, and draft retention when switching between a session and Overview.
