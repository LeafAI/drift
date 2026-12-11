import { describe, expect, test } from "bun:test";
import {
  advanceTranscript,
  getSpeechRecognitionCtor,
  joinTranscript,
  loadSpeechLang,
  mergeDictation,
  resolveSpeechLang,
  saveSpeechLang,
} from "./speech";

describe("speech helpers", () => {
  test("getSpeechRecognitionCtor prefers SpeechRecognition, skips Opera, and falls back to webkitSpeechRecognition", () => {
    class Std {}
    class Webkit {}
    expect(getSpeechRecognitionCtor({ SpeechRecognition: Std, webkitSpeechRecognition: Webkit })).toBe(Std as never);
    expect(getSpeechRecognitionCtor({ webkitSpeechRecognition: Webkit })).toBe(Webkit as never);
    expect(getSpeechRecognitionCtor({
      SpeechRecognition: Std,
      navigator: { userAgent: "Mozilla/5.0 Chrome/155.0.0.0 Safari/537.36 OPR/139.0.0.0" },
    })).toBeNull();
    expect(getSpeechRecognitionCtor({})).toBeNull();
    expect(getSpeechRecognitionCtor(undefined)).toBeNull();
  });

  test("advanceTranscript accumulates finalized statements even if browser resets results", () => {
    const e1 = {
      resultIndex: 0,
      results: {
        length: 1,
        0: { isFinal: true, length: 1, 0: { transcript: "first statement" } },
      },
    };
    const r1 = advanceTranscript("", e1);
    expect(r1).toEqual({ final: "first statement", interim: "" });

    // Browser resets results to length 1 for the second utterance:
    const e2 = {
      resultIndex: 0,
      results: {
        length: 1,
        0: { isFinal: false, length: 1, 0: { transcript: "second" } },
      },
    };
    const r2 = advanceTranscript(r1.final, e2);
    expect(r2).toEqual({ final: "first statement", interim: "second" });
    expect(mergeDictation("", r2.final, r2.interim)).toBe("first statement second");

    const e3 = {
      resultIndex: 0,
      results: {
        length: 1,
        0: { isFinal: true, length: 1, 0: { transcript: "second statement" } },
      },
    };
    const r3 = advanceTranscript(r2.final, e3);
    expect(r3).toEqual({ final: "first statement second statement", interim: "" });
  });

  test("joinTranscript and mergeDictation join text cleanly with a space only when needed", () => {
    expect(joinTranscript("", "hello")).toBe("hello");
    expect(joinTranscript("hello", "world")).toBe("hello world");
    expect(mergeDictation("", "hello", "")).toBe("hello");
    expect(mergeDictation("fix", "the bug", "")).toBe("fix the bug");
    expect(mergeDictation("fix ", "the bug", " now")).toBe("fix the bug now");
    expect(mergeDictation("line 1\n", "line 2", "")).toBe("line 1\nline 2");
    expect(mergeDictation("keep", "", "")).toBe("keep");
  });

  test("loadSpeechLang and saveSpeechLang validate and persist supported language codes", () => {
    const store = new Map<string, string>();
    const storage = {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => { store.set(k, v); },
    };

    expect(loadSpeechLang(undefined)).toBe("");
    expect(loadSpeechLang(storage)).toBe("");

    saveSpeechLang("zh-CN", storage);
    expect(loadSpeechLang(storage)).toBe("zh-CN");

    saveSpeechLang("invalid-XX", storage);
    expect(loadSpeechLang(storage)).toBe("");

    store.set("drift.speechLang", "unknown-YY");
    expect(loadSpeechLang(storage)).toBe("");

    const broken = {
      getItem: () => { throw new Error("denied"); },
      setItem: () => { throw new Error("quota"); },
    };
    expect(() => saveSpeechLang("en-US", broken)).not.toThrow();
    expect(loadSpeechLang(broken)).toBe("");
  });

  test("resolveSpeechLang prefers explicit selection, then browser language, then en-US", () => {
    expect(resolveSpeechLang("zh-HK", "en-US")).toBe("zh-HK");
    expect(resolveSpeechLang("", "zh-TW")).toBe("zh-TW");
    expect(resolveSpeechLang("", "")).toBe("en-US");
    expect(resolveSpeechLang("", undefined)).toBe("en-US");
  });
});
