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

/** Returns Chrome/Web Speech API constructor when available in the current browser. */
export function getSpeechRecognitionCtor(
  win: { SpeechRecognition?: unknown; webkitSpeechRecognition?: unknown } | undefined =
    typeof window !== "undefined" ? (window as unknown as { SpeechRecognition?: unknown; webkitSpeechRecognition?: unknown }) : undefined,
): SpeechRecognitionCtor | null {
  if (!win) return null;
  const ctor = win.SpeechRecognition ?? win.webkitSpeechRecognition;
  return typeof ctor === "function" ? (ctor as SpeechRecognitionCtor) : null;
}

/** Extracts accumulated final and interim text from a Web Speech API result list. */
export function collectTranscript(results: SpeechRecognitionEventLike["results"]): { final: string; interim: string } {
  let final = "";
  let interim = "";
  for (let i = 0; i < results.length; i++) {
    const res = results[i];
    if (!res || res.length === 0) continue;
    const alt = res[0]?.transcript ?? "";
    if (!alt) continue;
    if (res.isFinal) final += alt;
    else interim += alt;
  }
  return { final, interim };
}

/** Merges pre-dictation draft text with spoken final + interim transcripts. */
export function mergeDictation(baseText: string, finalText: string, interimText: string): string {
  const spoken = `${finalText}${interimText}`.trimStart();
  if (!spoken) return baseText;
  if (!baseText) return spoken;
  const sep = /\s$/.test(baseText) ? "" : " ";
  return `${baseText}${sep}${spoken}`;
}
