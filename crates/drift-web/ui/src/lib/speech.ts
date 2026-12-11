export interface SpeechRecognitionAlternativeLike {
  readonly transcript: string;
}

export interface SpeechRecognitionResultLike {
  readonly isFinal: boolean;
  readonly length: number;
  [index: number]: SpeechRecognitionAlternativeLike | undefined;
}

export interface SpeechRecognitionEventLike {
  readonly resultIndex: number;
  readonly results: {
    readonly length: number;
    [index: number]: SpeechRecognitionResultLike | undefined;
  };
}

export interface SpeechRecognitionErrorEventLike {
  readonly error: string;
}

export interface SpeechRecognitionLike {
  continuous: boolean;
  interimResults: boolean;
  lang: string;
  onstart: (() => void) | null;
  onresult: ((event: SpeechRecognitionEventLike) => void) | null;
  onerror: ((event: SpeechRecognitionErrorEventLike) => void) | null;
  onend: (() => void) | null;
  start(): void;
  stop(): void;
  abort(): void;
}

export type SpeechRecognitionCtor = new () => SpeechRecognitionLike;

/**
 * Returns the Web Speech API constructor when supported and backed by a
 * working speech engine (Opera exposes the stub without a speech API key).
 */
export function getSpeechRecognitionCtor(
  win: { SpeechRecognition?: unknown; webkitSpeechRecognition?: unknown; navigator?: { userAgent?: string } } | undefined =
    typeof window !== "undefined"
      ? (window as unknown as { SpeechRecognition?: unknown; webkitSpeechRecognition?: unknown; navigator?: { userAgent?: string } })
      : undefined,
): SpeechRecognitionCtor | null {
  if (!win) return null;
  const ua = win.navigator?.userAgent ?? "";
  if (/\bOPR\//.test(ua)) return null;
  const ctor = win.SpeechRecognition ?? win.webkitSpeechRecognition;
  return typeof ctor === "function" ? (ctor as SpeechRecognitionCtor) : null;
}

/** Joins two transcript/draft fragments with a single space when needed. */
export function joinTranscript(left: string, right: string): string {
  const r = right.trimStart();
  if (!r) return left;
  if (!left) return r;
  return /\s$/.test(left) ? `${left}${r}` : `${left} ${r}`;
}

/**
 * Advances accumulated final text from `event.resultIndex` onward and returns
 * the updated final transcript plus any current interim text. Accumulating
 * across events keeps earlier utterances even when a browser resets `results`.
 */
export function advanceTranscript(
  priorFinal: string,
  event: SpeechRecognitionEventLike,
): { final: string; interim: string } {
  let final = priorFinal;
  let interim = "";
  const start = Math.max(0, event.resultIndex || 0);
  for (let i = start; i < event.results.length; i++) {
    const res = event.results[i];
    if (!res || res.length === 0) continue;
    const alt = res[0]?.transcript ?? "";
    if (!alt) continue;
    if (res.isFinal) final = joinTranscript(final, alt);
    else interim = joinTranscript(interim, alt);
  }
  return { final, interim };
}

/** Merges pre-dictation draft text with spoken final + interim transcripts. */
export function mergeDictation(baseText: string, finalText: string, interimText: string): string {
  const spoken = joinTranscript(finalText, interimText);
  return joinTranscript(baseText, spoken);
}
