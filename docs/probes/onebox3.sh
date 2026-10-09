#!/bin/sh
# Settles three provisional results from onebox2.sh. Same container flags as onebox.sh (minimal caps, NOT --privileged).
set -u
CAPS='-all,+sys_admin,+net_admin,+setuid,+setgid,+kill,+chown,+sys_chroot,+setpcap'
say() { printf '\n### %s\n' "$*"; }
L() { setpriv --bounding-set="$CAPS" --inh-caps=-all --no-new-privs "$@"; }

say "1. Were the 'writable host sysctls' an artefact of my --mount-proc? (open for WRITE only, nothing is written)"
cat > /tmp/wopen.py <<'PY'
import errno, os, sys
for k in ["/proc/sys/kernel/core_pattern", "/proc/sys/kernel/modprobe", "/proc/sysrq-trigger"]:
    p = sys.argv[1] + k[len("/proc"):]
    try: os.close(os.open(p, os.O_WRONLY)); print(f"  open(O_WRONLY) {p:44s} OPENS (would be writable)")
    except OSError as e: print(f"  open(O_WRONLY) {p:44s} refused: {errno.errorcode[e.errno]}")
PY
echo "a) the container's ORIGINAL /proc (no --mount-proc), launcher caps:"; L python3 /tmp/wopen.py /proc
echo "b) a launcher that MOUNTS A FRESH /proc itself (it holds CAP_SYS_ADMIN), no pid namespace needed:"
L unshare -m --propagation private sh -c 'mkdir -p /mnt/p && mount -t proc proc /mnt/p 2>&1 | head -1; python3 /tmp/wopen.py /mnt/p'
echo "c) the same attempt by an UNPRIVILEGED uid (no caps):"
setpriv --reuid=20001 --regid=20001 --clear-groups --bounding-set=-all --inh-caps=-all --no-new-privs sh -c 'mkdir -p /mnt/p2 2>&1|head -1; mount -t proc proc /mnt/p2 2>&1 | head -1'

say "2. CGROUPS: does a FRESH cgroup2 mount (not the container's read-only bind) let the launcher create per-user groups?"
L unshare -m --propagation private sh -c '
  mkdir -p /mnt/cg && mount -t cgroup2 none /mnt/cg 2>&1 | head -1
  echo "fresh mount options: $(awk "\$2==\"/mnt/cg\"{print \$4}" /proc/mounts | cut -c1-40)"
  echo "visible root of this mount (cgroup namespace): $(cat /proc/self/cgroup)  entries: $(ls /mnt/cg | head -c 120 | tr "\n" " ")"
  mkdir /mnt/cg/leaf 2>&1 | head -1
  for p in $(cat /mnt/cg/cgroup.procs); do echo $p > /mnt/cg/leaf/cgroup.procs 2>/dev/null; done
  echo "+memory +pids +cpu" > /mnt/cg/cgroup.subtree_control 2>&1 | head -1
  echo "subtree_control now: $(cat /mnt/cg/cgroup.subtree_control)"
  mkdir /mnt/cg/user-alice 2>&1 | head -1
  echo 64M > /mnt/cg/user-alice/memory.max 2>&1 | head -1; echo 20 > /mnt/cg/user-alice/pids.max 2>&1 | head -1
  echo "alice group: memory.max=$(cat /mnt/cg/user-alice/memory.max 2>&1) pids.max=$(cat /mnt/cg/user-alice/pids.max 2>&1)"
  echo "-- run an allocation inside it:"
  sh -c "echo \$\$ > /mnt/cg/user-alice/cgroup.procs; python3 -c \"b=bytearray(200*1024*1024); print(\\\"ALLOCATED 200MB\\\")\"" 2>&1 | tail -2
  echo "oom events: $(grep oom_kill /mnt/cg/user-alice/memory.events)"
  rmdir /mnt/cg/user-alice 2>/dev/null; for p in $(cat /mnt/cg/leaf/cgroup.procs); do echo $p > /mnt/cg/cgroup.procs 2>/dev/null; done; rmdir /mnt/cg/leaf 2>/dev/null; echo "- +memory +pids +cpu" > /mnt/cg/cgroup.subtree_control 2>/dev/null' 2>&1 | head -30

say "3. pivot_root: find the actual cause"
L sh -c '
  echo "root mount: $(awk "\$5==\"/\"{print \$0}" /proc/self/mountinfo | head -1 | cut -c1-110)"
  unshare -m --propagation private sh -c "
    mkdir -p /nr && mount -t tmpfs tmpfs /nr && mkdir -p /nr/old
    echo \"nr mountinfo: \$(awk \"\\\$5==\\\"/nr\\\"{print \\\$0}\" /proc/self/mountinfo | cut -c1-90)\"
    cd /nr && pivot_root . old 2>&1 && echo pivot_root-OK
    echo \"-- via MS_MOVE + chroot (switch_root style):\"
    cd /nr && mount --move . / 2>&1 | head -1; chroot . /bin/true 2>&1 | head -1 && echo move+chroot-attempted"
' 2>&1 | head -12
echo "-- check the seccomp profile's view of pivot_root (default Docker profile gates it on CAP_SYS_ADMIN in the EFFECTIVE set):"
L sh -c 'grep CapEff /proc/self/status'
echo "-- try pivot_root after making the old root mount slave+recursive private, from a process that kept CapEff:"
L unshare -m sh -c 'mount --make-rprivate / 2>&1|head -1; mkdir -p /nr2 && mount -t tmpfs tmpfs /nr2 && mkdir -p /nr2/old && cd /nr2 && pivot_root . old 2>&1 && echo pivot_root-OK'
