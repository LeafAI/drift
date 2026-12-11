import { describe, expect, test } from "bun:test";
import { applyTheme, loadTheme, parseTheme, saveTheme } from "./theme";

describe("theme", () => {
  test("parseTheme accepts valid values and defaults to system", () => {
    expect(parseTheme("light")).toBe("light");
    expect(parseTheme("dark")).toBe("dark");
    expect(parseTheme("system")).toBe("system");
    expect(parseTheme(null)).toBe("system");
    expect(parseTheme("sepia")).toBe("system");
  });

  test("loadTheme and saveTheme round-trip through storage", () => {
    const map = new Map<string, string>();
    const storage = {
      getItem: (k: string) => map.get(k) ?? null,
      setItem: (k: string, v: string) => { map.set(k, v); },
    };
    expect(loadTheme(storage)).toBe("system");
    saveTheme("dark", storage);
    expect(loadTheme(storage)).toBe("dark");
    saveTheme("light", storage);
    expect(loadTheme(storage)).toBe("light");
  });

  test("applyTheme sets and clears data-theme and colorScheme", () => {
    const root = {
      dataset: {} as Record<string, string | undefined>,
      style: { colorScheme: "" },
    } as unknown as HTMLElement;

    applyTheme("dark", root);
    expect(root.dataset.theme).toBe("dark");
    expect(root.style.colorScheme).toBe("dark");

    applyTheme("light", root);
    expect(root.dataset.theme).toBe("light");
    expect(root.style.colorScheme).toBe("light");

    applyTheme("system", root);
    expect(root.dataset.theme).toBeUndefined();
    expect(root.style.colorScheme).toBe("light dark");
  });
});
