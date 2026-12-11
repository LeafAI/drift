import { describe, expect, test } from "bun:test";
import { collectTranscript, getSpeechRecognitionCtor, mergeDictation } from "./speech";

describe("speech helpers", () => {
  test("getSpeechRecognitionCtor prefers SpeechRecognition and falls back to webkitSpeechRecognition", () => {
    class Std {}
    class Webkit {}
    expect(getSpeechRecognitionCtor({ SpeechRecognition: Std, webkitSpeechRecognition: Webkit })).toBe(Std as never);
    expect(getSpeechRecognitionCtor({ webkitSpeechRecognition: Webkit })).toBe(Webkit as never);
    expect(getSpeechRecognitionCtor({})).toBeNull();
    expect(getSpeechRecognitionCtor(undefined)).toBeNull();
  });

  test("collectTranscript separates final and interim segments", () => {
    const results = {
      length: 3,
      0: { isFinal: true, length: 1, 0: { transcript: "hello " } },
      1: { isFinal: true, length: 1, 0: { transcript: "world" } },
      2: { isFinal: false, length: 1, 0: { transcript: " today" } },
    };
    expect(collectTranscript(results)).toEqual({ final: "hello world", interim: " today" });
  });

  test("mergeDictation joins base text cleanly with a space only when needed", () => {
    expect(mergeDictation("", "hello", "")).toBe("hello");
    expect(mergeDictation("fix", "the bug", "")).toBe("fix the bug");
    expect(mergeDictation("fix ", "the bug", " now")).toBe("fix the bug now");
    expect(mergeDictation("line 1\n", "line 2", "")).toBe("line 1\nline 2");
    expect(mergeDictation("keep", "", "")).toBe("keep");
  });
});
