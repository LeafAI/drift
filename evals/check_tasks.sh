#!/usr/bin/env bash
# Proves every task can tell success from failure: verify must reject the
# untouched starting state and accept the reference solution. Needs no model.
#   ./check_tasks.sh [task-id...]
set -uo pipefail
cd "$(dirname "$0")"
root="$PWD"; bad=0
[ $# -gt 0 ] || set -- $(ls tasks | sed 's/\.sh$//')
for id in "$@"; do
  task="$root/tasks/$id.sh"; result=ok
  for phase in untouched solved; do
    work="$(mktemp -d)"; scratch="$(mktemp -d)"; : > "$scratch/answer.txt"
    run() { (cd "$work" && "$root/task_runner.sh" "$task" "$1" "$scratch"); }
    if ! run setup > "$scratch/log" 2>&1; then result="SETUP FAILED: $(tail -2 "$scratch/log")"
    elif [ $phase = untouched ] && run verify > "$scratch/log" 2>&1; then result="verify ACCEPTS the untouched state"
    elif [ $phase = solved ] && ! { run solve && run verify; } > "$scratch/log" 2>&1; then
      result="verify REJECTS the reference solution: $(tail -4 "$scratch/log")"
    fi
    rm -rf "$work" "$scratch"
    [ "$result" = ok ] || break
  done
  echo "$id: $result"; [ "$result" = ok ] || bad=1
done
exit $bad
