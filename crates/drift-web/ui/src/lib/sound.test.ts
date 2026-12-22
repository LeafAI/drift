import { expect, test } from "bun:test";
import { parseSound, SOUNDS, TONES } from "./sound";

test("an unknown or missing choice falls back to the chime", () => {
  expect(parseSound(null)).toBe("chime");
  expect(parseSound("nope")).toBe("chime");
  expect(parseSound("off")).toBe("off");
});

test("every choice except speech and off has tones", () => {
  for (const { id } of SOUNDS) if (id !== "voice" && id !== "off") expect(TONES[id].length).toBeGreaterThan(0);
});
