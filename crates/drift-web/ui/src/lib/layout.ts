export const SIDEBAR_DEFAULT = 264;
export const SIDEBAR_MIN = 180;
export const SIDEBAR_MAX = 480;

export const PANEL_DEFAULT = 460;
export const PANEL_MIN = 280;
export const PANEL_MAX = 960;

const SIDEBAR_KEY = "drift.sidebarWidth";
const PANEL_KEY = "drift.panelWidth";
const SIDEBAR_COLLAPSED_KEY = "drift.sidebarCollapsed";

export function clampSidebarWidth(width: number, viewportWidth = 1440): number {
  const maxByViewport = Math.max(SIDEBAR_MIN, viewportWidth - 420);
  const max = Math.min(SIDEBAR_MAX, maxByViewport);
  return Math.round(Math.min(max, Math.max(SIDEBAR_MIN, width)));
}

export function clampPanelWidth(
  width: number,
  viewportWidth = 1440,
  sidebarWidth = SIDEBAR_DEFAULT,
): number {
  const maxByViewport = Math.max(PANEL_MIN, viewportWidth - sidebarWidth - 320);
  const max = Math.min(PANEL_MAX, maxByViewport);
  return Math.round(Math.min(max, Math.max(PANEL_MIN, width)));
}

function readNumber(key: string, storage?: Pick<Storage, "getItem"> | null): number | null {
  try {
    const store = storage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    const raw = store?.getItem(key);
    if (!raw) return null;
    const n = Number(raw);
    return Number.isFinite(n) && n > 0 ? n : null;
  } catch {
    return null;
  }
}

function writeNumber(key: string, value: number, storage?: Pick<Storage, "setItem"> | null): void {
  try {
    const store = storage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    store?.setItem(key, String(Math.round(value)));
  } catch {
    // Ignore storage errors.
  }
}

export function loadSidebarWidth(storage?: Pick<Storage, "getItem"> | null): number {
  const saved = readNumber(SIDEBAR_KEY, storage);
  return saved === null ? SIDEBAR_DEFAULT : clampSidebarWidth(saved);
}

export function loadPanelWidth(storage?: Pick<Storage, "getItem"> | null): number {
  const saved = readNumber(PANEL_KEY, storage);
  return saved === null ? PANEL_DEFAULT : clampPanelWidth(saved);
}

export function saveSidebarWidth(width: number, storage?: Pick<Storage, "setItem"> | null): void {
  writeNumber(SIDEBAR_KEY, width, storage);
}

export function savePanelWidth(width: number, storage?: Pick<Storage, "setItem"> | null): void {
  writeNumber(PANEL_KEY, width, storage);
}

export function loadSidebarCollapsed(storage?: Pick<Storage, "getItem"> | null): boolean {
  try {
    const store = storage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    return store?.getItem(SIDEBAR_COLLAPSED_KEY) === "1";
  } catch {
    return false;
  }
}

export function saveSidebarCollapsed(
  collapsed: boolean,
  storage?: Pick<Storage, "setItem"> | null,
): void {
  try {
    const store = storage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    store?.setItem(SIDEBAR_COLLAPSED_KEY, collapsed ? "1" : "0");
  } catch {
    // Ignore storage errors.
  }
}

export const MAX_LAYOUT_ROWS = 4;
export const MAX_LAYOUT_COLS = 4;

type LayoutDim = 1 | 2 | 3 | 4;
export type SessionLayout = `${LayoutDim}x${LayoutDim}`;

export const SESSION_LAYOUT_DEFAULT: SessionLayout = "1x1";

const SESSION_LAYOUT_KEY = "drift.sessionLayout";
const GRID_LAYOUT_KEY = "drift.gridLayout";

export function makeSessionLayout(rows: number, cols: number): SessionLayout {
  const r = Math.min(MAX_LAYOUT_ROWS, Math.max(1, Math.round(rows))) as LayoutDim;
  const c = Math.min(MAX_LAYOUT_COLS, Math.max(1, Math.round(cols))) as LayoutDim;
  return `${r}x${c}`;
}

export function isSessionLayout(value: unknown): value is SessionLayout {
  return typeof value === "string" && /^[1-4]x[1-4]$/.test(value);
}

/** Dimensions for a row×column layout preset (e.g. "1x2" is 1 row, 2 columns). */
export function layoutDims(layout: SessionLayout): { rows: number; cols: number } {
  const [r, c] = layout.split("x").map(Number);
  return { rows: r || 1, cols: c || 1 };
}

export function layoutCapacity(layout: SessionLayout): number {
  const { cols, rows } = layoutDims(layout);
  return cols * rows;
}

export function visibleSessionIds(
  openOrder: readonly string[],
  activeId: string | null,
  layout: SessionLayout,
): string[] {
  const cap = layoutCapacity(layout);
  if (cap <= 1) return activeId && openOrder.includes(activeId) ? [activeId] : openOrder.slice(0, 1);
  if (openOrder.length <= cap) return [...openOrder];
  const base = openOrder.slice(0, cap);
  if (activeId && openOrder.includes(activeId) && !base.includes(activeId)) {
    base[base.length - 1] = activeId;
  }
  return base;
}

export function loadSessionLayout(storage?: Pick<Storage, "getItem"> | null): SessionLayout {
  try {
    const store = storage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    const raw = store?.getItem(SESSION_LAYOUT_KEY);
    return isSessionLayout(raw) ? raw : SESSION_LAYOUT_DEFAULT;
  } catch {
    return SESSION_LAYOUT_DEFAULT;
  }
}

export function saveSessionLayout(
  layout: SessionLayout,
  storage?: Pick<Storage, "setItem"> | null,
): void {
  try {
    const store = storage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    store?.setItem(SESSION_LAYOUT_KEY, layout);
    if (layoutCapacity(layout) > 1) store?.setItem(GRID_LAYOUT_KEY, layout);
  } catch {
    // Ignore storage errors.
  }
}

/** The multi-pane layout to return to: the last one picked, else 2x2. */
export function loadGridLayout(storage?: Pick<Storage, "getItem"> | null): SessionLayout {
  try {
    const store = storage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    const raw = store?.getItem(GRID_LAYOUT_KEY);
    return isSessionLayout(raw) && layoutCapacity(raw) > 1 ? raw : "2x2";
  } catch {
    return "2x2";
  }
}
