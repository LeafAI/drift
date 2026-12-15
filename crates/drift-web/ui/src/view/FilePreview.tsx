import { createElement, Fragment, useMemo, type ReactNode } from "react";
import type { ReadFileResult } from "../acp/client";
import { formatBytes } from "../diff/format";
import { highlightLine } from "../diff/highlight";
import { splitPath } from "../diff/ledger";
import {
  formatJsonPreview,
  parseDelimited,
  parseHtmlPreview,
  previewKindFor,
  svgDataUri,
  type HtmlNode,
} from "../diff/preview";
import { t } from "../strings";
import { Markdown } from "./Markdown";

const VOID_TAGS = new Set(["br", "hr", "img", "col", "wbr"]);
const MAX_DELIMITED_ROWS = 500;

function renderHtmlNodes(nodes: readonly HtmlNode[]): ReactNode[] {
  return nodes.map((node, idx) => {
    if (node.kind === "text") return node.text;
    const props: Record<string, unknown> = { key: idx };
    for (const [k, v] of Object.entries(node.attrs)) {
      if (k === "colspan") props.colSpan = Number.parseInt(v, 10) || undefined;
      else if (k === "rowspan") props.rowSpan = Number.parseInt(v, 10) || undefined;
      else if (k === "start") props.start = Number.parseInt(v, 10) || undefined;
      else if (k === "open") props.open = true;
      else props[k] = v;
    }
    if (node.tag === "a") {
      props.target = "_blank";
      props.rel = "noopener noreferrer nofollow";
    }
    if (VOID_TAGS.has(node.tag)) {
      return createElement(node.tag, props);
    }
    return createElement(node.tag, props, ...renderHtmlNodes(node.children));
  });
}

function HtmlPreview({ content }: { content: string }) {
  const parsed = useMemo(() => parseHtmlPreview(content), [content]);
  return (
    <div className="file-preview preview-html">
      {parsed.title && <div className="preview-html-title">{parsed.title}</div>}
      <div className="preview-html-body">{renderHtmlNodes(parsed.nodes)}</div>
    </div>
  );
}

function DelimitedPreview({ content, delimiter }: { content: string; delimiter: "," | "\t" }) {
  const parsed = useMemo(() => parseDelimited(content, delimiter, MAX_DELIMITED_ROWS), [content, delimiter]);
  if (parsed.headers.length === 0) {
    return <div className="note">{t.emptyFolder}</div>;
  }
  return (
    <div className="file-preview">
      {parsed.truncated && <div className="note">{t.previewTruncatedRows(MAX_DELIMITED_ROWS)}</div>}
      <div className="preview-table-wrap">
        <table className="preview-table">
          <thead>
            <tr>
              {parsed.headers.map((h, i) => (
                <th key={i}>{h}</th>
              ))}
            </tr>
          </thead>
          <tbody>
            {parsed.rows.map((row, r) => (
              <tr key={r}>
                {parsed.headers.map((_, c) => (
                  <td key={c}>{row[c] ?? ""}</td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}

function JsonPreview({ content }: { content: string }) {
  const { formatted } = useMemo(() => formatJsonPreview(content), [content]);
  const lines = useMemo(() => formatted.split(/\r?\n/), [formatted]);
  return (
    <pre className="file-preview preview-json">
      <code>
        {lines.map((line, i) => (
          <Fragment key={i}>
            {highlightLine(line, "json").map((tok, j) =>
              tok.cls ? (
                <span key={j} className={`tk-${tok.cls}`}>
                  {tok.text}
                </span>
              ) : (
                tok.text
              ),
            )}
            {i < lines.length - 1 ? "\n" : ""}
          </Fragment>
        ))}
      </code>
    </pre>
  );
}

export function FilePreview({
  path,
  file,
  loading,
  error,
}: {
  path: string;
  file?: ReadFileResult;
  loading: boolean;
  error?: string;
}) {
  if (loading && !file) return <div className="hint">{t.loadingFiles}</div>;
  if (error) {
    return (
      <div className="warn" role="alert">
        {error}
      </div>
    );
  }
  if (!file) return null;

  const kind = previewKindFor(path, file.mimeType);
  const { name } = splitPath(path);

  if (kind === "image") {
    if (file.truncated) return <div className="note">{t.imageTooLarge}</div>;
    if (!file.content) return <div className="note">{t.fileBinary}</div>;
    const mime = file.mimeType ?? "image/png";
    return (
      <div className="file-preview">
        <div className="preview-img-wrap">
          <img className="preview-img" src={`data:${mime};base64,${file.content}`} alt={name} />
        </div>
        <div className="preview-meta">{formatBytes(file.size)}</div>
      </div>
    );
  }

  if (file.binary || file.content === null) {
    return <div className="note">{t.fileBinary}</div>;
  }

  if (kind === "svg") {
    return (
      <div className="file-preview">
        {file.truncated && <div className="note">{t.fileTruncated}</div>}
        <div className="preview-img-wrap">
          <img className="preview-img" src={svgDataUri(file.content)} alt={name} />
        </div>
        <div className="preview-meta">{formatBytes(file.size)}</div>
      </div>
    );
  }

  if (kind === "markdown") {
    return (
      <div className="file-preview preview-md">
        {file.truncated && <div className="note">{t.fileTruncated}</div>}
        <Markdown source={file.content} />
      </div>
    );
  }

  if (kind === "html") {
    return (
      <>
        {file.truncated && <div className="note">{t.fileTruncated}</div>}
        <HtmlPreview content={file.content} />
      </>
    );
  }

  if (kind === "csv" || kind === "tsv") {
    return (
      <>
        {file.truncated && <div className="note">{t.fileTruncated}</div>}
        <DelimitedPreview content={file.content} delimiter={kind === "tsv" ? "\t" : ","} />
      </>
    );
  }

  if (kind === "json") {
    return (
      <>
        {file.truncated && <div className="note">{t.fileTruncated}</div>}
        <JsonPreview content={file.content} />
      </>
    );
  }

  return <div className="note">{t.fileBinary}</div>;
}
