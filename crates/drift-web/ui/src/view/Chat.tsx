import { useEffect, useRef, useState } from "react";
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
    if (it.kind === "assistant" && !it.text.trim() && !it.thought.trim()) continue;
    const last = out[out.length - 1];
    if (it.kind === "tool" && last && last.kind === "tools") last.ids.push(it.id);
    else if (it.kind === "tool") out.push({ kind: "tools", key: it.key, ids: [it.id] });
    else out.push(it);
  }
  return out;
}

function toolSummaryNames(tools: readonly ToolRecord[]): string {
  const unique: string[] = [];
  for (const tool of tools) {
    if (!unique.includes(tool.title)) unique.push(tool.title);
  }
  if (unique.length === 0) return "";
  const shown = unique.slice(0, 3).join(", ");
  return unique.length > 3 ? `${shown} +${unique.length - 3}` : shown;
}

function isSystemNotice(thought: string): boolean {
  const trimmed = thought.trim();
  return /^\[(?:context usage|auto-compact|compaction)[^\n]*\]$/i.test(trimmed);
}

function ToolGroup({ tools }: { tools: readonly ToolRecord[] }) {
  const anyRunning = tools.some((x) => x.status === "in_progress" || x.status === "pending");
  const anyFailed = tools.some((x) => x.status === "failed");
  const groupStatus = anyRunning ? "in_progress" : anyFailed ? "failed" : "completed";
  const [open, setOpen] = useState(anyRunning);
  const prevRunning = useRef(anyRunning);

  useEffect(() => {
    if (anyRunning && !prevRunning.current) setOpen(true);
    else if (!anyRunning && prevRunning.current) setOpen(false);
    prevRunning.current = anyRunning;
  }, [anyRunning]);

  const names = toolSummaryNames(tools);

  return (
    <details
      className={`tools ${groupStatus}`}
      open={open}
      onToggle={(e) => setOpen(e.currentTarget.open)}
    >
      <summary>
        <span className="dot" aria-hidden="true" />
        <span>{t.usedTools(tools.length)}</span>
        {!open && names && <span className="tools-preview">· {names}</span>}
      </summary>
      {tools.map((tool) => <ToolRow key={tool.id} tool={tool} />)}
    </details>
  );
}

export function Chat({ session, onStop, onPromote, onRemoveQueued, connected = true }: { session: SessionState; onStop?: () => void; onPromote?: (requestId: string) => void; onRemoveQueued?: (requestId: string) => void; connected?: boolean }) {
  const end = useRef<HTMLDivElement>(null);
  const stuck = useRef(true);
  const scroller = useRef<HTMLDivElement>(null);
  const [showScrollBottom, setShowScrollBottom] = useState(false);

  // Reset scroll state when switching sessions.
  useEffect(() => {
    stuck.current = true;
    setShowScrollBottom(false);
  }, [session.id]);

  // Follow new output, unless the user has scrolled up to read.
  useEffect(() => {
    if (stuck.current) end.current?.scrollIntoView({ block: "end" });
  });

  const groups = groupItems(session.items);
  return (
    <div className="chat-wrap">
      <div
        className="chat"
        ref={scroller}
        onScroll={() => {
          const el = scroller.current;
          if (!el) return;
          const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 80;
          stuck.current = atBottom;
          setShowScrollBottom(!atBottom);
        }}
      >
      {session.replaying && session.items.length === 0 && <div className="hint">{t.loadingHistory}</div>}
      {!session.replaying && session.items.length === 0 && <div className="hint">{t.emptyChat}</div>}
      {groups.map((g) => {
        if (g.kind === "user") return <div key={g.key} className="msg user"><div className="bubble">{g.text}</div></div>;
        if (g.kind === "assistant") {
          const thoughtOnly = !g.text.trim() && !!g.thought.trim();
          const sysNotice = thoughtOnly && isSystemNotice(g.thought);
          return (
            <div key={g.key} className={`msg assistant${thoughtOnly ? " thought-only" : ""}`}>
              {sysNotice && <div className="sys-notice">{g.thought.trim()}</div>}
              {!sysNotice && g.thought && (
                <details className="thought"><summary>{t.thinking}</summary><pre>{g.thought}</pre></details>
              )}
              {g.text && <Markdown source={g.text} />}
            </div>
          );
        }
        if (g.kind === "tools") {
          const tools = g.ids.map((id) => session.tools[id]).filter((x): x is ToolRecord => !!x);
          return <ToolGroup key={g.key} tools={tools} />;
        }
        return null;
      })}
      {session.busy && (
        <div className="working" aria-live="polite">
          <span>{t.running}…</span>
          {onStop && <button type="button" className="stop" onClick={onStop}>{t.stop}</button>}
        </div>
      )}
      {(session.queued ?? []).length > 0 && (
        <section className="queued-prompts" aria-label="Queued messages">
          {(session.queued ?? []).map(p => (
            <div className="queued-prompt" key={p.clientId}>
              <div className="queued-text"><span className="queued-label">{p.requestId ? "Queued" : "Sending…"}</span><div>{p.text}</div></div>
              {p.requestId && onPromote && <button type="button" className="promote-prompt" aria-label={t.sendImmediately}
                title={t.sendImmediatelyHint} disabled={!connected || p.promoting || p.removing}
                onClick={() => onPromote(p.requestId!)}>
                <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                  <path d="m13 2-9 12h7l-1 8 10-12h-7l1-8z"/>
                </svg>
              </button>}
              {p.requestId && onRemoveQueued && <button type="button" className="remove-queued" aria-label={t.removeQueued}
                title={t.removeQueuedHint} disabled={!connected || p.promoting || p.removing}
                onClick={() => onRemoveQueued(p.requestId!)}>
                <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                  <path d="M3 6h18"/>
                  <path d="M8 6V4h8v2"/>
                  <path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/>
                  <line x1="10" y1="11" x2="10" y2="17"/>
                  <line x1="14" y1="11" x2="14" y2="17"/>
                </svg>
              </button>}
            </div>
          ))}
        </section>
      )}
      <div ref={end} />
      </div>
      {showScrollBottom && (
        <button
          type="button"
          className="scroll-bottom"
          aria-label={t.scrollToBottom}
          title={t.scrollToBottom}
          onClick={() => {
            stuck.current = true;
            setShowScrollBottom(false);
            end.current?.scrollIntoView({ behavior: "smooth", block: "end" });
          }}
        >
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <path d="M12 5v14" />
            <path d="m19 12-7 7-7-7" />
          </svg>
        </button>
      )}
    </div>
  );
}
