#!/bin/sh
# Runs drift_isolation_probe.py under each container profile and prints a compact comparison.
# Usage: sh docs/probes/isolation_probe_matrix.sh [image]    (image needs python3; add iproute2 util-linux for the veth check)
IMG=${1:-drift-probe-tools:local}
D="$(cd "$(dirname "$0")" && pwd)"
CAPS="--cap-add SYS_ADMIN --cap-add NET_ADMIN --cap-add SETUID --cap-add SETGID --cap-add KILL --cap-add CHOWN --cap-add SYS_CHROOT --cap-add SETPCAP --cap-add FOWNER"
FAILS=0
run() { # expected-level, label, docker flags...
  want=$1; label=$2; shift 2
  printf '\n=== %s ===\n' "$label"
  docker run --rm "$@" -v "$D:/probe:ro" "$IMG" python3 /probe/drift_isolation_probe.py --json 2>&1 | python3 "$D/isolation_probe_summary.py" "$want" || FAILS=$((FAILS+1))
}
run 1 "1. docker default (root, default seccomp + AppArmor)"
run 1 "2. hardened non-root (uid 1000, cap-drop ALL, no-new-privs, read-only)" --user 1000:1000 --cap-drop ALL --security-opt no-new-privileges --read-only --tmpfs /tmp:rw,mode=1777
run 1 "3. caps, default AppArmor (SYS_ADMIN & co, root)" --cap-drop ALL $CAPS
run 3 "4. caps + apparmor=unconfined" --cap-drop ALL $CAPS --security-opt apparmor=unconfined
run 3 "5. caps + apparmor=unconfined + seccomp=unconfined" --cap-drop ALL $CAPS --security-opt apparmor=unconfined --security-opt seccomp=unconfined
run 3 "6. --privileged" --privileged
run 1 "7. non-root, zero caps, seccomp+apparmor unconfined (userns route; stays 1 while kernel.apparmor_restrict_unprivileged_userns=1)" --user 1000:1000 --cap-drop ALL --security-opt no-new-privileges --security-opt seccomp=unconfined --security-opt apparmor=unconfined

printf "\n%s mismatch(es) against the measured expectations\n" "$FAILS"
[ "$FAILS" = 0 ]
