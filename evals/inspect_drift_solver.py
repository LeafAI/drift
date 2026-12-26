"""Inspect AI custom @solver that runs `drift acp` inside an Inspect sandbox (local or Docker)."""

from __future__ import annotations

import json
import os
import shlex
import shutil
import tempfile
from pathlib import Path

from inspect_ai.model import ChatMessageAssistant, ModelOutput
from inspect_ai.solver import Generate, Solver, TaskState, solver
from inspect_ai.util import sandbox

from eval_config import minimal_config, write_private

EVALS_DIR = Path(__file__).resolve().parent
DRIFT_LINUX_BIN = EVALS_DIR / "bin" / "drift"
ACP_RUNNER_SCRIPT = EVALS_DIR / "drift_acp_runner.py"

# Environment forwarded verbatim into the sandboxed `drift acp` process.
_PASSTHROUGH_ENV_VARS = (
    "DRIFT_PROVIDER",
    "DRIFT_MODEL",
    "DRIFT_AGENT",
    "DRIFT_BASE_URL",
    "DRIFT_API_KEY",
    "DRIFT_TURN_TIMEOUT",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "http_proxy",
    "https_proxy",
)


def _isolated_home() -> Path:
    """A throwaway HOME holding only the config of the provider under test, so the
    agent never sees personal memories, sessions, skills or other credentials."""
    home = Path(tempfile.mkdtemp(prefix="drift-eval-home-"))
    write_private(home / ".drift" / "config.yaml", minimal_config())
    return home


def _local_drift_bin(explicit: str | None) -> str:
    if explicit:
        return explicit
    env = os.environ.get("DRIFT_BIN")
    if env:
        return env
    for candidate in (EVALS_DIR.parent / "target" / "release" / "drift", EVALS_DIR.parent / "target" / "debug" / "drift"):
        if candidate.exists():
            return str(candidate)
    return "drift"


@solver
def drift_solver(timeout_seconds: int = 900, local_drift_bin: str | None = None) -> Solver:
    """Run `drift acp` inside the Inspect sandbox (supports both `local` and `docker` sandboxes)."""

    async def solve(state: TaskState, generate: Generate) -> TaskState:
        sb = sandbox()
        uname = (await sb.exec(["uname"])).stdout.strip()
        if uname == "Darwin":
            drift_bin = _local_drift_bin(local_drift_bin)
            runner = str(ACP_RUNNER_SCRIPT)
            home = _isolated_home()
        else:
            if not DRIFT_LINUX_BIN.exists():
                raise FileNotFoundError(
                    f"Linux drift binary not found at {DRIFT_LINUX_BIN}. Run evals/build_linux_drift.sh first."
                )
            await sb.write_file("/tmp/drift", DRIFT_LINUX_BIN.read_bytes())
            await sb.exec(["chmod", "+x", "/tmp/drift"])
            await sb.write_file("/tmp/drift_acp_runner.py", ACP_RUNNER_SCRIPT.read_text(encoding="utf-8"))
            drift_bin = "/tmp/drift"
            runner = "/tmp/drift_acp_runner.py"
            home = Path("/tmp/drift-bench-home")
            await sb.exec(["mkdir", "-p", str(home / ".drift")])
            await sb.write_file(str(home / ".drift" / "config.yaml"), minimal_config(keep_profiles=False))

        env = {k: v for k in _PASSTHROUGH_ENV_VARS if (v := os.environ.get(k))}
        env["HOME"] = str(home)
        if uname == "Darwin":
            # rustup finds its toolchains through HOME, which is a throwaway here.
            env["RUSTUP_HOME"] = os.environ.get("RUSTUP_HOME") or str(Path.home() / ".rustup")
        metrics_path = str(home / "drift-metrics.json")
        cmd = (
            f"python3 {shlex.quote(runner)} --drift-bin {shlex.quote(drift_bin)} "
            f"--metrics-out {shlex.quote(metrics_path)} --timeout {timeout_seconds} {shlex.quote(state.input_text)}"
        )
        try:
            result = await sb.exec(["bash", "-lc", cmd], env=env, timeout=timeout_seconds + 60)
            metrics: dict = {}
            try:
                raw = (await sb.read_file(metrics_path)).strip()
                metrics = json.loads(raw) if raw else {}
            except Exception:  # noqa: BLE001 - metrics are best-effort
                metrics = {}
        finally:
            # The throwaway HOME holds a credential: never leave it behind.
            if uname == "Darwin":
                shutil.rmtree(home, ignore_errors=True)
        state.metadata["drift_metrics"] = metrics
        state.metadata["drift_exit_code"] = result.returncode
        state.metadata["drift_stderr_tail"] = result.stderr[-4000:]

        completion = result.stdout.strip()
        if result.returncode != 0:
            completion = completion or f"[drift exit {result.returncode}] {result.stderr[-2000:]}"
        state.messages.append(ChatMessageAssistant(content=completion))
        state.output = ModelOutput.from_content(model="drift", content=completion)
        state.completed = True
        return state

    return solve
