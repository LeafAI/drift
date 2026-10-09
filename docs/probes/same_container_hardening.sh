#!/bin/sh
# Probe: which extra isolation tools work INSIDE an ordinary (unprivileged) container?
# Same invocation as same_container_users.sh, plus: apt-get install -y -qq bubblewrap util-linux
useradd -m -s /bin/sh alice 2>/dev/null
echo "### setuid binaries (alice could try to abuse these)"; find / -xdev -perm -4000 -type f 2>/dev/null | tr '\n' ' '; echo
echo "### user / network / pid / mount namespaces as an unprivileged user"
for flag in "-U" "-Un" "-Up --fork" "-Um"; do printf "%-26s " "unshare $flag:"; su alice -c "unshare $flag true 2>&1 | head -1; echo rc=\$?" | tr '\n' ' '; echo; done
printf "%-26s " "bwrap (user+pid+net):"; su alice -c "bwrap --unshare-all --ro-bind / / --dev /dev --proc /proc true 2>&1 | head -1; echo rc=\$?" | tr '\n' ' '; echo
echo "### cgroups: can the container create per-user limits?"
echo "controllers: $(cat /sys/fs/cgroup/cgroup.controllers 2>&1)"
mkdir /sys/fs/cgroup/probe 2>&1 | head -1; echo "mkdir cgroup rc=$?"
mount | grep ' /sys/fs/cgroup ' | cut -c1-90
echo "### per-user process / file limits via ulimit (works without privileges)"
su alice -c 'ulimit -u 50; i=0; while [ $i -lt 200 ]; do sleep 5 & i=$((i+1)); done 2>&1 | tail -1; ps -u alice -o pid= | wc -l' 2>&1 | tail -2
pkill -u alice sleep 2>/dev/null
echo "### landlock available?"; cat /sys/kernel/security/lsm 2>/dev/null; echo
python3 - <<'PY'
import ctypes, os
libc = ctypes.CDLL(None, use_errno=True)
# landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)  -> syscall 444 on arm64/x86_64
v = libc.syscall(444, None, 0, 1)
print("landlock ABI version:", v if v >= 0 else f"unavailable (errno {ctypes.get_errno()})")
PY
echo "### disk quota per user?"; (command -v quota repquota setquota >/dev/null && echo available) || echo "no quota tools; filesystem: $(df -T / | tail -1 | awk '{print $2}')"
