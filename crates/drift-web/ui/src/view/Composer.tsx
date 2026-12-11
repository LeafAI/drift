import { useMemo, useRef, useState } from "react";
import type { SlashCommand } from "../acp/types";
import { keyAction, matchCommands, slashQuery, stepHistory } from "../lib/composer-keys";
import { t } from "../strings";

interface Props {
  disabled: boolean;
  commands: readonly SlashCommand[];
  history?: readonly string[];
  initialText?: string;
  onDraftChange?(text: string): void;
  onSend(text: string): void;
}

export function Composer({ disabled, commands, history = [], initialText = "", onDraftChange, onSend }: Props) {
  const [text, setText] = useState(initialText);
  const [pick, setPick] = useState(0);
  const [historyIndex, setHistoryIndex] = useState<number | null>(null);
  const savedDraft = useRef("");
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const compositionEnded = useRef<number | null>(null);

  const query = slashQuery(text);
  const matches = useMemo(() => (query === null ? [] : matchCommands(commands, query)), [commands, query]);
  const showPicker = matches.length > 0;

  const submit = () => {
    const trimmed = text.trim();
    if (!trimmed || disabled) return;
    onSend(trimmed);
    setText("");
    onDraftChange?.("");
    setPick(0);
    setHistoryIndex(null);
    savedDraft.current = "";
  };

  return (
    <form className="composer" onSubmit={(e) => { e.preventDefault(); submit(); }}>
      {showPicker && (
        <ul className="commands" role="listbox" aria-label="Commands">
          {matches.map((c, i) => (
            <li key={c.name} role="option" aria-selected={i === pick}>
              <button type="button" className={i === pick ? "on" : undefined}
                onMouseDown={(e) => { e.preventDefault(); const v = `/${c.name} `; setText(v); onDraftChange?.(v); }}>
                <b>/{c.name}</b> <span>{c.description}</span>{c.hint ? <i> {c.hint}</i> : null}
              </button>
            </li>
          ))}
        </ul>
      )}
      <textarea
        ref={inputRef}
        aria-label="Message"
        placeholder={t.composerPlaceholder}
        value={text}
        rows={1}
        disabled={disabled}
        onChange={(e) => {
          setText(e.target.value);
          onDraftChange?.(e.target.value);
          setPick(0);
          setHistoryIndex(null);
          savedDraft.current = "";
        }}
        onCompositionEnd={() => { compositionEnded.current = performance.now(); }}
        onKeyDown={(e) => {
          if (showPicker && (e.key === "ArrowDown" || e.key === "ArrowUp")) {
            e.preventDefault();
            setPick((p) => (p + (e.key === "ArrowDown" ? 1 : matches.length - 1)) % matches.length);
            return;
          }
          if (showPicker && e.key === "Tab") {
            e.preventDefault();
            const c = matches[pick];
            if (c) { const v = `/${c.name} `; setText(v); onDraftChange?.(v); }
            return;
          }
          const since = compositionEnded.current === null ? null : performance.now() - compositionEnded.current;
          const composing = e.nativeEvent.isComposing || e.keyCode === 229 || (since !== null && since >= 0 && since < 50);
          if (!composing && !e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
            const el = e.currentTarget;
            const nav = stepHistory({
              key: e.key,
              text,
              selectionStart: el.selectionStart ?? text.length,
              selectionEnd: el.selectionEnd ?? text.length,
              history,
              index: historyIndex,
              savedDraft: savedDraft.current,
            });
            if (nav) {
              e.preventDefault();
              savedDraft.current = nav.savedDraft;
              setHistoryIndex(nav.index);
              setText(nav.text);
              onDraftChange?.(nav.text);
              setPick(0);
              requestAnimationFrame(() => {
                const target = inputRef.current;
                if (target) target.setSelectionRange(nav.text.length, nav.text.length);
              });
              return;
            }
          }
          const action = keyAction(
            { key: e.key, shiftKey: e.shiftKey, ctrlKey: e.ctrlKey, metaKey: e.metaKey, altKey: e.altKey,
              isComposing: e.nativeEvent.isComposing, keyCode: e.keyCode },
            since,
          );
          if (action === "send") { e.preventDefault(); submit(); }
        }}
      />
    </form>
  );
}
