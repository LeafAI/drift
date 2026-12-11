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
