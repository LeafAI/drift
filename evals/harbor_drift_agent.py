"""Harbor agent adapter for benchmarking `drift` via `drift acp` (terminal-bench and friends).

Run from `evals/` (see README.md). Needs `bin/drift-<arch>` from
`build_linux_drift.sh` and `bin/python-<arch>/` from `fetch_linux_python.sh`:
task images do not all ship Python, and installing it per task is slow and
would change the environment being tested.
"""

from __future__ import annotations

import json
import os
import shlex
from pathlib import Path
from typing import override

from harbor.agents.installed.base import BaseInstalledAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

from eval_config import minimal_config

EVALS_DIR = Path(__file__).resolve().parent
ACP_RUNNER_SCRIPT = EVALS_DIR / "drift_acp_runner.py"

REMOTE_ROOT = "/installed-agent"
REMOTE_HOME = f"{REMOTE_ROOT}/home"
REMOTE_LOGS = "/logs/agent"
METRICS_FILE = "drift-metrics.json"

_PASSTHROUGH_ENV_VARS = ("DRIFT_PROVIDER", "DRIFT_MODEL", "DRIFT_AGENT", "DRIFT_TURN_TIMEOUT")


class DriftAgent(BaseInstalledAgent):
    """Runs the `drift` CLI agent inside Harbor task containers via ACP stdio."""

    @staticmethod
    @override
    def name() -> str:
        return "drift"

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        arch = (await self.exec_as_root(environment, "uname -m")).stdout.strip()
        suffix = {"amd64": "x86_64", "arm64": "aarch64"}.get(arch, arch)
        drift_bin = EVALS_DIR / "bin" / f"drift-{suffix}"
        python_dir = EVALS_DIR / "bin" / f"python-{suffix}"
        for path, script in ((drift_bin, "build_linux_drift.sh"), (python_dir, "fetch_linux_python.sh")):
            if not path.exists():
                raise FileNotFoundError(f"{path} not found. Run evals/{script} first.")
        await environment.upload_file(drift_bin, f"{REMOTE_ROOT}/drift")
        await environment.upload_file(ACP_RUNNER_SCRIPT, f"{REMOTE_ROOT}/drift_acp_runner.py")
        await environment.upload_dir(python_dir, f"{REMOTE_ROOT}/python")
        await self.exec_as_root(environment, f"chmod +x {REMOTE_ROOT}/drift {REMOTE_ROOT}/python/bin/python3*")

    @override
    async def configure(self, environment: BaseEnvironment) -> None:
        await self.exec_as_root(environment, f"mkdir -p {REMOTE_HOME}/.drift && chmod -R 777 {REMOTE_HOME}")
        await self._upload_config_text(
            environment,
            content=minimal_config(keep_profiles=False),
            remote_path=f"{REMOTE_HOME}/.drift/config.yaml",
            filename="config.yaml",
        )

    @override
    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        env = {k: v for k in _PASSTHROUGH_ENV_VARS if (v := os.environ.get(k))}
        cmd = (
            f"{REMOTE_ROOT}/python/bin/python3 {REMOTE_ROOT}/drift_acp_runner.py "
            f"--drift-bin {REMOTE_ROOT}/drift --agent-home {REMOTE_HOME} "
            f"--events-out {REMOTE_LOGS}/drift-events.jsonl --metrics-out {REMOTE_LOGS}/{METRICS_FILE} "
            f"{shlex.quote(self.render_instruction(instruction))} "
            f"2> >(tee {REMOTE_LOGS}/drift-stderr.log >&2)"
        )
        try:
            await self.exec_as_agent(environment, f"bash -c {shlex.quote(cmd)}", env=env)
        finally:
            # The verifier and any uploaded artifacts must not see the credential.
            await self.exec_as_root(environment, f"rm -f {REMOTE_HOME}/.drift/config.yaml")

    @override
    def populate_context_post_run(self, context: AgentContext) -> None:
        path = self.logs_dir / METRICS_FILE
        if not path.exists():
            return
        m = json.loads(path.read_text(encoding="utf-8"))
        context.n_input_tokens = m["input_tokens"] + m["cache_read_tokens"] + m["cache_new_tokens"]
        context.n_cache_tokens = m["cache_read_tokens"]
        context.n_output_tokens = m["output_tokens"]
        context.metadata = {**(context.metadata or {}), "drift_metrics": m}
