"""Harbor agent adapter for benchmarking `drift` via `drift acp` (terminal-bench and friends).

Usage (from `evals/`):

    harbor run --agent-import-path harbor_drift_agent:DriftAgent --dataset terminal-bench@2.0 ...

The Linux binaries must exist first: `bin/drift-x86_64` / `bin/drift-aarch64`
(see `build_linux_drift.sh`). The runner script is uploaded alongside them.
"""

from __future__ import annotations

import os
import shlex
from pathlib import Path
from typing import override

from harbor.agents.installed.base import BaseInstalledAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

EVALS_DIR = Path(__file__).resolve().parent
ACP_RUNNER_SCRIPT = EVALS_DIR / "drift_acp_runner.py"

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
)


class DriftAgent(BaseInstalledAgent):
    """Runs the `drift` CLI agent inside Harbor task containers via ACP stdio."""

    @staticmethod
    def name() -> str:
        return "drift"

    def version(self) -> str:
        return "0.1.0"

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        arch = (await environment.exec_as_root("uname -m")).stdout.strip()
        suffix = "x86_64" if arch in ("x86_64", "amd64") else "aarch64"
        drift_bin = EVALS_DIR / "bin" / f"drift-{suffix}"
        if not drift_bin.exists():
            raise FileNotFoundError(
                f"Linux drift binary not found at {drift_bin}. Run evals/build_linux_drift.sh first."
            )
        await environment.upload_file(drift_bin, Path("/usr/local/bin/drift"))
        await environment.upload_file(ACP_RUNNER_SCRIPT, Path("/usr/local/bin/drift-acp-runner"))
        await environment.exec_as_root("mkdir -p /root/.drift")
        local_cfg = Path.home() / ".drift" / "config.yaml"
        if local_cfg.exists():
            await environment.upload_file(local_cfg, Path("/root/.drift/config.yaml"))
        proxy = os.environ.get("DRIFT_CONTAINER_PROXY")
        if proxy:
            await environment.exec_as_root(f"printf 'proxy = %s\\n' {shlex.quote(proxy)} > /root/.curlrc")
        await environment.exec_as_root("chmod +x /usr/local/bin/drift /usr/local/bin/drift-acp-runner")

    @override
    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        env = {k: v for k in _PASSTHROUGH_ENV_VARS if (v := os.environ.get(k))}
        cmd = (
            "python3 /usr/local/bin/drift-acp-runner --drift-bin /usr/local/bin/drift "
            "--events-out /installed-agent/drift-events.jsonl --metrics-out /installed-agent/drift-metrics.json "
            f"{shlex.quote(instruction)}"
        )
        result = await environment.exec_as_agent(cmd, env=env)
        context.metadata = {**(context.metadata or {}), "drift_exit_code": result.return_code}
