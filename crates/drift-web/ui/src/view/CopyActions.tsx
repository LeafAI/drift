import { useEffect, useRef, useState } from "react";
import { copyTextToClipboard } from "../lib/copy";
import { copyElementAsPng } from "../lib/snapshot";
import { t } from "../strings";

interface Props {
  /** What "copy" puts on the clipboard. */
  text: string;
  /** The rendered element that "copy as PNG" draws. */
  target: () => Element | null | undefined;
  /** The title on the picture, and the name of the file when it has to be saved. */
  label: string;
  file: string;
}

export function CopyActions({ text, target, label, file }: Props) {
  const [textState, setTextState] = useState<"idle" | "copied" | "error">("idle");
  const [pngState, setPngState] = useState<"idle" | "copied" | "downloaded" | "error">("idle");
  const timerRef = useRef<{ text?: ReturnType<typeof setTimeout>; png?: ReturnType<typeof setTimeout> }>({});

  useEffect(() => () => {
    if (timerRef.current.text) clearTimeout(timerRef.current.text);
    if (timerRef.current.png) clearTimeout(timerRef.current.png);
  }, []);

  const onCopyText = async () => {
    const ok = await copyTextToClipboard(text);
    setTextState(ok ? "copied" : "error");
    if (timerRef.current.text) clearTimeout(timerRef.current.text);
    timerRef.current.text = setTimeout(() => setTextState("idle"), 1500);
  };

  const onCopyPng = async () => {
    try {
      const element = target();
      if (!element) throw new Error("nothing to draw");
      setPngState(await copyElementAsPng(element, label, file));
    } catch {
      setPngState("error");
    }
    if (timerRef.current.png) clearTimeout(timerRef.current.png);
    timerRef.current.png = setTimeout(() => setPngState("idle"), 1500);
  };

  const textLabel = textState === "copied" ? t.copied : textState === "error" ? t.copyFailed : t.copyMessage;
  const pngLabel =
    pngState === "copied"
      ? t.copied
      : pngState === "downloaded"
        ? t.downloadedPng
        : pngState === "error"
          ? t.copyFailed
          : t.copyMessagePng;

  return (
    <>
    <button
        type="button"
        className={`msg-action${textState === "copied" ? " ok" : textState === "error" ? " bad" : ""}`}
        aria-label={textLabel}
        title={textLabel}
        onClick={() => void onCopyText()}
      >
        {textState === "copied" ? (
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <polyline points="20 6 9 17 4 12" />
          </svg>
        ) : (
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <rect x="9" y="9" width="13" height="13" rx="2" ry="2" />
            <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
          </svg>
        )}
      </button>
    <button
        type="button"
        className={`msg-action${pngState === "copied" || pngState === "downloaded" ? " ok" : pngState === "error" ? " bad" : ""}`}
        aria-label={pngLabel}
        title={pngLabel}
        onClick={() => void onCopyPng()}
      >
        {pngState === "copied" || pngState === "downloaded" ? (
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <polyline points="20 6 9 17 4 12" />
          </svg>
        ) : (
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <rect x="3" y="3" width="18" height="18" rx="2" ry="2" />
            <circle cx="8.5" cy="8.5" r="1.5" />
            <polyline points="21 15 16 10 5 21" />
          </svg>
        )}
      </button>
    </>
  );
}
