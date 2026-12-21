import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { coalescedSubscribe, type Store } from "../store/store";

export function useStore<T>(store: Store<T>): T {
  const subscribe = useMemo(() => coalescedSubscribe(store.subscribe), [store]);
  return useSyncExternalStore(subscribe, store.get, store.get);
}

/** Re-renders every `intervalMs` while `active`, for a live timer. */
export function useNow(active: boolean, intervalMs = 1000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active) return;
    setNow(Date.now());
    const id = setInterval(() => setNow(Date.now()), intervalMs);
    return () => clearInterval(id);
  }, [active, intervalMs]);
  return now;
}

/** Match the CSS phone/tablet drawer breakpoint without changing desktop preferences. */
export function useCompactLayout(): boolean {
  const query = "(max-width: 900px)";
  const [compact, setCompact] = useState(() => window.matchMedia(query).matches);
  useEffect(() => {
    const media = window.matchMedia(query);
    const update = () => setCompact(media.matches);
    update();
    media.addEventListener("change", update);
    return () => media.removeEventListener("change", update);
  }, []);
  return compact;
}

/** Dynamic viewport units do not account for the keyboard on every browser.
 * Use the visible viewport at normal zoom, and leave pinch zoom alone. */
export function useVisibleViewport(): void {
  useEffect(() => {
    const viewport = window.visualViewport;
    if (!viewport) return;
    const update = () => {
      const root = document.documentElement;
      if (Math.abs(viewport.scale - 1) < 0.01) {
        root.style.setProperty("--visible-height", String(viewport.height) + "px");
        root.style.setProperty("--visible-top", String(viewport.offsetTop) + "px");
      } else {
        root.style.removeProperty("--visible-height");
        root.style.removeProperty("--visible-top");
      }
    };
    update();
    viewport.addEventListener("resize", update);
    viewport.addEventListener("scroll", update);
    return () => {
      viewport.removeEventListener("resize", update);
      viewport.removeEventListener("scroll", update);
      document.documentElement.style.removeProperty("--visible-height");
      document.documentElement.style.removeProperty("--visible-top");
    };
  }, []);
}
