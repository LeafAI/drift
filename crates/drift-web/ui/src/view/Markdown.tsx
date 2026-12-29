import { useRef, type ReactNode } from "react";
import { renderMarkdown, type Block, type Inline } from "../lib/markdown";
import { CopyActions } from "./CopyActions";
import { MessageImage } from "./MessageImage";

/**
 * Renders the sanitised tree from lib/markdown as React elements.
 *
 * There is no `dangerouslySetInnerHTML` here, by design: every node is a React
 * element or a text string, which React escapes. The only addresses taken from
 * model output are a link's `href`, which `renderMarkdown` has already reduced
 * to a normalised http, https or mailto URL, and a picture that is part of the
 * message, which it has reduced to base64 data of a bitmap.
 */
function Inlines({ nodes }: { nodes: readonly Inline[] }): ReactNode {
  return nodes.map((n, i) => {
    switch (n.t) {
      case "text":
        return n.text;
      case "strong":
        return <strong key={i}><Inlines nodes={n.children} /></strong>;
      case "em":
        return <em key={i}><Inlines nodes={n.children} /></em>;
      case "del":
        return <del key={i}><Inlines nodes={n.children} /></del>;
      case "code":
        return <code key={i}>{n.text}</code>;
      case "br":
        return <br key={i} />;
      case "image":
        return <MessageImage key={i} alt={n.alt} src={n.src} />;
      case "link":
        // `noreferrer` keeps this page's URL (and any #token) out of the Referer.
        return <a key={i} href={n.href} target="_blank" rel="noopener noreferrer nofollow"><Inlines nodes={n.children} /></a>;
    }
  });
}

function CodeBlock({ lang, text }: { lang: string; text: string }) {
  const code = useRef<HTMLPreElement>(null);
  return (
    <div className="code-block">
      <pre ref={code} data-lang={lang || undefined}><code>{text}</code></pre>
      <div className="code-actions">
        <CopyActions text={text} target={() => code.current} label={lang || "Code"} file="drift-code.png" />
      </div>
    </div>
  );
}

function Table({ table }: { table: Extract<Block, { t: "table" }> }) {
  const shown = useRef<HTMLDivElement>(null);
  return (
    <div className="table-block">
      <div className="table-wrap" ref={shown}>
        <table>
          <thead><tr>{table.head.map((c, j) => <th key={j}><Inlines nodes={c} /></th>)}</tr></thead>
          <tbody>{table.rows.map((r, j) => <tr key={j}>{r.map((c, k) => <td key={k}><Inlines nodes={c} /></td>)}</tr>)}</tbody>
        </table>
      </div>
      <div className="table-actions">
        <CopyActions text={table.source} target={() => shown.current} label="Table" file="drift-table.png" />
      </div>
    </div>
  );
}

function Blocks({ blocks }: { blocks: readonly Block[] }): ReactNode {
  return blocks.map((b, i) => {
    switch (b.t) {
      case "p":
        return <p key={i}><Inlines nodes={b.children} /></p>;
      case "h": {
        const H = (`h${b.level}`) as "h1" | "h2" | "h3" | "h4" | "h5" | "h6";
        return <H key={i}><Inlines nodes={b.children} /></H>;
      }
      case "code":
        return <CodeBlock key={i} lang={b.lang} text={b.text} />;
      case "quote":
        return <blockquote key={i}><Blocks blocks={b.children} /></blockquote>;
      case "list": {
        const items = b.items.map((it, j) => <li key={j}><Blocks blocks={it} /></li>);
        return b.ordered ? <ol key={i} start={b.start}>{items}</ol> : <ul key={i}>{items}</ul>;
      }
      case "table":
        return <Table key={i} table={b} />;
      case "hr":
        return <hr key={i} />;
    }
  });
}

export function Markdown({ source }: { source: string }) {
  return <div className="md"><Blocks blocks={renderMarkdown(source)} /></div>;
}
