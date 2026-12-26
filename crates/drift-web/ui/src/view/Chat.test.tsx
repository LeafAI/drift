import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { applyUpdate, newSession, type HistoryState, type SessionState } from "../store/model";
import { Chat, groupItems, sameTools } from "./Chat";

const CURSOR = { index: 9, ts: "2026-01-01T00:00:09Z", digest: "d9" };

function session(history?: Partial<HistoryState>, extra: Partial<SessionState> = {}): SessionState {
  return {
    ...newSession("s1"),
    items: [{ kind: "user", key: "s1:1", text: "the newest message" }],
    ...(history && { history: { hasMore: true, cursor: CURSOR, loading: false, nextKey: 1, ...history } }),
    ...extra,
  };
}
const render = (s: SessionState, withLoader = true) =>
  renderToStaticMarkup(<Chat session={s} {...(withLoader && { onLoadOlder: () => {} })} />);

describe("the top of a transcript with older history on the server", () => {
  test("offers to load it, above the messages", () => {
    const html = render(session({}));
    expect(html).toContain("Load earlier messages");
    expect(html.indexOf("Load earlier messages")).toBeLessThan(html.indexOf("the newest message"));
  });

  test("says so while a page is being fetched, with nothing to press twice", () => {
    const html = render(session({ loading: true }));
    expect(html).toContain("Loading earlier messages");
    expect(html).not.toContain("Load earlier messages");
    expect(html).toContain('role="status"');
  });

  test("a failed fetch is reported with a way to retry", () => {
    const html = render(session({ failed: true }));
    expect(html).toContain("Could not load earlier messages.");
    expect(html).toContain('role="alert"');
    expect(html).toContain(">Retry<");
  });

  test("shows nothing once the beginning is reached, or for a session loaded whole", () => {
    for (const s of [session({ hasMore: false, cursor: null }), session()]) {
      const html = render(s);
      expect(html).not.toContain("earlier messages");
      expect(html).not.toContain("older-history");
    }
  });

  test("stays out of the way while the session is still being replayed", () => {
    expect(render(session({}, { replaying: true }))).not.toContain("older-history");
    const empty = render(session({}, { replaying: true, items: [] }));
    expect(empty).toContain("Loading conversation");
    expect(empty).not.toContain("older-history");
  });

  test("without a way to load, there is no button that would do nothing", () => {
    const html = render(session({}), false);
    expect(html).not.toContain("<button type=\"button\">Load earlier messages");
  });

  test("offline, the button is withheld rather than left to fail", () => {
    const html = renderToStaticMarkup(<Chat session={session({})} connected={false} onLoadOlder={() => {}} />);
    expect(html).not.toContain("Load earlier messages");
  });
});

describe("redrawing only what changed", () => {
  const call = (id: string) => ({ kind: "tool_call", id, title: "shell", toolKind: "execute", status: "in_progress" }) as const;
  const before = [
    { kind: "user_chunk", text: "q" } as const, { kind: "agent_chunk", text: "a" } as const, call("c1"),
    { kind: "user_chunk", text: "q2" } as const, { kind: "agent_chunk", text: "stream" } as const,
  ].reduce((s, u) => applyUpdate(s, u, 1), newSession("s1"));

  test("a streamed chunk replaces the last message and leaves every other item as it was", () => {
    // The rows are memoised on these objects: a copy would redraw the row for nothing.
    const after = applyUpdate(before, { kind: "agent_chunk", text: "ed" }, 2);
    const [old, now] = [groupItems(before.items), groupItems(after.items)];
    expect(now.map((g, i) => g.kind === "tools" || g === old[i])).toEqual([true, true, true, true, false]);
    expect(sameTools({ tools: [before.tools["c1"]!] }, { tools: [after.tools["c1"]!] })).toBe(true);
  });

  test("a tool group is redrawn when one of its calls changes or a call joins it", () => {
    const done = applyUpdate(before, { kind: "tool_call_update", id: "c1", status: "completed" }, 2);
    const [c1, c1Done] = [before.tools["c1"]!, done.tools["c1"]!];
    expect(sameTools({ tools: [c1] }, { tools: [c1Done] })).toBe(false);
    expect(sameTools({ tools: [c1] }, { tools: [c1, c1Done] })).toBe(false);
  });
});
