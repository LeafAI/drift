/**
 * What a keypress in the message box should do.
 *
 * Enter sends, Shift+Enter inserts a newline -- except while an input method
 * (Chinese, Japanese, Korean, ...) is composing, when Enter confirms the
 * candidate and must NOT send. Getting this wrong sends half-typed messages for
 * every IME user.
 *
 * Three signals are needed because browsers disagree:
 * - `isComposing` is the standard flag, true during composition;
 * - `keyCode === 229` is what Chrome/Firefox report for keys an IME consumed;
 * - Safari fires `compositionend` *before* the confirming Enter's `keydown`, so
 *   by then `isComposing` is already false. A `keydown` arriving within a few
 *   milliseconds of `compositionend` is the same keystroke.
 */

export interface KeyInfo {
  readonly key: string;
  readonly shiftKey: boolean;
  readonly ctrlKey: boolean;
  readonly metaKey: boolean;
  readonly altKey: boolean;
  readonly isComposing: boolean;
  readonly keyCode: number;
}

export type KeyAction = "send" | "newline" | "default";

/** How long after `compositionend` an Enter still counts as the one that confirmed it. */
export const COMPOSITION_END_GRACE_MS = 50;

export function keyAction(e: KeyInfo, msSinceCompositionEnd: number | null): KeyAction {
  if (e.key !== "Enter") return "default";
  if (e.isComposing || e.keyCode === 229) return "default";
  if (msSinceCompositionEnd !== null && msSinceCompositionEnd >= 0 && msSinceCompositionEnd < COMPOSITION_END_GRACE_MS) {
    return "default";
  }
  // Ctrl/Cmd/Alt+Enter are left to the browser rather than guessed at.
  if (e.ctrlKey || e.metaKey || e.altKey) return "default";
  return e.shiftKey ? "newline" : "send";
}

/** The slash-command the box is currently completing, if any. */
export function slashQuery(text: string): string | null {
  // Only a command at the very start of the message, with no whitespace yet.
  const m = /^\/([^\s/]*)$/.exec(text);
  return m ? (m[1] ?? "") : null;
}

export function matchCommands<T extends { readonly name: string }>(commands: readonly T[], query: string): T[] {
  const q = query.toLowerCase();
  const starts = commands.filter((c) => c.name.toLowerCase().startsWith(q));
  const contains = commands.filter((c) => !c.name.toLowerCase().startsWith(q) && c.name.toLowerCase().includes(q));
  return [...starts, ...contains];
}
