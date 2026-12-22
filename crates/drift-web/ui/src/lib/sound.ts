/**
 * The built-in sounds for "drift is waiting for you". They are synthesised in the
 * browser, so no audio files are shipped.
 */

export const SOUNDS = [
  { id: "chime", label: "Chime" },
  { id: "ping", label: "Ping" },
  { id: "marimba", label: "Marimba" },
  { id: "knock", label: "Knock" },
  { id: "voice", label: "Spoken message" },
  { id: "off", label: "Off" },
] as const;

export type SoundId = (typeof SOUNDS)[number]["id"];

const STORAGE_KEY = "drift.notifications.sound";

interface Tone {
  readonly freq: number;
  /** Seconds after the sound starts. */
  readonly at: number;
  readonly length: number;
  readonly wave: OscillatorType;
}

const tone = (freq: number, at: number, length: number, wave: OscillatorType = "sine"): Tone => ({ freq, at, length, wave });

export const TONES: Record<Exclude<SoundId, "voice" | "off">, readonly Tone[]> = {
  chime: [tone(659, 0, 0.5), tone(880, 0.18, 0.7)],
  ping: [tone(1319, 0, 0.35)],
  marimba: [tone(523, 0, 0.18, "triangle"), tone(659, 0.12, 0.18, "triangle"), tone(784, 0.24, 0.35, "triangle")],
  knock: [tone(180, 0, 0.09, "square"), tone(180, 0.16, 0.09, "square")],
};

export function parseSound(raw: string | null | undefined): SoundId {
  return SOUNDS.find((s) => s.id === raw)?.id ?? "chime";
}

export function loadSound(): SoundId {
  try {
    return parseSound(localStorage.getItem(STORAGE_KEY));
  } catch {
    return "chime";
  }
}

export function saveSound(sound: SoundId): void {
  try {
    localStorage.setItem(STORAGE_KEY, sound);
  } catch {
    // Ignore storage errors; the choice lasts until the page is closed.
  }
}

let context: AudioContext | null = null;

/** Browsers only start audio after a click or key press, so call this from one. */
export function unlockSound(): void {
  if (typeof AudioContext === "undefined") return;
  context ??= new AudioContext();
  if (context.state === "suspended") void context.resume().catch(() => {});
}

export function playSound(sound: SoundId, spoken: string): void {
  if (sound === "off") return;
  if (sound === "voice") {
    if (typeof speechSynthesis !== "undefined") speechSynthesis.speak(new SpeechSynthesisUtterance(spoken));
    return;
  }
  // Scheduling on a suspended context would play the sound late, on the next click.
  if (!context || context.state !== "running") return;
  const start = context.currentTime;
  for (const { freq, at, length, wave } of TONES[sound]) {
    const oscillator = context.createOscillator();
    const gain = context.createGain();
    oscillator.type = wave;
    oscillator.frequency.value = freq;
    gain.gain.setValueAtTime(wave === "square" ? 0.12 : 0.25, start + at);
    gain.gain.exponentialRampToValueAtTime(0.001, start + at + length);
    oscillator.connect(gain).connect(context.destination);
    oscillator.start(start + at);
    oscillator.stop(start + at + length);
  }
}
