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
The agent runs with a throwaway `HOME` holding a generated config with only that
provider and its credential (`eval_config.py`), so personal memories, sessions and
skills cannot influence a score and other credentials are never exposed to it. Point
`DRIFT_EVAL_CONFIG` at a different config file to use one written for evals.

Set `DRIFT_BIN` to a binary built from a clean checkout when recording a baseline;
`target/debug/drift` contains whatever is uncommitted in the working tree.

## Local suite (no Docker)

```sh
./check_tasks.sh        # no model needed: proves each verifier can fail and can pass
DRIFT_PROVIDER=sonnet56 .venv/bin/inspect eval inspect_drift_custom.py@drift_custom_suite \
    --model none/none --sandbox local --log-dir logs/custom --max-samples 3
.venv/bin/python summarize.py "$(ls -t logs/custom/*.eval | head -1)"
```

Needs `python3`, `node`, `cargo`, `git` and `perl`. On Apple Silicon with an x86_64
shell, prefix commands with `arch -arm64`. The `local` sandbox is not isolation: the
agent runs commands as you, with permissions auto-approved.

A task is one file in `tasks/` defining `PROMPT`, `setup`, `solve` (a reference
solution) and `verify`; `task_runner.sh` documents the format. Run `check_tasks.sh`
after adding one. A turn that did not complete is shown as `ERR`, not `FAIL`.

## terminal-bench (Harbor, Docker)

```sh
./build_linux_drift.sh  # needs zig, cargo-zigbuild and the musl targets
./fetch_linux_python.sh # needs uv; Python for the ACP runner inside the containers
DRIFT_PROVIDER=sonnet56 ./run_tbench.sh [task...]
```

If the Docker VM cannot reach the registry quickly, load the images through a host proxy
first with `pull_images.sh`.

If GitHub is slow from inside containers, set `DRIFT_CONTAINER_PROXY` to a proxy they can
reach; it is given to the verifiers only.

`run_tbench.sh` defaults to eight tasks without heavy builds. The images are amd64
only, so on Apple Silicon they run under slow emulation with raised time limits: use
the results to compare drift revisions on one machine, not as leaderboard scores.
`summarize_tbench.py` separates wrong answers from timeouts, provider errors and
harness trouble.
