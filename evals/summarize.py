"""Summarise one or more Inspect `.eval` logs produced by the drift suites.

    python summarize.py logs/custom/*.eval          # per-sample table + totals
    python summarize.py --json logs/custom/x.eval   # machine-readable

Reports pass/fail per sample alongside the efficiency metrics the ACP runner
collects (generations, tokens, tool calls, wall time) so two runs can be
compared on cost as well as on accuracy.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from inspect_ai.log import read_eval_log


def summarise(path: str) -> dict:
    log = read_eval_log(path)
    rows = []
    for s in log.samples or []:
        score = next(iter((s.scores or {}).values()), None)
        meta = (score.metadata if score and score.metadata else {}) or {}
        m = meta.get("drift_metrics") or (s.metadata or {}).get("drift_metrics") or {}
        rows.append(
            {
                "id": str(s.id),
                "pass": bool(score and score.value == 1.0),
                "completed": bool(m.get("ok")),
                "elapsed_s": m.get("elapsed_seconds"),
                "generations": m.get("generations"),
                "tool_calls": m.get("tool_calls"),
                "tool_failures": m.get("tool_failures"),
                "input_tokens": m.get("input_tokens"),
                "output_tokens": m.get("output_tokens"),
                "cache_read_tokens": m.get("cache_read_tokens"),
                "cache_new_tokens": m.get("cache_new_tokens"),
                "error": m.get("error") or (s.error.message[:120] if s.error else None),
                "explanation": (score.explanation or "")[-160:] if score else "",
            }
        )
    n = len(rows)
    passed = sum(r["pass"] for r in rows)

    def total(key: str) -> int:
        return sum(int(r[key] or 0) for r in rows)

    return {
        "log": Path(path).name,
        "status": log.status,
        "samples": n,
        "passed": passed,
        "accuracy": round(passed / n, 3) if n else None,
        "not_completed": sum(not r["completed"] for r in rows),
        "total_generations": total("generations"),
        "total_tool_calls": total("tool_calls"),
        "total_input_tokens": total("input_tokens"),
        "total_output_tokens": total("output_tokens"),
        "total_cache_read_tokens": total("cache_read_tokens"),
        "total_cache_new_tokens": total("cache_new_tokens"),
        "rows": rows,
    }


def print_table(summary: dict) -> None:
    print(f"== {summary['log']}  status={summary['status']}  accuracy={summary['accuracy']} ({summary['passed']}/{summary['samples']})  turns not completed={summary['not_completed']}")
    header = f"{'sample':<28} {'ok':<4} {'sec':>7} {'gen':>4} {'tools':>5} {'fail':>4} {'in':>7} {'out':>7} {'cacheR':>8} {'cacheW':>8}  note"
    print(header)
    for r in summary["rows"]:
        note = r["error"] or ("" if r["pass"] else r["explanation"].replace("\n", " | "))
        print(
            f"{r['id']:<28} {('PASS' if r['pass'] else 'FAIL') if r['completed'] else 'ERR':<4} {str(r['elapsed_s'] or ''):>7} {str(r['generations'] or ''):>4} "
            f"{str(r['tool_calls'] or ''):>5} {str(r['tool_failures'] or ''):>4} {str(r['input_tokens'] or ''):>7} "
            f"{str(r['output_tokens'] or ''):>7} {str(r['cache_read_tokens'] or ''):>8} {str(r['cache_new_tokens'] or ''):>8}  {note[:100]}"
        )
    print(
        f"{'TOTAL':<28} {'':<4} {'':>7} {summary['total_generations']:>4} {summary['total_tool_calls']:>5} {'':>4} "
        f"{summary['total_input_tokens']:>7} {summary['total_output_tokens']:>7} {summary['total_cache_read_tokens']:>8} {summary['total_cache_new_tokens']:>8}"
    )
    print()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("logs", nargs="+")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    summaries = [summarise(p) for p in args.logs]
    if args.json:
        json.dump(summaries, sys.stdout, indent=2)
        return 0
    for s in summaries:
        print_table(s)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
