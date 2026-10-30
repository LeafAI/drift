#!/usr/bin/env python3
"""Compare how much of each provider's subscription window the same fixed task consumes.

For each provider it runs the same read-only task N times through the real `drift acp` agent loop,
reads the account's usage windows (`drift usage --json`) before and after, and sums the tokens the
run actually sent from the session's io.jsonl. The result is "% of window per run" and
"% of window per million tokens", which is the ratio that decides how long a subscription lasts.

Read this before trusting a number:
  * Windows report whole percents, so one small run moves nothing. Use --repeat 5 or more.
  * The windows belong to the ACCOUNT. Any other client on it (Codex, the ChatGPT app, Claude Code,
    another machine) moves them too. Stop those first, or the ratio measures them instead.
  * The usage endpoints are undocumented and may lag a few seconds; --settle waits before reading.

Only read-only tools are approved; every other permission request is rejected.

    python3 docs/probes/quota_compare.py -p gpt61solp -p sonnet55 --repeat 5
    python3 docs/probes/quota_compare.py -p gpt61solp --dry-run   # check the driver, spend nothing
"""

import argparse
import glob
import json
import os
import subprocess
import sys
import time

READ_ONLY_TOOLS = {
    "file_read", "file_grep", "file_glob", "file_search", "file_exists", "file_info",
    "directory_list", "media_read",
}

DEFAULT_TASK = (
    "Without modifying anything, read crates/drift-core/src/replay.rs, "
    "crates/drift/src/followup.rs and crates/drift/src/generation_watch.rs, "
    "then search the repository for every use of `ProviderReplay`. "
    "Finish with exactly five bullet points: what each file is for, and how they relate."
)


def run_usage(drift, provider):
    """Returns {window_name: used_percent} or None when the provider has no usage endpoint."""
    out = subprocess.run(
        [drift, "usage", "--provider", provider, "--json"], capture_output=True, text=True
    )
    if out.returncode != 0:
        return None
    try:
        rows = json.loads(out.stdout)
        usage = rows[0].get("usage")
        if not usage:
            return None
        return {w["name"]: w["used_percent"] for w in usage["windows"]}
    except (ValueError, KeyError, IndexError, TypeError):
        return None


class Acp:
    def __init__(self, drift, provider, cwd):
        self.proc = subprocess.Popen(
            [drift, "--log-level", "error", "acp", "-p", provider],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            text=True, cwd=cwd,
        )
        self.next_id = 0
        self.denied = []

    def send(self, obj):
        self.proc.stdin.write(json.dumps(obj) + "\n")
        self.proc.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
        return self.next_id

    def answer_permission(self, msg):
        params = msg.get("params", {})
        tool = (params.get("toolCall", {}).get("_meta") or {}).get("toolName", "")
        want = "allow" if tool in READ_ONLY_TOOLS else "reject"
        options = params.get("options", [])
        pick = next((o for o in options
                     if want in o.get("optionId", "") and "always" not in o.get("optionId", "")), None)
        if want == "reject":
            self.denied.append(tool)
        if pick is None:
            outcome = {"outcome": "cancelled"}
        else:
            outcome = {"outcome": "selected", "optionId": pick["optionId"]}
        self.send({"jsonrpc": "2.0", "id": msg["id"], "result": {"outcome": outcome}})

    def wait_for(self, request_id, timeout):
        deadline = time.time() + timeout
        while time.time() < deadline:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError("drift exited before answering")
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if msg.get("method") == "session/request_permission":
                self.answer_permission(msg)
            elif msg.get("id") == request_id:
                if "error" in msg:
                    raise RuntimeError(f"drift returned an error: {msg['error']}")
                return msg.get("result", {})
        raise TimeoutError(f"no answer within {timeout}s")

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=20)
        except Exception:
            self.proc.kill()


def run_task(drift, provider, task, cwd, timeout):
    acp = Acp(drift, provider, cwd)
    try:
        acp.wait_for(acp.request("initialize", {"protocolVersion": 1, "clientCapabilities": {}}), 60)
        session = acp.wait_for(acp.request("session/new", {"cwd": cwd, "mcpServers": []}), 60)
        sid = session["sessionId"]
        started = time.time()
        result = acp.wait_for(
            acp.request("session/prompt",
                        {"sessionId": sid, "prompt": [{"type": "text", "text": task}]}),
            timeout,
        )
        return sid, result.get("stopReason"), time.time() - started, acp.denied
    finally:
        acp.close()


def session_tokens(sid):
    """Sums what the model calls of one session actually sent and received."""
    totals = dict(calls=0, new_input=0, cache_read=0, output=0, models=set())
    paths = glob.glob(os.path.expanduser(f"~/.drift/sessions/*/{sid}/io.jsonl"))
    for path in paths:
        with open(path, errors="ignore") as fh:
            for line in fh:
                if "response" not in line:
                    continue
                try:
                    event = json.loads(line)
                except ValueError:
                    continue
                usage = (event.get("response") or {}).get("usage") if event.get("direction") == "response" else None
                if not usage:
                    continue
                totals["calls"] += 1
                totals["models"].add((event.get("response") or {}).get("model_used") or "?")
                totals["new_input"] += usage.get("input_tokens", 0) + usage.get("cache_creation_tokens", 0)
                totals["cache_read"] += usage.get("cache_read_tokens", 0)
                totals["output"] += usage.get("output_tokens", 0)
    return totals


def measure(drift, provider, task, cwd, repeat, settle, timeout):
    before = run_usage(drift, provider)
    runs = []
    for n in range(1, repeat + 1):
        print(f"  [{provider}] run {n}/{repeat} ...", flush=True)
        sid, stop, seconds, denied = run_task(drift, provider, task, cwd, timeout)
        tokens = session_tokens(sid)
        runs.append(dict(session=sid, stop=stop, seconds=round(seconds, 1), denied=denied,
                         **{**tokens, "models": sorted(tokens["models"])}))
        print(f"    {stop}, {tokens['calls']} calls, {seconds:.0f}s, model {sorted(tokens['models'])}"
              + (f", rejected: {sorted(set(denied))}" if denied else ""), flush=True)
    time.sleep(settle)
    after = run_usage(drift, provider)
    return before, after, runs


def report(provider, before, after, runs):
    total = {k: sum(r[k] for r in runs) for k in ("calls", "new_input", "cache_read", "output")}
    models = sorted({m for r in runs for m in r["models"]})
    total["models"] = models
    side = total["new_input"] + total["cache_read"]
    print(f"\n== {provider} (answered by {', '.join(models) or 'nobody'}): "
          f"{len(runs)} runs, {total['calls']} model calls")
    print(f"   input-side tokens {side / 1e6:.2f}M (new {total['new_input'] / 1e6:.2f}M, "
          f"cached {total['cache_read'] / 1e6:.2f}M), output {total['output'] / 1e3:.0f}K")
    if before is None or after is None:
        print("   (this provider has no account usage endpoint, so only tokens are comparable)")
        return dict(provider=provider, tokens=total, windows={})
    windows = {}
    for name in after:
        delta = after[name] - before.get(name, 0.0)
        windows[name] = dict(before=before.get(name), after=after[name], delta=round(delta, 2))
        per_run = delta / len(runs)
        per_m = delta / (side / 1e6) if side else 0.0
        note = "" if delta >= 1 else "   <- under 1 point: too small to read, raise --repeat"
        print(f"   {name:24s} {before.get(name, 0):5.1f}% -> {after[name]:5.1f}%  "
              f"(+{delta:.1f}; {per_run:.2f} per run; {per_m:.2f} per M input tokens){note}")
    return dict(provider=provider, tokens=total, windows=windows)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("-p", "--provider", action="append", required=True, help="provider from config.yaml (repeatable)")
    ap.add_argument("--repeat", type=int, default=5, help="runs per provider (default 5)")
    ap.add_argument("--task", help="task text, or @file to read it from a file")
    ap.add_argument("--cwd", default=os.getcwd(), help="repository the task reads (default: here)")
    ap.add_argument("--drift", default="drift", help="drift binary")
    ap.add_argument("--settle", type=int, default=20, help="seconds to wait before the final usage read")
    ap.add_argument("--timeout", type=int, default=900, help="seconds allowed per run")
    ap.add_argument("--json", help="also write the results to this file")
    ap.add_argument("--dry-run", action="store_true", help="read usage only; run no task")
    args = ap.parse_args()

    task = DEFAULT_TASK
    if args.task:
        task = open(args.task[1:]).read() if args.task.startswith("@") else args.task

    results = []
    for provider in args.provider:
        print(f"\n-- {provider}")
        if args.dry_run:
            print("   usage now:", run_usage(args.drift, provider))
            continue
        try:
            before, after, runs = measure(args.drift, provider, task, args.cwd,
                                          args.repeat, args.settle, args.timeout)
        except (RuntimeError, TimeoutError) as exc:
            print(f"   FAILED: {exc}")
            continue
        results.append(report(provider, before, after, runs))

    if args.json:
        with open(args.json, "w") as fh:
            json.dump(results, fh, indent=2)
    if len(results) > 1:
        print("\nOnly compare windows of the same length (a 5-hour window with a 5-hour window, "
              "weekly with weekly), and only when both runs had the account to themselves.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
