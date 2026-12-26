# Loading part of a session's history

A client that opens a session usually wants its last few messages, and the rest
only if the user scrolls back. Plain ACP `session/load` replays the whole
history, which for a long session is thousands of notifications, and a client
that opens several sessions waits for all of them.

drift adds two opt-in extensions. A client that uses neither gets the whole
history, exactly as before.

## Discovering it

`initialize` advertises the capability under `agentCapabilities._meta`:

```json
"cc.leafai/sessionHistory": {
  "version": 1,
  "limit": "cc.leafai/historyLimit",
  "since": "cc.leafai/historySince",
  "inline": "cc.leafai/historyInline",
  "after": "cc.leafai/historyAfter",
  "checkpoints": "cc.leafai/historyCheckpoints",
  "page": "_cc.leafai/session/history",
  "maxLimit": 1000
}
```

A server without this entry ignores the keys below and replays everything, so a
client can send them unconditionally and decide from the response whether it
got a page: `_meta.history` is present only when it did.

## Loading the end of a session

Add a limit to `session/load`:

```json
{ "method": "session/load",
  "params": { "sessionId": "…", "cwd": "…", "mcpServers": [],
              "_meta": { "cc.leafai/historyLimit": 32 } } }
```

Only the newest messages are replayed as `session/update` notifications. The
response says where that page starts:

```json
"_meta": {
  "messageCount": 500,
  "history": {
    "hasMore": true,
    "cursor": { "index": 468, "ts": "2026-01-01T00:07:48Z", "digest": "9f2c…" },
    "returned": 32,
    "total": 500
  }
}
```

- `hasMore`: there are messages before the page that a client is shown (the
  system prompt alone does not count).
- `cursor`: names the oldest message replayed. Opaque: hand it back unchanged.
  `null` for an empty page.
- `returned`: how many messages the page holds. It can exceed the limit: a page
  never starts inside a tool exchange, so a call always comes with its results.
- `total`: how many messages the session holds.

The limit must be a whole number of at least 1; anything else is refused with
`-32602`. A limit above `maxLimit` is lowered to it.

### Loading a session again

A client that loads a session it is already showing (after a reconnect, or to
pick up a turn it saw only part of) should not lose what was on screen. Send the
cursor of the oldest message it has:

```json
"_meta": { "cc.leafai/historyLimit": 32, "cc.leafai/historySince": { "index": 436, "ts": "…", "digest": "…" } }
```

The page then reaches back at least to that message, however many were added
since. If that message is no longer in the history, the newest page is returned.

## Going on after a lost connection

A client that was cut off can keep what it shows and ask only for what it
missed, by naming the newest message it has:

```json
"_meta": { "cc.leafai/historyLimit": 32, "cc.leafai/historyInline": true,
           "cc.leafai/historyAfter": { "index": 499, "ts": "…", "digest": "…" } }
```

`historyInline` puts the messages in the response instead of streaming them, so
they cannot be confused with a turn that is running. It is required with
`historyAfter`, and can be used without it. `_meta.history` then also holds:

- `updates`: the messages, as `session/update` payloads, oldest first.
- `end`: the cursor of the newest message in the session. Name it next time.
- `resumed`: `true` if `updates` is exactly what came after the named message
  (possibly nothing). `false` if that message is gone or more than `maxLimit`
  messages followed it: `updates` is then the newest page and replaces what the
  client shows.

A reply that is still being written is not in the history yet, so `updates` can
end before text the client has already received.

### Knowing the newest message

Live updates do not say which message they belong to. A client that sends
`_meta["cc.leafai/historyCheckpoints"] = true` on `initialize` is notified:

```json
{ "method": "_cc.leafai/session/checkpoint",
  "params": { "sessionId": "…", "turn": "started", "cursor": { … } } }
```

- `started`: sent to the client whose prompt it is, once the prompt is recorded.
- `ended`: sent to every client of the session, after the last text of the turn.

A client that saw a turn start right after the newest message it knew, and then
end, has all of it: `cursor` is its new newest message. One that sees only the
end has missed something, and can load with `historyAfter`. Turns started by the
server itself (a scheduled wakeup, a background report) send no checkpoints; they
are picked up by the next load.

## Fetching the page before

```json
{ "method": "_cc.leafai/session/history",
  "params": { "sessionId": "…", "before": { "index": 468, "ts": "…", "digest": "…" }, "limit": 32 } }
```

`before` is a cursor from a previous response; omit it for the newest page.
`limit` defaults to 32.

The page comes back **in the response**, not as notifications:

```json
{ "sessionId": "…", "hasMore": true, "cursor": { … }, "returned": 32, "total": 500,
  "updates": [ { "sessionUpdate": "user_message_chunk", … }, … ] }
```

`updates` are the same `session/update` payloads a `session/load` replays, oldest
first. They are returned rather than streamed so that a client can put them in
front of what it shows without having to tell them apart from the updates of a
turn that is running at the same time.

The method works only for a session this connection has loaded, resumed or
prompted, and it never brings a session into memory. Errors are `-32602`:

| Situation | `error.data` |
| --- | --- |
| The session is unknown, not accessible, or not loaded on this connection | none |
| The message `before` names is gone | `{ "reason": "cursor_not_found" }` |
| Malformed parameters | a sentence naming the parameter |

## Cursors

A cursor is the timestamp and a content digest of one message, plus the index it
had. Neither half is enough alone: messages appended together share a timestamp,
and compaction restamps the whole history. The index finds the message until the
history is rewritten; after that the digest finds it wherever it moved.

Compaction folds older messages into a summary. A cursor naming one of them is
then `cursor_not_found`: there is no page before it any more. A client should
stop paging, or load the session again.

## Ordering

Requests on one connection run side by side, so a slow one (a long load, a
session that takes time to close, an MCP server starting) does not hold up other
sessions. Requests for the *same* session still run in the order they were sent:
a `session/prompt`, `session/close` or any other request naming the session
starts only after the earlier ones have finished. A prompt counts as finished
once it is queued, so requests sent during a turn do not wait for the turn.

Answers can therefore arrive in a different order than the requests of different
sessions were sent. Match them by JSON-RPC `id`.
