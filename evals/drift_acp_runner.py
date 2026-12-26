"""Headless ACP stdio driver for running a single prompt against `drift acp`.

Speaks the ACP JSON-RPC protocol over the child's stdin/stdout, auto-approves
every permission request, prints the agent's final text reply to stdout, and
writes a JSON metrics summary (token usage, tool calls, generations) to stderr
or to `--metrics-out`. Exit code is 0 when the turn completed, 1 otherwise.
"""

from __future__ import annotations

import argparse
import json
import os
import queue
import signal
import subprocess
import sys
import threading
import time
from typing import Any


# The x86_64 build was seen to die with SIGSEGV in about 3% of launches under
# qemu user emulation (Docker on Apple Silicon), but in none of 400,000 launches
# on native x86_64, so this only works around the emulated environment.
MAX_STARTUP_RESTARTS = 3


def send_rpc(proc: subprocess.Popen, msg_id: int, method: str, params: dict[str, Any]) -> None:
    assert proc.stdin is not None
    proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": msg_id, "method": method, "params": params}) + "\n")
    proc.stdin.flush()


def send_response(proc: subprocess.Popen, msg_id: Any, result: dict[str, Any]) -> None:
    assert proc.stdin is not None
    proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": msg_id, "result": result}) + "\n")
    proc.stdin.flush()


# Sent as the comment on an `ask_user` answer: nobody is there to choose, and the
# first option must not pass for the user's decision.
UNATTENDED = "No user is available. This selection is automatic and is not a decision or permission from the user. Rely only on the original request."


def is_question(params: dict[str, Any]) -> bool:
    return ((params.get("toolCall") or {}).get("_meta") or {}).get("toolName") == "ask_user"


def pick_allow_option(params: dict[str, Any]) -> str | None:
    """Pick the broadest allow option offered by `session/request_permission`."""
    options = params.get("options") or []
    for kind in ("allow_always", "allow_once"):
        for opt in options:
            if opt.get("kind") == kind:
                return str(opt.get("optionId"))
    return str(options[0]["optionId"]) if options else None


class Metrics:
    def __init__(self) -> None:
        self.generations = 0
        self.input_tokens = 0
        self.output_tokens = 0
        self.cache_read_tokens = 0
        self.cache_new_tokens = 0
        self.tool_calls = 0
        self.tool_calls_by_name: dict[str, int] = {}
        self.tool_failures = 0
        self.tool_errors: list[str] = []
        self.permission_requests = 0
        self.startup_restarts = 0
        self.questions = 0
        self.started = time.monotonic()
        self.ok = False
        self.error: str | None = None

    def as_dict(self) -> dict[str, Any]:
        return {
            "ok": self.ok,
            "error": self.error,
            "elapsed_seconds": round(time.monotonic() - self.started, 2),
            "generations": self.generations,
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "cache_read_tokens": self.cache_read_tokens,
            "cache_new_tokens": self.cache_new_tokens,
            "tool_calls": self.tool_calls,
            "tool_failures": self.tool_failures,
            "tool_errors": self.tool_errors,
            "tool_calls_by_name": dict(sorted(self.tool_calls_by_name.items())),
            "permission_requests": self.permission_requests,
            "startup_restarts": self.startup_restarts,
            "questions": self.questions,
        }

    def record_update(self, update: dict[str, Any]) -> None:
        kind = update.get("sessionUpdate")
        if kind == "usage_update":
            meta = update.get("_meta") or {}
            self.generations += 1
            self.input_tokens += int(meta.get("input") or 0)
            self.output_tokens += int(meta.get("output") or 0)
            self.cache_read_tokens += int(meta.get("cacheRead") or 0)
            self.cache_new_tokens += int(meta.get("cacheNew") or 0)
        elif kind == "tool_call":
            self.tool_calls += 1
            name = str(update.get("title") or update.get("kind") or "?").split(" ")[0]
            self.tool_calls_by_name[name] = self.tool_calls_by_name.get(name, 0) + 1
        elif kind == "tool_call_update" and update.get("status") == "failed":
            self.tool_failures += 1
            self.tool_errors.append(json.dumps(update.get("rawOutput"), ensure_ascii=False)[:300])


def build_argv(args: argparse.Namespace) -> list[str]:
    argv = [args.drift_bin, "acp"]
    if args.provider:
        argv += ["--provider", args.provider]
    if args.model:
        argv += ["--model", args.model]
    if args.agent:
        argv += ["--agent", args.agent]
    if args.base_url:
        argv += ["--base-url", args.base_url]
    if args.api_key:
        argv += ["--api-key", args.api_key]
    if args.no_session_persistence:
        argv.append("--no-session-persistence")
    return argv


def main() -> int:
    parser = argparse.ArgumentParser(description="Run a single prompt via drift acp")
    parser.add_argument("prompt", help="Task prompt text")
    parser.add_argument("--drift-bin", default="drift", help="Path to drift binary")
    parser.add_argument("--cwd", default=os.getcwd(), help="Working directory for the session")
    parser.add_argument("--provider", default=os.environ.get("DRIFT_PROVIDER"), help="Provider override")
    parser.add_argument("--model", default=os.environ.get("DRIFT_MODEL"), help="Model override")
    parser.add_argument("--agent", default=os.environ.get("DRIFT_AGENT"), help="Agent override")
    parser.add_argument("--base-url", default=os.environ.get("DRIFT_BASE_URL"), help="Base URL override")
    parser.add_argument("--api-key", default=os.environ.get("DRIFT_API_KEY"), help="API key override")
    parser.add_argument("--events-out", default=None, help="Optional path to save raw ACP JSONL events")
    parser.add_argument("--metrics-out", default=None, help="Optional path to save the JSON metrics summary")
    parser.add_argument("--timeout", type=float, default=float(os.environ.get("DRIFT_TURN_TIMEOUT", "900")))
    parser.add_argument("--agent-home", default=None, help="HOME for drift itself (its config lives in <home>/.drift)")
    parser.add_argument("--no-session-persistence", action="store_true", default=True)
    args = parser.parse_args()

    for restarts in range(MAX_STARTUP_RESTARTS + 1):
        metrics, final, crashed_at_startup = run_turn(args)
        metrics.startup_restarts = restarts
        if not crashed_at_startup:
            break
    return report(args, metrics, final)


def run_turn(args: argparse.Namespace) -> tuple[Metrics, str, bool]:
    """Runs the prompt once. The last value says drift was killed by a signal
    before a session existed, so nothing had been attempted yet."""
    metrics = Metrics()
    proc = subprocess.Popen(
        build_argv(args),
        cwd=args.cwd,
        env={**os.environ, "HOME": args.agent_home} if args.agent_home else None,
        start_new_session=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=sys.stderr,
        text=True,
        encoding="utf-8",
        bufsize=1,
    )
    assert proc.stdout is not None
    events = open(args.events_out, "w", encoding="utf-8") if args.events_out else None
    deadline = time.monotonic() + args.timeout

    # A blocking readline() cannot be interrupted by a deadline, so a hung agent
    # would never time out. A reader thread feeds a queue that can.
    incoming: queue.Queue[str | None] = queue.Queue()

    def pump() -> None:
        for line in proc.stdout:
            incoming.put(line)
        incoming.put(None)

    threading.Thread(target=pump, daemon=True).start()

    def read_msg() -> dict[str, Any]:
        while True:
            try:
                line = incoming.get(timeout=max(0.0, deadline - time.monotonic()))
            except queue.Empty:
                raise RuntimeError(f"turn timed out after {args.timeout}s") from None
            if line is None:
                # stdout closes slightly before the process can be reaped.
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
                raise RuntimeError(f"drift acp exited unexpectedly (code={proc.poll()})")
            line = line.strip()
            if not line:
                continue
            if events:
                events.write(line + "\n")
                events.flush()
            try:
                return json.loads(line)
            except json.JSONDecodeError:
                sys.stderr.write(line + "\n")
                sys.stderr.flush()

    def call(msg_id: int, method: str, params: dict[str, Any]) -> dict[str, Any]:
        send_rpc(proc, msg_id, method, params)
        while True:
            msg = read_msg()
            if msg.get("id") == msg_id and "method" not in msg:
                if "error" in msg:
                    raise RuntimeError(f"{method} failed: {msg['error']}")
                return msg.get("result") or {}
            handle_notification(msg)

    def handle_notification(msg: dict[str, Any]) -> None:
        method = msg.get("method")
        if method == "session/request_permission":
            metrics.permission_requests += 1
            params = msg.get("params") or {}
            option = pick_allow_option(params)
            answer: dict[str, Any] = {"outcome": {"outcome": "selected", "optionId": option}}
            if is_question(params):
                metrics.questions += 1
                answer["_meta"] = {"prompt": UNATTENDED}
            send_response(proc, msg.get("id"), answer)
        elif method == "session/update":
            update = (msg.get("params") or {}).get("update") or {}
            metrics.record_update(update)
            if update.get("sessionUpdate") == "agent_message_chunk":
                content = update.get("content") or {}
                if content.get("type") == "text":
                    chunks.append(str(content.get("text") or ""))
        elif "id" in msg and method:
            # Any other client-bound request: answer with an empty result so the agent is never blocked.
            send_response(proc, msg["id"], {})

    chunks: list[str] = []
    session_id = None
    exit_code = None
    try:
        call(1, "initialize", {"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": False, "writeTextFile": False}}})
        session = call(2, "session/new", {"cwd": args.cwd, "mcpServers": []})
        session_id = session.get("sessionId")
        if not session_id:
            raise RuntimeError("session/new returned empty sessionId")
        call(3, "session/prompt", {"sessionId": session_id, "prompt": [{"type": "text", "text": args.prompt}]})
        metrics.ok = True
    except Exception as exc:  # noqa: BLE001 - report every failure uniformly
        metrics.error = str(exc)
        exit_code = proc.poll()
        if session_id and proc.poll() is None:
            # Commands run in process groups of their own, so killing drift would
            # leave them behind (holding a package lock, say) while the verifier
            # runs. Cancelling the turn makes drift stop them itself.
            try:
                cancel = {"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session_id}}
                proc.stdin.write(json.dumps(cancel) + "\n")
                proc.stdin.flush()
                time.sleep(3)
            except OSError:
                pass
    finally:
        if events:
            events.close()
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.terminate()
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pass
        # Commands the agent left running would hold our output pipes open.
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    crashed_at_startup = session_id is None and exit_code is not None and exit_code < 0
    return metrics, "".join(chunks).strip(), crashed_at_startup


def report(args: argparse.Namespace, metrics: Metrics, final: str) -> int:
    if final:
        print(final)
    summary = metrics.as_dict()
    if args.metrics_out:
        with open(args.metrics_out, "w", encoding="utf-8") as fh:
            json.dump(summary, fh, indent=2)
    sys.stderr.write("DRIFT_METRICS " + json.dumps(summary) + "\n")
    if metrics.error:
        sys.stderr.write(f"error: {metrics.error}\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
