# drift evals

Reproducible capability and efficiency measurements for `drift` as a coding agent.
Every run reports accuracy **and** cost (model calls, tool calls, tokens, wall time)
so a change can be judged on both.

## Setup

```sh
cd evals
python3 -m venv .venv && .venv/bin/pip install -r requirements.txt
cargo build -p drift              # the local suite uses target/debug/drift by default
```

Pick the provider under test with `DRIFT_PROVIDER=<name from ~/.drift/config.yaml>`.
The agent runs with a throwaway `HOME` that contains only `config.yaml`, so personal
memories, sessions, skills and plugins never influence a score. Point
`DRIFT_EVAL_CONFIG` at a different config file to use one written for evals.

## Local suite (no Docker)

```sh
DRIFT_PROVIDER=sonnet56 .venv/bin/inspect eval inspect_drift_custom.py@drift_custom_suite \
    --model none/none --sandbox local --log-dir logs/custom --max-samples 3
.venv/bin/python summarize.py "$(ls -t logs/custom/*.eval | head -1)"
```

Tasks live in `inspect_drift_custom.py`; repository fixtures in `fixtures/`. Each task
has a `verify_cmd` whose exit status is the score. Add tasks that reflect real work:
fix a failing test, extend a feature with tests, a no-edit explanation, multi-language.

On Apple Silicon with an x86_64 venv, prefix commands with `arch -arm64`.

## terminal-bench (Harbor, Docker)

```sh
./build_linux_drift.sh
DRIFT_PROVIDER=sonnet56 .venv/bin/harbor run \
    --agent-import-path harbor_drift_agent:DriftAgent --dataset terminal-bench@2.0 -n 5
```

## Files

- `drift_acp_runner.py` -- headless ACP client: one prompt in, final reply out, auto-approves
  permissions, emits `DRIFT_METRICS {...}` (tokens, generations, tool calls) on stderr.
- `inspect_drift_solver.py` -- Inspect `@solver` wrapping the runner (local or docker sandbox).
- `inspect_drift_custom.py` -- the local task suite.
- `harbor_drift_agent.py` -- Harbor `BaseInstalledAgent` adapter for terminal-bench.
- `summarize.py` -- per-sample table of pass/fail plus efficiency metrics from `.eval` logs.
