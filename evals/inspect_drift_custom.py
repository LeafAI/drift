"""Local Inspect AI suite for `drift` (no Docker). One task per file in `tasks/`.

See README.md for how to run it and `task_runner.sh` for the task file format.
"""

from __future__ import annotations

import asyncio
import shutil
import subprocess
import tempfile
from pathlib import Path

from inspect_ai import Task, task
from inspect_ai.dataset import Sample
from inspect_ai.scorer import Score, Target, accuracy, scorer, stderr
from inspect_ai.solver import Generate, Solver, TaskState, solver
from inspect_ai.util import sandbox

from inspect_drift_solver import drift_solver

EVALS_DIR = Path(__file__).resolve().parent
RUNNER = EVALS_DIR / "task_runner.sh"


def _phase(state: TaskState, phase: str) -> list[str]:
    return [str(RUNNER), state.metadata["task_file"], phase, state.metadata["scratch"]]


@solver
def setup_workspace() -> Solver:
    async def solve(state: TaskState, generate: Generate) -> TaskState:
        state.metadata["scratch"] = tempfile.mkdtemp(prefix="drift-eval-scratch-")
        result = await sandbox().exec(_phase(state, "setup"), timeout=120)
        if result.returncode != 0:
            raise RuntimeError(f"setup failed: {result.stderr[-2000:]}")
        return state

    return solve


@scorer(metrics=[accuracy(), stderr()])
def verify_task():
    """Runs the task's `verify`. A turn that never completed is reported as an
    error, not a wrong answer: a provider outage says nothing about the agent."""

    async def score(state: TaskState, target: Target) -> Score:
        scratch = Path(state.metadata["scratch"])
        metrics = state.metadata.get("drift_metrics") or {}
        try:
            (scratch / "answer.txt").write_text(state.output.completion, encoding="utf-8")
            result = await sandbox().exec(_phase(state, "verify"), timeout=300)
        finally:
            await asyncio.to_thread(shutil.rmtree, scratch, True)
        return Score(
            value=1.0 if result.returncode == 0 else 0.0,
            explanation=(result.stdout + result.stderr).strip()[-2000:],
            metadata={"drift_metrics": metrics, "turn_completed": bool(metrics.get("ok"))},
        )

    return score


def _load(path: Path) -> Sample:
    prompt = subprocess.run([str(RUNNER), str(path), "prompt"], check=True, capture_output=True, text=True).stdout
    return Sample(id=path.stem, input=prompt, metadata={"task_file": str(path)})


@task
def drift_custom_suite() -> Task:
    return Task(
        dataset=[_load(p) for p in sorted((EVALS_DIR / "tasks").glob("*.sh"))],
        solver=[setup_workspace(), drift_solver()],
        scorer=verify_task(),
        sandbox="local",
    )
