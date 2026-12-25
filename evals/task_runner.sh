#!/usr/bin/env bash
# Runs one phase of a task file in the current directory.
#   task_runner.sh <task.sh> prompt|setup|solve|verify <scratch-dir>
# A task file defines PROMPT and the functions setup, solve (a reference
# solution) and verify. SCRATCH holds copies verify compares against, kept out of
# the agent's working directory; ANSWER_FILE is the agent's final reply.
set -euo pipefail
task="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
FIXTURES="$(cd "$(dirname "$0")" && pwd)/fixtures"
export SCRATCH="${3:-}" ANSWER_FILE="${3:-}/answer.txt" PYTHONDONTWRITEBYTECODE=1
source "$task"
case "$2" in
  prompt) printf '%s' "$PROMPT" ;;
  setup | solve) "$2" ;;
  # Called plainly, never in a condition: bash ignores `set -e` there, which
  # would turn every check but the last into a no-op.
  verify) set -x; verify ;;
esac
