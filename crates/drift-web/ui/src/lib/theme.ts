import { useCallback, useEffect, useState } from "react";

export type ThemePreference = "system" | "light" | "dark";

const STORAGE_KEY = "drift.theme";

export function parseTheme(raw: string | null | undefined): ThemePreference {
  if (raw === "light" || raw === "dark" || raw === "system") return raw;
  return "system";
}

export function loadTheme(storage?: Pick<Storage, "getItem"> | null): ThemePreference {
  try {
    const store = storage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    return parseTheme(store?.getItem(STORAGE_KEY));
  } catch {
    return "system";
  }
}

export function saveTheme(theme: ThemePreference, storage?: Pick<Storage, "setItem"> | null): void {
  try {
    const store = storage ?? (typeof localStorage !== "undefined" ? localStorage : null);
    store?.setItem(STORAGE_KEY, theme);
  } catch {
    // Ignore storage errors (e.g. private mode or restricted cookies).
  }
}

export function applyTheme(theme: ThemePreference, root?: HTMLElement | null): void {
  const el = root ?? (typeof document !== "undefined" ? document.documentElement : null);
  if (!el) return;
  if (theme === "system") {
    delete el.dataset.theme;
    el.style.colorScheme = "light dark";
  } else {
    el.dataset.theme = theme;
    el.style.colorScheme = theme;
  }
}

export function initTheme(): ThemePreference {
  const pref = loadTheme();
  applyTheme(pref);
  return pref;
}

export function useTheme(): [ThemePreference, (next: ThemePreference) => void] {
  const [theme, setThemeState] = useState<ThemePreference>(() => loadTheme());

  useEffect(() => {
    applyTheme(theme);
  }, [theme]);

  const setTheme = useCallback((next: ThemePreference) => {
    setThemeState(next);
    saveTheme(next);
    applyTheme(next);
  }, []);

  return [theme, setTheme];
}
