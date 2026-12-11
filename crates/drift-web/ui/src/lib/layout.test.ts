import { describe, expect, test } from "bun:test";
import {
  clampPanelWidth,
  clampSidebarWidth,
  loadPanelWidth,
  loadSidebarCollapsed,
  loadSidebarWidth,
  PANEL_DEFAULT,
  PANEL_MIN,
  savePanelWidth,
  saveSidebarCollapsed,
  saveSidebarWidth,
  SIDEBAR_DEFAULT,
  SIDEBAR_MAX,
  SIDEBAR_MIN,
} from "./layout";

describe("layout widths", () => {
  test("clampSidebarWidth respects min, max, and viewport bounds", () => {
    expect(clampSidebarWidth(100, 1440)).toBe(SIDEBAR_MIN);
    expect(clampSidebarWidth(900, 1440)).toBe(SIDEBAR_MAX);
    expect(clampSidebarWidth(312.6, 1440)).toBe(313);
    expect(clampSidebarWidth(450, 800)).toBe(380);
  });

  test("clampPanelWidth leaves room for sidebar and chat", () => {
    expect(clampPanelWidth(120, 1440, 264)).toBe(PANEL_MIN);
    expect(clampPanelWidth(700, 1440, 264)).toBe(700);
    expect(clampPanelWidth(900, 1100, 264)).toBe(516);
  });

  test("load and save round-trip through storage", () => {
    const map = new Map<string, string>();
    const storage = {
      getItem: (k: string) => map.get(k) ?? null,
      setItem: (k: string, v: string) => { map.set(k, v); },
    };
    expect(loadSidebarWidth(storage)).toBe(SIDEBAR_DEFAULT);
    expect(loadPanelWidth(storage)).toBe(PANEL_DEFAULT);
    saveSidebarWidth(320, storage);
    savePanelWidth(520, storage);
    expect(loadSidebarWidth(storage)).toBe(320);
    expect(loadPanelWidth(storage)).toBe(520);
    expect(loadSidebarCollapsed(storage)).toBe(false);
    saveSidebarCollapsed(true, storage);
    expect(loadSidebarCollapsed(storage)).toBe(true);
    saveSidebarCollapsed(false, storage);
    expect(loadSidebarCollapsed(storage)).toBe(false);
  });
});
