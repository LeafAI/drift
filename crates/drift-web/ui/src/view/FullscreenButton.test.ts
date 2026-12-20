import { expect, test } from "bun:test";
import { fullscreenApi } from "./FullscreenButton";

test("targets the document root and follows external fullscreen changes", async () => {
  const root = { requestFullscreen: async () => { doc.fullscreenElement = root; } };
  const doc = {
    documentElement: root,
    fullscreenEnabled: true,
    fullscreenElement: null as typeof root | null,
    exitFullscreen: async () => { doc.fullscreenElement = null; },
  };
  const api = fullscreenApi(doc as unknown as Document)!;
  expect(api.active()).toBe(false);
  await api.toggle();
  expect(api.active()).toBe(true);
  doc.fullscreenElement = null; // Browser exit (Escape).
  expect(api.active()).toBe(false);
  await api.toggle();
  await api.toggle();
  expect(api.active()).toBe(false);
});

test("only offers the Safari fallback when the standard API is absent", () => {
  const root = { webkitRequestFullscreen() { doc.webkitFullscreenElement = this; } };
  const doc = {
    documentElement: root,
    webkitFullscreenEnabled: true,
    webkitFullscreenElement: null as typeof root | null,
    webkitExitFullscreen() { this.webkitFullscreenElement = null; },
  };
  const api = fullscreenApi(doc as unknown as Document)!;
  api.toggle();
  expect(api.active()).toBe(true);
  api.toggle();
  expect(api.active()).toBe(false);
  expect(fullscreenApi({ ...doc, fullscreenEnabled: false } as unknown as Document)).toBeNull();
  expect(fullscreenApi({ documentElement: {} } as Document)).toBeNull();
});
