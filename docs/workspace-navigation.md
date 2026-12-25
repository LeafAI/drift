# Drift Web workspace navigation

Bookmark a menu using its page query, for example `/app?page=projects`. Back and Forward switch menus. The URL selects a page only. Search Recents to find a session by title or working directory. Only a window of matching rows is mounted.

Overview reports configured providers separately from the open session’s MCP inventory. Unavailable inventory does not imply zero servers. Provider configuration does not establish connection health or credential type. Settings and Providers show the same workspace defaults. For a session in a registered project, use Configure project to edit its overrides.

Delegations shows loaded sessions immediately. An open session loads only the end of a long conversation, so the list then holds its recent delegations. Choose **Scan saved sessions** to include persisted tool calls without resuming sessions, and the earlier calls of open sessions whose history is not fully loaded. Open the parent for full details. The scan skips unavailable histories and files over 8 MiB, and includes up to 100 calls per saved session. A completed call indicates a successful tool response, not necessarily completion of background work.

The optional ACP session/list metadata key `cc.leafai/delegationHistory` accepts up to 64 session IDs alongside `cc.leafai/sessionPoll: true`. Normal polling never scans messages. The server filters by session visibility before reading history. Each matching session returns a delegations array under _meta, or null if unavailable. Older servers may omit this field. The summary omits prompts and raw results.

Management controls marked as local previews do not persist configuration or execute tasks. The scheduler displays running timers from the server, while its manual trigger and execution history preview only reflect local interactions.
