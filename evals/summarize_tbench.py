"""Per-task table for a Harbor job, separating failures by who caused them.

    python summarize_tbench.py jobs/<job>

pass / wrong  the turn finished and the verifier accepted / rejected the result
timeout       the turn ran out of time
provider      the model API returned an error
harness       setup, container or verifier trouble; says nothing about drift
"""

from __future__ import annotations

import json
import re
import sys
from collections import Counter
from pathlib import Path


def classify(trial: Path, result: dict, metrics: dict) -> str:
    reward_file = trial / "verifier" / "reward.txt"
    log = trial / "verifier" / "test-stdout.txt"
    out = log.read_text(errors="replace") if log.exists() else ""
    # Verifiers download uv and pytest first and write reward 0 if that fails, so
    # only a pytest summary line proves the work was judged at all.
    judged = re.search(r"^=+ .*\b\d+ (passed|failed|errors?)\b.* =+\s*$", out, re.M)
    if not metrics or not reward_file.exists() or not judged:
        return "harness"
    if float(reward_file.read_text().strip() or 0) == 1.0:
        return "pass"
    error = metrics.get("error") or ""
    if "timed out" in error:
        return "timeout"
    if "Provider error" in error or "API error" in error:
        return "provider"
    return "harness" if error else "wrong"


def main() -> int:
    counts: Counter[str] = Counter()
    print(f"{'task':<30} {'outcome':<9} {'sec':>6} {'gen':>4} {'tools':>5} {'out':>7}  note")
    for path in sorted(Path(sys.argv[1]).glob("*/result.json")):
        trial, result = path.parent, json.loads(path.read_text())
        mfile = trial / "agent" / "drift-metrics.json"
        m = json.loads(mfile.read_text()) if mfile.exists() else {}
        outcome = classify(trial, result, m)
        counts[outcome] += 1
        exc = (result.get("exception_info") or {}).get("exception_type") or ""
        print(
            f"{result.get('task_name', trial.name):<30} {outcome:<9} {m.get('elapsed_seconds', 0):>6.0f} "
            f"{m.get('generations', 0):>4} {m.get('tool_calls', 0):>5} {m.get('output_tokens', 0):>7}  "
            f"{(m.get('error') or exc)[:80]}"
        )
    print("  ".join(f"{k}={v}" for k, v in sorted(counts.items())))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
