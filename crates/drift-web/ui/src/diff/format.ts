import type { Unavailable } from "./engine";
import { t } from "../strings";

export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(n < 10 * 1024 ? 1 : 0)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

export function unavailableMessage(reason: Unavailable, oldLines: number, newLines: number): string {
  switch (reason) {
    case "too_many_lines":
      return t.tooManyLines(oldLines, newLines);
    case "too_different":
      return t.tooDifferent(oldLines, newLines);
    case "too_many_rows":
      return t.tooManyRows(oldLines, newLines);
  }
}
