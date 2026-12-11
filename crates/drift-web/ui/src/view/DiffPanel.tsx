import { useMemo, useState, type ReactNode } from "react";
import { buildLedger, cumulativeDiff, displayPath, editDiff, splitPath, type FileEntry } from "../diff/ledger";
import type { DiffResult, Fold, Line, Row } from "../diff/engine";
import { highlightLine, languageFor } from "../diff/highlight";
import { formatBytes, unavailableMessage } from "../diff/format";
import type { SessionState } from "../store/model";
import { t } from "../strings";

/** The tool-call ids in transcript order, which is the order edits happened in. */
function toolOrder(session: SessionState): string[] {
  return session.items.flatMap((i) => (i.kind === "tool" ? [i.id] : []));
}

export function useLedger(session: SessionState) {
  return useMemo(() => buildLedger(toolOrder(session), session.tools), [session.items, session.tools]);
}

function Code({ text, language }: { text: string; language: string | null }) {
  // Tokens are rendered as text inside spans: no HTML is ever built from file content.
  return (
    <>
      {highlightLine(text, language).map((tok, i) =>
        tok.cls ? <span key={i} className={`tk-${tok.cls}`}>{tok.text}</span> : tok.text,
      )}
    </>
  );
}

function DiffLine({ line, language }: { line: Line; language: string | null }) {
  const mark = line.kind === "add" ? "+" : line.kind === "del" ? "−" : " ";
  return (
    <tr className={`dl ${line.kind}`}>
      <td className="no old">{line.oldNo ?? ""}</td>
      <td className="no new">{line.newNo ?? ""}</td>
      <td className="mark" aria-hidden="true">{mark}</td>
      <td className="code">
        <Code text={line.text} language={language} />
        {line.crlf && <span className="eol" title={t.crlf}>␍</span>}
        {line.noEol && <span className="eol note" title={t.noEol}>⏎̸</span>}
      </td>
    </tr>
  );
}

function FoldRow({ fold, language }: { fold: Fold; language: string | null }) {
  const [open, setOpen] = useState(false);
  if (open) {
    return (
      <>
        {fold.hidden.map((l, i) => <DiffLine key={i} line={l} language={language} />)}
        <tr className="fold open">
          <td colSpan={4}><button type="button" onClick={() => setOpen(false)}>{t.collapse} {t.unmodifiedLines(fold.hidden.length)}</button></td>
        </tr>
      </>
    );
  }
  return (
    <tr className="fold">
      <td colSpan={4}>
        <button type="button" onClick={() => setOpen(true)}>⋯ {t.unmodifiedLines(fold.hidden.length)} · {t.expand}</button>
      </td>
    </tr>
  );
}

function Rows({ rows, language }: { rows: readonly Row[]; language: string | null }) {
  return (
    <table className="diff" aria-label="Diff">
      <tbody>
        {rows.map((r, i) => (r.kind === "fold" ? <FoldRow key={i} fold={r} language={language} /> : <DiffLine key={i} line={r} language={language} />))}
      </tbody>
    </table>
  );
}

function Result({ result, language }: { result: DiffResult; language: string | null }) {
  if (result.status === "unavailable") {
    return <div className="note">{unavailableMessage(result.reason, result.oldLines, result.newLines)}</div>;
  }
  if (result.identical) return <div className="note">{t.identicalAfterEdits}</div>;
  return <Rows rows={result.rows} language={language} />;
}

function Counts({ added, removed }: { added: number; removed: number }) {
  return (
    <span className="counts">
      <span className="plus">+{added}</span> <span className="minus">−{removed}</span>
    </span>
  );
}

function FileView({ entry, base }: { entry: FileEntry; base: string }) {
  // -1 means "all edits combined"; otherwise the index of one edit.
  const [which, setWhich] = useState(-1);
  const language = languageFor(entry.path);
  const combined = useMemo(() => cumulativeDiff(entry), [entry]);
  const picked = which >= 0 ? entry.edits[which] : undefined;
  const single = useMemo(() => (picked ? editDiff(picked) : null), [picked]);
  const { dir, name } = splitPath(displayPath(entry.path, base));

  return (
    <section className="file" data-path={entry.path}>
      <header>
        <span className="fname">{name}</span>
        <span className="fdir">{dir}</span>
        {entry.created && <span className="badge">{t.newFile}</span>}
        <Counts added={combined.added} removed={combined.removed} />
      </header>

      {entry.gaps.length > 0 && <div className="warn" role="note">{t.chainBroken}</div>}

      {entry.edits.length > 1 && (
        <div className="edits" role="tablist" aria-label={t.edits(entry.edits.length)}>
          <button type="button" role="tab" aria-selected={which === -1} className={which === -1 ? "on" : undefined} onClick={() => setWhich(-1)}>
            {t.allEdits}
          </button>
          {entry.edits.map((e, i) => (
            <button key={e.seq} type="button" role="tab" aria-selected={which === i} className={which === i ? "on" : undefined} onClick={() => setWhich(i)}>
              {t.editN(i + 1)}
            </button>
          ))}
        </div>
      )}

      {entry.withheld.map((w) => (
        <div key={w.seq} className="note">
          {t.tooLargeToDiff(w.oldBytes === null ? "—" : formatBytes(w.oldBytes), formatBytes(w.newBytes))}
        </div>
      ))}

      {entry.edits.length > 0 && <Result result={single ?? combined.cumulative!} language={language} />}
    </section>
  );
}

export function DiffPanel({ session, base, onClose, resizer }: { session: SessionState; base: string; onClose(): void; resizer?: ReactNode }) {
  const ledger = useLedger(session);
  const [only, setOnly] = useState<string | null>(null);
  const shown = only ? ledger.files.filter((f) => f.path === only) : ledger.files;
  const totals = useMemo(
    () => ledger.files.reduce((acc, f) => {
      const d = cumulativeDiff(f);
      return { added: acc.added + d.added, removed: acc.removed + d.removed };
    }, { added: 0, removed: 0 }),
    [ledger],
  );

  return (
    <aside className="changes" aria-label={t.changes}>
      {resizer}
      <header className="ctop">
        <strong>{t.changes}</strong>
        {ledger.files.length > 0 && <span className="muted">{t.filesChanged(ledger.files.length)}</span>}
        {ledger.files.length > 0 && <Counts added={totals.added} removed={totals.removed} />}
        <button type="button" className="close" aria-label={t.closePanel} onClick={onClose}>×</button>
      </header>
      {ledger.files.length === 0 && <div className="hint">{t.noChanges}</div>}
      {ledger.files.length > 0 && (
        <div className="cbody">
          <ul className="tree" aria-label="Changed files">
            {ledger.files.map((f) => {
              const d = cumulativeDiff(f);
              const { name } = splitPath(f.path);
              return (
                <li key={f.path} className={only === f.path ? "on" : undefined}>
                  <button type="button" title={f.path} onClick={() => setOnly(only === f.path ? null : f.path)} data-file={f.path}>
                    <span className="n">{name}</span>
                    <Counts added={d.added} removed={d.removed} />
                  </button>
                </li>
              );
            })}
          </ul>
          <div className="files">
            {shown.map((f) => <FileView key={f.path} entry={f} base={base} />)}
          </div>
        </div>
      )}
    </aside>
  );
}
