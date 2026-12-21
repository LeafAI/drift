import { describe, expect, test } from "bun:test";
import {
  clampPanelWidth,
  clampSidebarWidth,
  loadPanelWidth,
  loadSidebarCollapsed,
  layoutCapacity,
  layoutDims,
  loadGridLayout,
  loadSessionLayout,
  loadSidebarWidth,
  saveSessionLayout,
  SESSION_LAYOUT_DEFAULT,
  visibleSessionIds,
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

describe("session layouts", () => {
  test("dims and capacity match each preset", () => {
    expect(layoutDims("1x1")).toEqual({ cols: 1, rows: 1 });
    expect(layoutDims("2x1")).toEqual({ rows: 2, cols: 1 });
    expect(layoutDims("1x2")).toEqual({ rows: 1, cols: 2 });
    expect(layoutDims("2x2")).toEqual({ cols: 2, rows: 2 });
    expect(layoutDims("2x3")).toEqual({ rows: 2, cols: 3 });
    expect(layoutDims("3x2")).toEqual({ rows: 3, cols: 2 });
    expect(layoutDims("3x3")).toEqual({ rows: 3, cols: 3 });
    expect(layoutDims("4x4")).toEqual({ rows: 4, cols: 4 });
    expect(layoutCapacity("3x3")).toBe(9);
    expect(layoutCapacity("4x4")).toBe(16);
  });

  test("visibleSessionIds keeps activeId visible when open sessions exceed capacity", () => {
    expect(visibleSessionIds(["a", "b", "c", "d"], "b", "1x1")).toEqual(["b"]);
    expect(visibleSessionIds(["a", "b"], "a", "2x2")).toEqual(["a", "b"]);
    expect(visibleSessionIds(["a", "b", "c", "d"], "d", "2x1")).toEqual(["a", "d"]);
    expect(visibleSessionIds(["a", "b", "c", "d"], "b", "2x1")).toEqual(["a", "b"]);
  });

  test("load and save session layout fall back to 1x1", () => {
    const map = new Map<string, string>();
    const storage = {
      getItem: (k: string) => map.get(k) ?? null,
      setItem: (k: string, v: string) => { map.set(k, v); },
    };
    expect(loadSessionLayout(storage)).toBe(SESSION_LAYOUT_DEFAULT);
    saveSessionLayout("2x2", storage);
    expect(loadSessionLayout(storage)).toBe("2x2");
    map.set("drift.sessionLayout", "9x9");
    expect(loadSessionLayout(storage)).toBe("1x1");
  });
});

describe("grid layout memory", () => {
  test("returns the last multi-pane layout, surviving a switch to 1x1", () => {
    const data = new Map<string, string>();
    const storage = {
      getItem: (k: string) => data.get(k) ?? null,
      setItem: (k: string, v: string) => void data.set(k, v),
    };
    expect(loadGridLayout(storage)).toBe("2x2");
    saveSessionLayout("3x2", storage);
    saveSessionLayout("1x1", storage);
    expect(loadGridLayout(storage)).toBe("3x2");
  });
});
