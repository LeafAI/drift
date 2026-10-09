#!/bin/sh
# Probe: ONE container. A root "launcher" process and an unprivileged "supervisor" process in it. Is a process
# boundary a real boundary, and does the container need --privileged or only a few capabilities?
#   image needs: python3 iproute2 util-linux procps kmod e2fsprogs
#   docker run --rm <flags> -v "$PWD/docs/probes:/probe:ro" <image> sh /probe/onebox.sh
set -u
CG=/sys/fs/cgroup; say() { printf '\n### %s\n' "$*"; }
LAUNCHER_CAPS='-all,+sys_admin,+net_admin,+setuid,+setgid,+kill,+chown,+sys_chroot,+setpcap'   # NOTE: no dac_override, no sys_ptrace, no sys_module, no mknod
say "0. WHAT THIS CONTAINER WAS GRANTED"
grep -E '^(CapEff|NoNewPrivs|Seccomp:)' /proc/self/status | tr '\n' ' '; echo
echo "device nodes: $(ls /dev | wc -l)   cgroupfs: $(awk '$2=="/sys/fs/cgroup"{print $4}' /proc/mounts | cut -d, -f1)   masked /proc/kcore: $(head -c1 /proc/kcore >/dev/null 2>&1 && echo no || echo yes)"
mount -o remount,rw /sys/fs/cgroup 2>&1 | head -1; echo "cgroupfs writable after remount: $(touch /sys/fs/cgroup/.w 2>/dev/null && rm /sys/fs/cgroup/.w && echo yes || echo no)"

say "1. THE LAUNCHER CAN STILL DO ITS JOB (create a worker's namespaces, cgroup, volume) with that capability set"
setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all --no-new-privs sh -c '
  ok() { printf "  %-52s %s\n" "$1" "$2"; }
  ip netns add jobtest 2>&1 | head -1; ok "network namespace" "$(ip netns list | grep -c jobtest) created"
  ip link add vh-t type veth peer name vw-t 2>&1 | head -1; ok "veth pair" "$(ip link show vh-t >/dev/null 2>&1 && echo ok || echo FAILED)"
  ip link set vw-t netns jobtest 2>&1 | head -1
  mkdir -p /vol/t && dd if=/dev/zero of=/vol/t.img bs=1M count=8 2>/dev/null; ok "loop volume (needs /dev/loop-control)" "$( (mkfs.ext4 -q -F /vol/t.img >/dev/null 2>&1 && mount -o loop /vol/t.img /vol/t 2>/dev/null) && echo ok || echo FAILED)"
  mount -t tmpfs tmpfs /vol/t2 2>/dev/null; mkdir -p /vol/t2; ok "tmpfs mount" "$(mount -t tmpfs -o size=1m tmpfs /vol/t2 2>/dev/null && echo ok || echo FAILED)"
  mkdir -p '"$CG"'/jobtest 2>/dev/null; ok "cgroup directory" "$(test -d '"$CG"'/jobtest && echo ok || echo FAILED)"
  ok "uid drop + pid/mount ns + pivot_root" "$(unshare -m -p -f --mount-proc sh -c "mkdir -p /r && mount -t tmpfs tmpfs /r && mkdir -p /r/o && cd /r && pivot_root . o && echo ok" 2>&1 | tail -1)"
  ok "setuid to a worker uid" "$(setpriv --reuid=20001 --regid=20001 --clear-groups id -u 2>&1)"
'
ip netns del jobtest 2>/dev/null; ip link del vh-t 2>/dev/null; umount /vol/t 2>/dev/null

mkdir -p /srv/sup0; echo REAL-KEY > /srv/sup0/credentials; chown 10000:10000 /srv/sup0 /srv/sup0/credentials; chmod 400 /srv/sup0/credentials
SUPCMD='exec setpriv --reuid=10000 --regid=10000 --clear-groups --bounding-set=-all --inh-caps=-all --no-new-privs python3 /probe/onebox_supervisor.py'

say "2. VARIANT 1 - supervisor is just another uid in the SAME namespaces as the launcher"
SUP_ENV_SECRET=in-supervisor-env sh -c "$SUPCMD /srv/sup0/credentials" >/tmp/sup1.log 2>&1 &
sleep 1; cat /tmp/sup1.log
setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all --no-new-privs python3 /probe/onebox_launcher_attacks.py "same namespaces" /srv/sup0/credentials
pkill -f onebox_supervisor 2>/dev/null; sleep 0.5

say "3. VARIANT 2 - supervisor and launcher each in their OWN pid + mount namespaces, credentials on a tmpfs only the supervisor mounts"
SUP_ENV_SECRET=in-supervisor-env unshare -m -p -f --mount-proc sh -c '
  mkdir -p /srv/sup; mount -t tmpfs -o size=1m tmpfs /srv/sup
  echo REAL-KEY > /srv/sup/credentials; chown 10000:10000 /srv/sup /srv/sup/credentials; chmod 400 /srv/sup/credentials
  '"$SUPCMD"' /srv/sup/credentials' >/tmp/sup2.log 2>&1 &
sleep 1.5; cat /tmp/sup2.log
unshare -m -p -f --mount-proc setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all --no-new-privs python3 /probe/onebox_launcher_attacks.py "separate pid+mount namespaces" /srv/sup/credentials

say "4. WHAT A COMPROMISED LAUNCHER CAN DO TO THE HOST"
unshare -m -p -f --mount-proc setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all --no-new-privs python3 /probe/onebox_host.py
