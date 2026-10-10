#!/bin/sh
# Builds the drift-confine integration test for Linux and runs it in containers.
#
#   scripts/docker-test.sh              # every environment below
#   scripts/docker-test.sh user         # one of them
#   scripts/docker-test.sh user 'fs:'   # one environment, only probes whose name contains that
#
# Environments (the kernel is whatever Docker's VM runs):
#   user     ordinary uid, Docker's default seccomp + AppArmor      (the common deployment)
#   root     root with Docker's default capability set               (a worker that runs as root)
#   rootcap  root with extra capabilities and no AppArmor/seccomp    (the most privileged worker)
#   nonet    ordinary uid, no network namespace                      (loopback only)
set -eu
cd "$(dirname "$0")/../../.."
TARGET="${TARGET:-aarch64-unknown-linux-musl}"
IMAGE="${IMAGE:-debian:bookworm-slim}"

ARTIFACTS=$(cargo zigbuild -p drift-confine --tests --target "$TARGET" --message-format=json 2>/dev/null |
  python3 -c '
import sys, json
for line in sys.stdin:
    try: m = json.loads(line)
    except ValueError: continue
    if m.get("reason") == "compiler-artifact" and m.get("executable"):
        print(m["target"]["name"], m["executable"])')
BIN=$(echo "$ARTIFACTS" | awk '$1 == "confine" {print $2}')
UNIT=$(echo "$ARTIFACTS" | awk '$1 == "drift_confine" {print $2}')
[ -n "$BIN" ] && [ -n "$UNIT" ] || { echo "could not build the test binaries" >&2; exit 1; }

want="${1:-all}"; [ $# -gt 0 ] && shift
FILTER="$*"
status=0
# `docker run` takes the container flags first and the command after the image, so build them apart.
go() {
  name=$1; flags=$2
  [ "$want" = all ] || [ "$want" = "$name" ] || return 0
  echo "=== $name"
  # shellcheck disable=SC2086
  out=$(docker run --rm $flags -v "$BIN:/t/confine:ro" -v "$UNIT:/t/unit:ro" "$IMAGE" \
    sh -c "/t/unit --quiet && /t/confine $FILTER" 2>&1) && rc=0 || rc=$?
  echo "$out" | tail -30
  [ "$rc" -eq 0 ] || status=1
}
go user    "--user 1000:1000"
go root    ""
go rootcap "--cap-add SYS_ADMIN --cap-add NET_ADMIN --cap-add SETPCAP --security-opt seccomp=unconfined --security-opt apparmor=unconfined"
go nonet   "--user 1000:1000 --network none"
exit $status
