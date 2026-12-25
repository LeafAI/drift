import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { newSession, type HistoryState, type SessionState } from "../store/model";
import { Chat } from "./Chat";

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
