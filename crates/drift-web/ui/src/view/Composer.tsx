import { useMemo, useRef, useState } from "react";
import type { SlashCommand } from "../acp/types";
import { keyAction, matchCommands, slashQuery } from "../lib/composer-keys";
import { t } from "../strings";

interface Props {
  disabled: boolean;
  commands: readonly SlashCommand[];
  initialText?: string;
  onDraftChange?(text: string): void;
  onSend(text: string): void;
}

export function Composer({ disabled, commands, initialText = "", onDraftChange, onSend }: Props) {
  const [text, setText] = useState(initialText);
  const [pick, setPick] = useState(0);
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
        aria-label="Message"
        placeholder={t.composerPlaceholder}
        value={text}
        rows={1}
        disabled={disabled}
        onChange={(e) => { setText(e.target.value); onDraftChange?.(e.target.value); setPick(0); }}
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
