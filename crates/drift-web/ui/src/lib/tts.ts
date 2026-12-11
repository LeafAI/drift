/** Client-side Web Speech API (TTS) support for the `_speak` ACP extension tool. */

export const SPEECH_STORAGE_KEY = "drift.web.speech.enabled";
export const SPEAK_TOOL_NAME = "_speak";
const MAX_SPEECH_CHARS = 4000;

export interface ClientToolDefinition {
  readonly name: string;
  readonly description: string;
  readonly inputSchema: Record<string, unknown>;
}

export const SPEAK_TOOL_SCHEMA: ClientToolDefinition = {
  name: SPEAK_TOOL_NAME,
  description:
    "Speak a short message aloud asynchronously in the user's browser using the Web Speech API. Returns immediately once playback starts; a subsequent call with interrupt=true (default) stops any previous utterance. If muted in the web UI, returns { spoken: false, muted: true }.",
  inputSchema: {
    type: "object",
    properties: {
      text: {
        type: "string",
        description: "The plain-text message to read aloud (no markdown formatting).",
      },
      lang: {
        type: "string",
        description: "Optional BCP-47 language tag (e.g. 'en-US', 'zh-CN').",
      },
      rate: {
        type: "number",
        description: "Optional speech rate multiplier (0.5 to 2.0, default 1.0).",
      },
      pitch: {
        type: "number",
        description: "Optional pitch multiplier (0.5 to 2.0, default 1.0).",
      },
      interrupt: {
        type: "boolean",
        description: "Whether to stop any currently playing speech before starting (default true).",
      },
    },
    required: ["text"],
    additionalProperties: false,
  },
};

export interface SpeakResult {
  readonly spoken: boolean;
  readonly queued?: boolean;
  readonly muted?: boolean;
  readonly error?: string;
}

export interface SpeakRequest {
  readonly text: string;
  readonly lang?: string;
  readonly rate?: number;
  readonly pitch?: number;
  readonly interrupt: boolean;
}

export function isSpeechSupported(): boolean {
  return (
    typeof window !== "undefined" &&
    "speechSynthesis" in window &&
    typeof window.speechSynthesis?.speak === "function" &&
    typeof SpeechSynthesisUtterance !== "undefined"
  );
}

export function loadSpeechEnabled(storage?: Pick<Storage, "getItem">): boolean {
  try {
    const s = storage ?? (typeof localStorage !== "undefined" ? localStorage : undefined);
    const v = s?.getItem(SPEECH_STORAGE_KEY);
    return v === null || v === undefined ? true : v === "1";
  } catch {
    return true;
  }
}

export function saveSpeechEnabled(enabled: boolean, storage?: Pick<Storage, "setItem">): void {
  try {
    const s = storage ?? (typeof localStorage !== "undefined" ? localStorage : undefined);
    s?.setItem(SPEECH_STORAGE_KEY, enabled ? "1" : "0");
  } catch {
    // Ignore storage quota or private-mode errors.
  }
}

export function parseSpeakRequest(params: unknown): SpeakRequest | null {
  if (typeof params !== "object" || params === null || Array.isArray(params)) return null;
  const r = params as Record<string, unknown>;
  if (typeof r.text !== "string") return null;
  const trimmed = r.text.trim();
  if (!trimmed) return null;
  const text = trimmed.length > MAX_SPEECH_CHARS ? trimmed.slice(0, MAX_SPEECH_CHARS) : trimmed;
  const lang = typeof r.lang === "string" && r.lang.trim() ? r.lang.trim() : undefined;
  const rate =
    typeof r.rate === "number" && Number.isFinite(r.rate) ? Math.min(2, Math.max(0.5, r.rate)) : undefined;
  const pitch =
    typeof r.pitch === "number" && Number.isFinite(r.pitch) ? Math.min(2, Math.max(0.5, r.pitch)) : undefined;
  const interrupt = typeof r.interrupt === "boolean" ? r.interrupt : true;
  return {
    text,
    ...(lang ? { lang } : {}),
    ...(rate !== undefined ? { rate } : {}),
    ...(pitch !== undefined ? { pitch } : {}),
    interrupt,
  };
}

function pickVoice(lang?: string): SpeechSynthesisVoice | undefined {
  try {
    const voices = window.speechSynthesis.getVoices();
    if (!voices.length) return undefined;
    if (lang) {
      const lower = lang.toLowerCase();
      const prefix = lower.split("-")[0]!;
      return (
        voices.find((v) => v.lang.toLowerCase() === lower) ??
        voices.find((v) => v.lang.toLowerCase().startsWith(prefix)) ??
        voices.find((v) => v.default) ??
        voices[0]
      );
    }
    return voices.find((v) => v.default) ?? voices[0];
  } catch {
    return undefined;
  }
}

/**
 * Unlock Chrome's speechSynthesis engine inside a direct user-gesture handler.
 * Browsers do not show an audio-output permission prompt; instead they gate TTS
 * behind a gesture-initiated speak().
 */
export function unlockSpeech(silent = false): void {
  if (!isSpeechSupported()) return;
  try {
    const synth = window.speechSynthesis;
    if (synth.paused) synth.resume();
    const u = new SpeechSynthesisUtterance(silent ? "" : "Voice enabled");
    if (silent) u.volume = 0;
    else u.rate = 1.1;
    const voice = pickVoice();
    if (voice) u.voice = voice;
    synth.speak(u);
  } catch {
    // Best-effort unlock.
  }
}

export function stopSpeech(): void {
  if (!isSpeechSupported()) return;
  try {
    window.speechSynthesis.cancel();
  } catch {
    // Best-effort cancellation.
  }
}

/**
 * Starts speaking asynchronously and returns immediately without waiting for
 * playback to finish (avoiding tool-call timeouts). By default, cancels any
 * in-progress utterance so the next `_speak` call interrupts cleanly.
 */
export function speakText(params: unknown, isEnabled: () => boolean): Promise<SpeakResult> {
  const req = parseSpeakRequest(params);
  if (!req) {
    return Promise.resolve({ spoken: false, error: "invalid _speak parameters: non-empty text required" });
  }
  if (!isEnabled()) {
    return Promise.resolve({
      spoken: false,
      muted: true,
      error: "Voice output is muted in the web UI. Click the speaker (Voice) button in the top bar to enable it.",
    });
  }
  if (!isSpeechSupported()) {
    return Promise.resolve({ spoken: false, error: "speechSynthesis unavailable in this browser" });
  }
  try {
    const synth = window.speechSynthesis;
    if (req.interrupt) synth.cancel();
    if (synth.paused) synth.resume();
    const utterance = new SpeechSynthesisUtterance(req.text);
    const voice = pickVoice(req.lang);
    if (voice) utterance.voice = voice;
    if (req.lang) utterance.lang = req.lang;
    if (req.rate !== undefined) utterance.rate = req.rate;
    if (req.pitch !== undefined) utterance.pitch = req.pitch;
    utterance.onerror = (ev) => {
      if (ev.error !== "canceled" && ev.error !== "interrupted") {
        console.warn("speechSynthesis error:", ev.error);
      }
    };
    synth.speak(utterance);
    return Promise.resolve({ spoken: true, queued: true });
  } catch (e) {
    return Promise.resolve({ spoken: false, error: e instanceof Error ? e.message : String(e) });
  }
}
