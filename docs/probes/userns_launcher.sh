#!/bin/sh
# Can an UNPRIVILEGED launcher (non-root, ZERO capabilities) build each worker's isolation with user namespaces?
#   docker run --rm --user 1000:1000 --cap-drop ALL --security-opt no-new-privileges \
#     --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
#     -v "$PWD/docs/probes:/probe:ro" <image with python3 iproute2 util-linux> sh /probe/userns_launcher.sh
# (seccomp/apparmor relaxation is what the runtime must allow for user namespaces; the point of the probe is that
#  nothing else is needed: no CAP_SYS_ADMIN, no root.)
say() { printf '\n### %s\n' "$*"; }
say "0. this container"
echo "uid=$(id -u) $(grep -E 'CapEff|NoNewPrivs|Seccomp:' /proc/self/status | tr -s '\t ' ' ' | tr '\n' ' ')"
echo "kernel.unprivileged_userns_clone=$(cat /proc/sys/kernel/unprivileged_userns_clone 2>&1)  user.max_user_namespaces=$(cat /proc/sys/user/max_user_namespaces 2>&1)  apparmor_restrict_unprivileged_userns=$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>&1)"
say "1. can a zero-capability process create user/mount/pid/net namespaces?"
for f in "-U" "-Ur" "-Urm" "-Urmp --fork" "-Urn" "-Urmpn --fork"; do printf '  unshare %-16s ' "$f"; unshare $f sh -c 'echo ok: uid=$(id -u) $(grep CapEff /proc/self/status | tr -d "\t")' 2>&1 | head -1; done
say "2. inside such a namespace: mount, chroot, pivot_root, fresh /proc, cgroup, veth, host sysctls"
unshare -Urmpn --fork --mount-proc --propagation private sh -c '
  r() { printf "  %-58s %s\n" "$1" "$2"; }
  r "mount tmpfs" "$(mkdir -p /mnt/t && mount -t tmpfs -o size=4m tmpfs /mnt/t 2>&1 | head -1; mountpoint -q /mnt/t && echo ok || echo FAILED)"
  r "bind mount /usr read-only" "$(mkdir -p /mnt/u && mount --bind /usr /mnt/u 2>&1 | head -1; mount -o remount,bind,ro /mnt/u 2>&1 | head -1; touch /mnt/u/x 2>&1 | head -1 | cut -c1-40)"
  R=/mnt/root; mkdir -p $R; mount -t tmpfs tmpfs $R; mkdir -p $R/usr $R/old $R/proc; mount --bind /usr $R/usr; ln -s usr/bin $R/bin; ln -s usr/lib $R/lib; [ -e /lib64 ] && ln -s usr/lib64 $R/lib64
  r "pivot_root into a minimal root" "$(cd $R && pivot_root . old 2>&1 | head -1; test -d /old && echo ok || echo FAILED)"
  r "fresh /proc, write core_pattern (O_WRONLY open)" "$(mount -t proc proc /proc 2>&1 | head -1; python3 -c "
import os
try: os.close(os.open(\"/proc/sys/kernel/core_pattern\", os.O_WRONLY)); print(\"OPENS\")
except OSError as e: print(\"refused: \", e.strerror)" 2>&1)"
  r "mount a cgroup2 fs" "$(mkdir -p /cg && mount -t cgroup2 none /cg 2>&1 | head -1 | cut -c1-50)"
  r "network devices" "$(ip -br link 2>&1 | tr "\n" " ")"
  r "create a veth (to the parent netns?)" "$(ip link add a type veth peer name b 2>&1 | head -1 | cut -c1-50; ip -br link | grep -c veth) veth ifaces"
'
say "3. can the PARENT hand a worker a network path? (netns created by the launcher; veth needs a handle on both ends)"
unshare -Urmpn --fork sh -c 'sleep 8' & W=$!; sleep 1
P=$(pgrep -P $W 2>/dev/null | head -1); P=${P:-$W}
echo "worker pid $P; its netns: $(readlink /proc/$P/ns/net)  mine: $(readlink /proc/self/ns/net)"
echo "veth into the worker's netns by pid: $(ip link add vh type veth peer name vw netns $P 2>&1 | head -1 | cut -c1-70) rc=$?"
echo "enter the worker netns from the parent (nsenter -n): $(nsenter -t $P -n ip -br link 2>&1 | head -2 | tr '\n' ' ')"
kill $W 2>/dev/null
