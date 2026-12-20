import { readAttachment, validateAttachmentList, noAttachments, MAX_ATTACHMENTS, type Attachment, type AttachmentCapabilities } from "../lib/attachments";
import { useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { SlashCommand } from "../acp/types";
import { keyAction, matchCommands, slashQuery, stepHistory } from "../lib/composer-keys";
import {
  SPEECH_LANGS,
  advanceTranscript,
  getSpeechRecognitionCtor,
  loadSpeechLang,
  mergeDictation,
  resolveSpeechLang,
  saveSpeechLang,
  type SpeechRecognitionLike,
} from "../lib/speech";
import { t } from "../strings";

interface Props {
  disabled: boolean;
  commands: readonly SlashCommand[];
  history?: readonly string[];
  initialText?: string;
  onDraftChange?(text: string): void;
  onSend(text: string, attachments?: readonly Attachment[]): void;
  attachmentCapabilities?: AttachmentCapabilities;
  pending?: number;
  busy?: boolean;
  /** Optional functional controls; omitted until the corresponding capability exists. */
  attachmentControl?: ReactNode;
  thinkingControl?: ReactNode;
}

export function Composer({ disabled, commands, history = [], initialText = "", onDraftChange, onSend, pending = 0, busy = false, attachmentControl, thinkingControl, attachmentCapabilities = noAttachments }: Props) {
  const [text, setText] = useState(initialText);
  const [expanded, setExpanded] = useState(initialText.includes("\n"));
  const boxRef = useRef<HTMLDivElement>(null);
  const leadingRef = useRef<HTMLDivElement>(null);
  const actionsRef = useRef<HTMLDivElement>(null);
  const measureRef = useRef<HTMLSpanElement>(null);
  const [attachments, setAttachments] = useState<Attachment[]>([]);
  const [readingFiles, setReadingFiles] = useState(false);
  const [attachmentError, setAttachmentError] = useState<string | null>(null);
  const fileInput = useRef<HTMLInputElement>(null);
  const canAttach = attachmentCapabilities.image || attachmentCapabilities.embeddedContext;
  const addFiles = async (files: readonly File[]) => {
    if (disabled || readingFiles || !canAttach) return;
    setAttachmentError(null);
    setReadingFiles(true);
    try {
      if (files.length + attachments.length > MAX_ATTACHMENTS) throw new Error("Attach at most 8 files");
      const next = [...attachments];
      for (const file of files) {
        next.push(await readAttachment(file, attachmentCapabilities));
        validateAttachmentList(next);
      }
      setAttachments(next);
    } catch (error) {
      setAttachmentError(error instanceof Error ? error.message : String(error));
    } finally {
      setReadingFiles(false);
    }
  };
  const [pick, setPick] = useState(0);
  const [historyIndex, setHistoryIndex] = useState<number | null>(null);
  const [listening, setListening] = useState(false);
  const [speechLang, setSpeechLang] = useState(() => loadSpeechLang());
  const [speechError, setSpeechError] = useState<string | null>(null);
  const savedDraft = useRef("");
  const dictationBase = useRef("");
  const recRef = useRef<SpeechRecognitionLike | null>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const compositionEnded = useRef<number | null>(null);

  const speechCtor = useMemo(() => getSpeechRecognitionCtor(), []);
  const query = slashQuery(text);
  const matches = useMemo(() => (query === null ? [] : matchCommands(commands, query)), [commands, query]);
  const showPicker = matches.length > 0;

  // Measure against the hypothetical compact row, not the current textarea
  // width. This prevents the layout oscillating when a wrapped draft expands
  // to the full width. ResizeObserver also handles rotation and future controls.
  useLayoutEffect(() => {
    const box = boxRef.current;
    const input = inputRef.current;
    const actions = actionsRef.current;
    const leading = leadingRef.current;
    const measure = measureRef.current;
    if (!box || !input || !actions || !leading || !measure) return;
    const layout = () => {
      const style = getComputedStyle(box);
      const inputStyle = getComputedStyle(input);
      const available = box.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight)
        - actions.offsetWidth - leading.offsetWidth;
      const textWidth = available - parseFloat(inputStyle.paddingLeft) - parseFloat(inputStyle.paddingRight);
      const next = text.includes("\n") || textWidth < 80 || measure.getBoundingClientRect().width > textWidth;
      if (next !== expanded) {
        setExpanded(next);
        return;
      }
      if (!expanded) {
        // Let CSS center the single line in the fixed-height compact input.
        input.style.removeProperty("height");
        return;
      }
      // Explicitly size the textarea on browsers without field-sizing: content.
      input.style.height = "0px";
      input.style.height = String(input.scrollHeight) + "px";
    };
    layout();
    let frame = 0;
    const observer = new ResizeObserver(() => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(layout);
    });
    observer.observe(box);
    observer.observe(actions);
    observer.observe(leading);
    return () => {
      observer.disconnect();
      cancelAnimationFrame(frame);
    };
  }, [text, expanded, pending, speechLang, attachmentControl, thinkingControl]);

  const stopDictation = () => {
    const rec = recRef.current;
    recRef.current = null;
    if (rec) rec.stop();
    setListening(false);
  };

  useEffect(() => () => {
    recRef.current?.abort();
    recRef.current = null;
  }, []);

  useEffect(() => {
    if (disabled && recRef.current) stopDictation();
  }, [disabled]);

  const startDictation = (langCode: string, baseText: string) => {
    if (!speechCtor || disabled) return;
    setSpeechError(null);
    dictationBase.current = baseText;
    let started = false;
    let hadError = false;
    let manualStop = false;
    let finalTranscript = "";
    const rec = new speechCtor();
    rec.continuous = true;
    rec.interimResults = true;
    rec.lang = resolveSpeechLang(langCode);
    rec.onstart = () => {
      started = true;
    };
    rec.onresult = (event) => {
      const { final, interim } = advanceTranscript(finalTranscript, event);
      finalTranscript = final;
      const next = mergeDictation(dictationBase.current, final, interim);
      setText(next);
      onDraftChange?.(next);
      setPick(0);
      setHistoryIndex(null);
      savedDraft.current = "";
    };
    rec.onerror = (event) => {
      if (event.error === "aborted" || event.error === "no-speech") return;
      hadError = true;
      setSpeechError(
        event.error === "not-allowed" || event.error === "service-not-allowed"
          ? t.micPermissionDenied
          : t.micUnavailable,
      );
    };
    rec.onend = () => {
      if (recRef.current === rec) {
        recRef.current = null;
        setListening(false);
      }
      if (!started && !hadError && !manualStop) {
        setSpeechError(t.micUnsupportedBrowser);
      }
    };
    const origStop = rec.stop.bind(rec);
    rec.stop = () => {
      manualStop = true;
      origStop();
    };
    try {
      recRef.current = rec;
      rec.start();
      setListening(true);
    } catch {
      recRef.current = null;
      setListening(false);
      setSpeechError(t.micUnavailable);
    }
  };

  const toggleDictation = () => {
    if (listening) {
      stopDictation();
      return;
    }
    startDictation(speechLang, text);
  };

  const submit = () => {
    const trimmed = text.trim();
    if ((!trimmed && !attachments.length) || disabled || readingFiles) return;
    if (listening) stopDictation();
    onSend(trimmed, attachments);
    setAttachments([]);
    setAttachmentError(null);
    setText("");
    onDraftChange?.("");
    setPick(0);
    setHistoryIndex(null);
    savedDraft.current = "";
    setSpeechError(null);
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
      {speechError && <div className="speech-err" role="status">{speechError}</div>}
      {attachments.length > 0 && <div className="attachment-list" aria-label="Selected attachments">
        {attachments.map((file, i) => <span className="attachment-chip" key={i}>
          <span>{file.name}</span><button type="button" aria-label={"Remove " + file.name}
            disabled={readingFiles} onClick={() => setAttachments(list => list.filter((_, n) => n !== i))}>×</button>
        </span>)}
      </div>}
      {attachmentError && <div className="attachment-error" role="alert">{attachmentError}</div>}
      <div ref={boxRef} className={`composer-box${expanded ? " expanded" : ""}`}>
        <div ref={leadingRef} className="composer-leading">{attachmentControl}
        {canAttach && <>
          <input name="composer-input" ref={fileInput} type="file" multiple hidden
            accept={[attachmentCapabilities.image ? "image/png,image/jpeg,image/webp,image/gif" : "", attachmentCapabilities.embeddedContext ? "text/*,.txt,.md,.csv,.tsv,.json,.jsonl,.yaml,.yml,.toml,.xml,.log,.py,.rs,.go,.js,.ts,.sql,.sh" : ""].filter(Boolean).join(",")}
            onChange={e => { const files = Array.from(e.currentTarget.files ?? []); e.currentTarget.value = ""; void addFiles(files); }} />
          <button type="button" className="attachment-add" title="Attach files" aria-label="Attach files"
            disabled={disabled || readingFiles || attachments.length >= MAX_ATTACHMENTS} onClick={() => fileInput.current?.click()}>
            <svg viewBox="0 0 24 24" width="20" height="20" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden="true"><path d="M12 5v14M5 12h14"/></svg>
          </button>
        </>}
        </div>
        <div className="composer-measure" aria-hidden="true"><span ref={measureRef}>{text}</span></div>
        <textarea name="message"
          ref={inputRef}
          aria-label="Message"
          placeholder={t.composerPlaceholder}
          value={text}
          rows={1}
          disabled={disabled}
          onPaste={e => {
            const images = Array.from(e.clipboardData.files).filter(file => file.type.startsWith("image/"));
            if (canAttach && images.length) { e.preventDefault(); void addFiles(images); }
          }}
          onChange={(e) => {
            if (listening) stopDictation();
            setSpeechError(null);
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
        <div ref={actionsRef} className="composer-actions">
          {pending > 0 && <span className="composer-queue" role="status">{pending} pending</span>}
          {thinkingControl}
          {speechCtor && (
            <>
              <select name="speech-language"
                className="mic-lang"
                aria-label={t.micLangLabel}
                title={t.micLangLabel}
                value={speechLang}
                disabled={disabled}
                onChange={(e) => {
                  const next = e.target.value;
                  setSpeechLang(next);
                  saveSpeechLang(next);
                  if (listening) {
                    stopDictation();
                    startDictation(next, text);
                  }
                }}
              >
                {SPEECH_LANGS.map((opt) => (
                  <option key={opt.code || "auto"} value={opt.code}>{opt.label}</option>
                ))}
              </select>
              <button
                type="button"
                className={`mic${listening ? " on" : ""}`}
                aria-label={listening ? t.micStop : t.micStart}
                aria-pressed={listening}
                title={listening ? t.micStop : t.micStart}
                disabled={disabled}
                onClick={toggleDictation}
              >
                <svg viewBox="0 0 24 24" width="20" height="20" fill="currentColor" aria-hidden="true">
                  <path d="M12 14c1.66 0 3-1.34 3-3V5c0-1.66-1.34-3-3-3S9 3.34 9 5v6c0 1.66 1.34 3 3 3zm5.3-3c0 3-2.54 5.1-5.3 5.1S6.7 14 6.7 11H5c0 3.41 2.72 6.23 6 6.72V21h2v-3.28c3.28-.48 6-3.3 6-6.72h-1.7z" />
                </svg>
              </button>
            </>
          )}
          <button type="submit" className="send" title={busy ? t.queuePrompt : t.sendQueuedHint}
            aria-label={busy ? t.queuePrompt : t.sendQueued} disabled={disabled || readingFiles || (!text.trim() && !attachments.length)}>
            <svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
              <path d="M12 19V5m-7 7 7-7 7 7" />
            </svg>
          </button>
        </div>
      </div>
    </form>
  );
}
