import { useEffect, useRef } from "react";
import type { ChatItem, SessionState, ToolRecord } from "../store/model";
import { t } from "../strings";
import { formatDuration, preview } from "./format";
import { useNow } from "./hooks";
import { Markdown } from "./Markdown";

function ToolRow({ tool }: { tool: ToolRecord }) {
  const running = tool.status === "in_progress" || tool.status === "pending";
  const now = useNow(running);
  const input = preview(tool.input);
  const output = preview(tool.output);
  return (
    <details className={`tool ${tool.status}${tool.parentId ? " nested" : ""}`} data-tool={tool.id}>
      <summary>
        <span className="dot" aria-hidden="true" />
        <span className="name">{tool.title}</span>
        {running
          ? <span className="time">{formatDuration(now - tool.startedAt)}</span>
          : <span className="state">{tool.status === "failed" ? "failed" : "done"}</span>}
      </summary>
      {input && <><div className="label">{t.toolInput}</div><pre>{input}</pre></>}
      {output && <><div className="label">{t.toolOutput}</div><pre>{output}</pre></>}
      {tool.truncation && <div className="note">{tool.truncation.path}: too large to diff</div>}
    </details>
  );
}

/** Consecutive tool calls collapse into one "Used N tools" group, as in the reference design. */
function groupItems(items: readonly ChatItem[]): Array<ChatItem | { kind: "tools"; key: string; ids: string[] }> {
  const out: Array<ChatItem | { kind: "tools"; key: string; ids: string[] }> = [];
  for (const it of items) {
    const last = out[out.length - 1];
    if (it.kind === "tool" && last && last.kind === "tools") last.ids.push(it.id);
    else if (it.kind === "tool") out.push({ kind: "tools", key: it.key, ids: [it.id] });
    else out.push(it);
  }
  return out;
}

export function Chat({ session }: { session: SessionState }) {
  const end = useRef<HTMLDivElement>(null);
  const stuck = useRef(true);
  const scroller = useRef<HTMLDivElement>(null);

  // Follow new output, unless the user has scrolled up to read.
  useEffect(() => {
    if (stuck.current) end.current?.scrollIntoView({ block: "end" });
  });

  const groups = groupItems(session.items);
  return (
    <div
      className="chat"
      ref={scroller}
      onScroll={() => {
        const el = scroller.current;
        if (el) stuck.current = el.scrollHeight - el.scrollTop - el.clientHeight < 80;
      }}
    >
      {session.replaying && session.items.length === 0 && <div className="hint">{t.loadingHistory}</div>}
      {!session.replaying && session.items.length === 0 && <div className="hint">{t.emptyChat}</div>}
      {groups.map((g) => {
        if (g.kind === "user") return <div key={g.key} className="msg user"><div className="bubble">{g.text}</div></div>;
        if (g.kind === "assistant") {
          return (
            <div key={g.key} className="msg assistant">
              {g.thought && <details className="thought"><summary>{t.thinking}</summary><pre>{g.thought}</pre></details>}
              {g.text && <Markdown source={g.text} />}
            </div>
          );
        }
        if (g.kind === "tools") {
          const tools = g.ids.map((id) => session.tools[id]).filter((x): x is ToolRecord => !!x);
          const anyRunning = tools.some((x) => x.status === "in_progress" || x.status === "pending");
          return (
            <details key={g.key} className="tools" open={anyRunning || tools.length === 1}>
              <summary>{t.usedTools(tools.length)}</summary>
              {tools.map((tool) => <ToolRow key={tool.id} tool={tool} />)}
            </details>
          );
        }
        return null;
      })}
      {session.busy && <div className="working" aria-live="polite">{t.running}…</div>}
      <div ref={end} />
    </div>
  );
}
