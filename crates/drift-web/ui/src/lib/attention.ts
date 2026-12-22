/**
 * Tells the user that drift is waiting for them: a count in the tab title, and a
 * browser notification when the page is not the one they are looking at.
 */
import { useEffect, useRef, useState } from "react";
import type { PermissionRequest } from "../acp/client";
import { t } from "../strings";
import { loadSound, playSound, unlockSound } from "./sound";

const DISMISSED_KEY = "drift.notifications.dismissed";

export function titleWith(base: string, pending: number): string {
  return pending > 0 ? `(${pending}) ${base}` : base;
}

export function noticeFor(request: PermissionRequest): { title: string; body: string } {
  return {
    title: request.toolName === "ask_user" ? t.notifyQuestion : t.notifyPermission,
    body: request.title.length > 120 ? `${request.title.slice(0, 119)}…` : request.title,
  };
}

/** The id a request keeps when a reconnect sends it again. */
export function attentionKey(request: PermissionRequest): string {
  return request.approvalId ?? request.toolCallId;
}

function currentPermission(): NotificationPermission | "unsupported" {
  return typeof Notification === "undefined" ? "unsupported" : Notification.permission;
}

function wasDismissed(): boolean {
  try {
    return localStorage.getItem(DISMISSED_KEY) === "1";
  } catch {
    return false;
  }
}

export function useAttention(approvals: readonly { readonly request: PermissionRequest }[]) {
  const [permission, setPermission] = useState(currentPermission);
  const [dismissed, setDismissed] = useState(wasDismissed);
  const baseTitle = useRef<string | null>(null);
  const seen = useRef(new Set<string>());
  const shown = useRef(new Map<string, Notification>());

  useEffect(() => {
    window.addEventListener("pointerdown", unlockSound);
    window.addEventListener("keydown", unlockSound);
    return () => {
      window.removeEventListener("pointerdown", unlockSound);
      window.removeEventListener("keydown", unlockSound);
    };
  }, []);

  useEffect(() => {
    baseTitle.current ??= document.title;
    document.title = titleWith(baseTitle.current, approvals.length);

    const pending = new Set(approvals.map((a) => attentionKey(a.request)));
    for (const [key, notification] of shown.current) {
      if (pending.has(key)) continue;
      notification.close();
      shown.current.delete(key);
    }

    // One sound for everything that arrived together, whether or not the page has focus.
    const arrived = approvals.find((a) => !seen.current.has(attentionKey(a.request)));
    if (arrived) playSound(loadSound(), noticeFor(arrived.request).title);

    for (const { request } of approvals) {
      const key = attentionKey(request);
      if (seen.current.has(key)) continue;
      seen.current.add(key);
      const looking = document.visibilityState === "visible" && document.hasFocus();
      if (looking || currentPermission() !== "granted") continue;
      const { title, body } = noticeFor(request);
      try {
        const notification = new Notification(title, { body, tag: key });
        notification.onclick = () => {
          window.focus();
          notification.close();
        };
        shown.current.set(key, notification);
      } catch {
        // Some mobile browsers only allow notifications from a service worker.
      }
    }
  }, [approvals]);

  return {
    offer: permission === "default" && !dismissed,
    enable: () => {
      void Notification.requestPermission().then(setPermission);
    },
    dismiss: () => {
      setDismissed(true);
      try {
        localStorage.setItem(DISMISSED_KEY, "1");
      } catch {
        // Ignore storage errors; the offer returns on the next load.
      }
    },
  };
}
