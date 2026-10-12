#!/bin/sh
# Runs tests/worker_e2e.rs against a genuinely confined `drift worker` inside a Linux container.
#
#   crates/drift/scripts/worker-docker-test.sh            # ordinary uid, Docker's default profile
#   crates/drift/scripts/worker-docker-test.sh root       # root with Docker's default capabilities
#
# Two Linux binaries are built for the container's architecture: the `drift` worker, and the test
# harness that plays the supervisor. The harness spawns the worker with --confinement strict.
set -eu
cd "$(dirname "$0")/../../.."
TARGET="${TARGET:-aarch64-unknown-linux-musl}"
IMAGE="${IMAGE:-debian:bookworm-slim}"
who="${1:-user}"; [ $# -gt 0 ] && shift

ART=$(cargo zigbuild -p drift --no-default-features --features multiuser --tests --bins \
  --target "$TARGET" --message-format=json 2>/dev/null |
  python3 -c '
import sys, json
for line in sys.stdin:
    try: m = json.loads(line)
    except ValueError: continue
    if m.get("reason") == "compiler-artifact" and m.get("executable"):
        print(m["target"]["name"], m["target"]["kind"][0], m["profile"]["test"], m["executable"])')
# `drift bin True` is the binary's own unit-test build; the real executable is the one with False.
WORKER=$(echo "$ART" | awk '$1 == "drift" && $2 == "bin" && $3 == "False" {print $4}')
HARNESS=$(echo "$ART" | awk '$1 == "worker_e2e" {print $4}')
[ -n "$WORKER" ] && [ -n "$HARNESS" ] || { echo "could not build the binaries" >&2; exit 1; }

case "$who" in
  user) flags="--user 1000:1000" ;;
  root) flags="" ;;
  *) echo "unknown environment $who" >&2; exit 1 ;;
esac
# shellcheck disable=SC2086
docker run --rm $flags \
  -v "$WORKER:/t/drift:ro" -v "$HARNESS:/t/worker_e2e:ro" \
  -e DRIFT_E2E_WORKER_BIN=/t/drift -e DRIFT_E2E_CONFINEMENT=strict \
  -e TMPDIR=/tmp "$IMAGE" /t/worker_e2e --test-threads=1 "$@"
