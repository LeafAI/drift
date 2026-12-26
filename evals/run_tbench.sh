#!/usr/bin/env bash
# Runs a fixed terminal-bench 2.0 subset through Harbor and prints a summary.
#   DRIFT_PROVIDER=sonnet56 ./run_tbench.sh [task...]
# The images are amd64 only. On Apple Silicon they run under emulation (roughly
# 10x slower CPU), hence tasks without heavy builds and TIMEOUT_MULTIPLIER; scores
# are for comparing drift revisions on one machine, not for the leaderboard.
set -euo pipefail
cd "$(dirname "$0")"
: "${DRIFT_PROVIDER:?set DRIFT_PROVIDER}"
[ $# -gt 0 ] || set -- fix-git regex-log log-summary-date-ranges multi-source-data-merger \
  openssl-selfsigned-cert cobol-modernization vulnerable-secret git-leak-recovery
mult="${TIMEOUT_MULTIPLIER:-3}"
include=(); for t in "$@"; do include+=(-i "$t"); done
# Stop the turn ourselves shortly before Harbor would (tasks here allow 900 s).
export DRIFT_TURN_TIMEOUT="${DRIFT_TURN_TIMEOUT:-$((900 * mult - 60))}" PYTHONPATH="$PWD"
py=(.venv/bin/python)
[ "$(uname -s)" = Darwin ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] && py=(arch -arm64 .venv/bin/python)
# Verifiers download uv from GitHub. Where that is slow from containers, name a
# proxy they can reach, e.g. DRIFT_CONTAINER_PROXY=http://host.docker.internal:1080
proxy=()
if [ -n "${DRIFT_CONTAINER_PROXY:-}" ]; then
  # https only: apt uses plain http, which some proxies answer with 502.
  for v in https_proxy HTTPS_PROXY; do proxy+=(--ve "$v=$DRIFT_CONTAINER_PROXY"); done
fi
job="tbench-$(cat bin/drift-x86_64.rev)-$(date +%Y%m%d-%H%M%S)"
"${py[@]}" .venv/bin/harbor run -y -q -a harbor_drift_agent:DriftAgent -d terminal-bench@2.0 \
  "${include[@]}" ${proxy[@]+"${proxy[@]}"} -n "${CONCURRENCY:-1}" --timeout-multiplier "$mult" --jobs-dir jobs --job-name "$job"
"${py[@]}" summarize_tbench.py "jobs/$job"
