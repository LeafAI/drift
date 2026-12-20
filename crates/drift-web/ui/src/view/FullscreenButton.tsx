import { useEffect, useState } from "react";
import { t } from "../strings";

// Older Safari exposes only the prefixed document API.
type FullscreenDocument = Document & {
  webkitFullscreenEnabled?: boolean;
  webkitFullscreenElement?: Element | null;
  webkitExitFullscreen?(): void;
  documentElement: HTMLElement & { webkitRequestFullscreen?(): void };
};

export function fullscreenApi(doc: FullscreenDocument) {
  const root = doc.documentElement;
  if (doc.fullscreenEnabled === false) return null;
  if (doc.fullscreenEnabled && root.requestFullscreen && doc.exitFullscreen) {
    return {
      active: () => doc.fullscreenElement === root,
      toggle: () => doc.fullscreenElement === root ? doc.exitFullscreen() : root.requestFullscreen(),
    };
  }
  const enter = root.webkitRequestFullscreen?.bind(root);
  const exit = doc.webkitExitFullscreen?.bind(doc);
  if (doc.webkitFullscreenEnabled && enter && exit) {
    return {
      active: () => doc.webkitFullscreenElement === root,
      toggle: () => doc.webkitFullscreenElement === root ? exit() : enter(),
    };
  }
  return null;
}

export function FullscreenButton() {
  const [api] = useState(() => typeof document === "undefined" ? null : fullscreenApi(document));
  const [active, setActive] = useState(() => api?.active() ?? false);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    if (!api) return;
    const sync = () => {
      setActive(api.active());
      setFailed(false);
    };
    const fail = () => setFailed(true);
    document.addEventListener("fullscreenchange", sync);
    document.addEventListener("webkitfullscreenchange", sync);
    document.addEventListener("webkitfullscreenerror", fail);
    sync();
    return () => {
      document.removeEventListener("fullscreenchange", sync);
      document.removeEventListener("webkitfullscreenchange", sync);
      document.removeEventListener("webkitfullscreenerror", fail);
    };
  }, [api]);

  if (!api) return null;
  const label = active ? t.exitFullscreen : t.enterAppFullscreen;
  return (
    <>
      <button type="button" className="nav-link app-fullscreen" title={label} aria-label={label}
        onClick={async () => {
          setFailed(false);
          try { await api.toggle(); } catch { setFailed(true); }
        }}>
        <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor"
          strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
          <path d={active
            ? "M9 3v6H3m12-6v6h6M3 15h6v6m12-6h-6v6"
            : "M9 3H3v6m12-6h6v6M3 15v6h6m12-6v6h-6"} />
        </svg>
      </button>
      {failed && <span role="alert">{t.fullscreenFailed}</span>}
    </>
  );
}
