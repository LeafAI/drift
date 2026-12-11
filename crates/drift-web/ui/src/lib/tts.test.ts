import { describe, expect, test } from "bun:test";
import {
  SPEAK_TOOL_NAME,
  SPEAK_TOOL_SCHEMA,
  SPEECH_STORAGE_KEY,
  loadSpeechEnabled,
  parseSpeakRequest,
  saveSpeechEnabled,
  speakText,
} from "./tts";

describe("speech helper", () => {
  test("schema uses ACP extension namespace prefix", () => {
    expect(SPEAK_TOOL_SCHEMA.name).toBe(SPEAK_TOOL_NAME);
    expect(SPEAK_TOOL_NAME.startsWith("_")).toBe(true);
    expect(SPEAK_TOOL_SCHEMA.inputSchema.required).toEqual(["text"]);
  });

  test("parseSpeakRequest validates and clamps fields", () => {
    expect(parseSpeakRequest(null)).toBeNull();
    expect(parseSpeakRequest({ text: "   " })).toBeNull();
    expect(parseSpeakRequest({ text: 42 })).toBeNull();
    expect(parseSpeakRequest({ text: " Hello world ", lang: " en-US ", rate: 5, pitch: 0.1, interrupt: false })).toEqual({
      text: "Hello world",
      lang: "en-US",
      rate: 2,
      pitch: 0.5,
      interrupt: false,
    });
  });

  test("load and save default to enabled and round-trip", () => {
    const map = new Map<string, string>();
    const storage = {
      getItem: (k: string) => map.get(k) ?? null,
      setItem: (k: string, v: string) => {
        map.set(k, v);
      },
    };
    expect(loadSpeechEnabled(storage)).toBe(true);
    saveSpeechEnabled(false, storage);
    expect(loadSpeechEnabled(storage)).toBe(false);
    saveSpeechEnabled(true, storage);
    expect(map.get(SPEECH_STORAGE_KEY)).toBe("1");
    expect(loadSpeechEnabled(storage)).toBe(true);
    saveSpeechEnabled(false, storage);
    expect(loadSpeechEnabled(storage)).toBe(false);
  });

  test("speakText returns muted when disabled and error on invalid input", async () => {
    expect(await speakText({}, () => true)).toEqual({
      spoken: false,
      error: "invalid _speak parameters: non-empty text required",
    });
    expect(await speakText({ text: "Done" }, () => false)).toEqual({
      spoken: false,
      muted: true,
      error: "Voice output is muted in the web UI. Click the speaker (Voice) button in the top bar to enable it.",
    });
  });
});
