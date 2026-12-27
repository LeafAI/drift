#!/usr/bin/env bash
# Dependency-isolation guard: the default `drift` build and `drift-core` must stay
# free of the optional web / auth / Zulip / headless-browser / vault stacks.
#
# Usage: scripts/check-lean-default.sh [max_default_crates]
#   max_default_crates  optional ceiling on unique crates in the default build
#                       (default 360; raise it deliberately, in the PR that needs it).
set -euo pipefail

MAX_CRATES="${1:-360}"
# Crates that must only enter a build through an opt-in feature.
FORBIDDEN='^(turso|turso_[a-z_]+|argon2|headless_chrome|rpassword|drift-web|drift-web-auth|drift-zulip|drift-link|drift-confine|drift-mac|drift-vault|x-wing|ml-kem)$'

crates() { cargo tree -e normal --prefix none "$@" | awk '{print $1}' | sort -u; }

fail=0
check() {
  local label="$1"; shift
  local hits
  hits="$(crates "$@" | grep -E "$FORBIDDEN" || true)"
  if [ -n "$hits" ]; then
    echo "FAIL: $label pulls in opt-in crates:" >&2
    echo "$hits" | sed 's/^/  /' >&2
    fail=1
  else
    echo "ok:   $label has no opt-in crates"
  fi
}

check "drift-core" -p drift-core
check "drift (default features)" -p drift
check "drift (--no-default-features)" -p drift --no-default-features

count="$(crates -p drift | wc -l | tr -d ' ')"
echo "info: default drift build has $count unique crates (ceiling $MAX_CRATES)"
if [ "$count" -gt "$MAX_CRATES" ]; then
  echo "FAIL: default build exceeds the $MAX_CRATES crate ceiling" >&2
  fail=1
fi
exit "$fail"
