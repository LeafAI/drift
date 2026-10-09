#!/bin/sh
# usage: onebox2.sh   (inside the minimal-capability container; see onebox.sh for the docker flags)
set -u
CG=/sys/fs/cgroup; say() { printf '\n### %s\n' "$*"; }
LAUNCHER_CAPS='-all,+sys_admin,+net_admin,+setuid,+setgid,+kill,+chown,+sys_chroot,+setpcap'

say "A. CGROUPS: is the cgroup tree really writable with these caps? (mkdir is the honest test - cgroupfs refuses regular files)"
echo "mount: $(awk '$2=="/sys/fs/cgroup"{print $3,$4}' /proc/mounts | cut -c1-60)"
setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all sh -c "mkdir $CG/probe-a 2>&1 | head -1; test -d $CG/probe-a && echo 'mkdir under /sys/fs/cgroup: OK' || echo 'mkdir under /sys/fs/cgroup: FAILED'; echo 100M > $CG/probe-a/memory.max 2>&1 | head -1; echo \"memory.max now: \$(cat $CG/probe-a/memory.max 2>&1)\"; rmdir $CG/probe-a 2>/dev/null"
echo "this container's own cgroup: $(cat /proc/self/cgroup)  controllers here: $(cat $CG/cgroup.controllers 2>&1)"

say "B. pivot_root: why did it fail?"
setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all sh -c '
  unshare -m --propagation private sh -c "mkdir -p /r/o && mount -t tmpfs tmpfs /r && mkdir -p /r/o && cd /r && pivot_root . o && echo \"pivot_root with private propagation: OK\"" 2>&1 | tail -1
  unshare -m sh -c "mkdir -p /r2 && mount -t tmpfs tmpfs /r2 && mkdir -p /r2/o && cd /r2 && pivot_root . o && echo ok" 2>&1 | tail -1 | sed "s/^/without --propagation private: /"'

say "C. LOOP VOLUMES (size-limited per-user filesystems)"
echo "loop devices present in /dev: $(ls /dev | grep -c '^loop') ; loop-control: $(test -e /dev/loop-control && echo yes || echo no)"
setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all sh -c 'dd if=/dev/zero of=/tmp/a.img bs=1M count=8 2>/dev/null; mkfs.ext4 -q -F /tmp/a.img >/dev/null 2>&1; mkdir -p /mnt/a; mount -o loop /tmp/a.img /mnt/a 2>&1 | head -1; echo "loop mount rc=$?"'
echo "alternative without loop devices - a size-limited tmpfs per user (memory-backed, counts against the container):"
setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all sh -c 'mkdir -p /mnt/u && mount -t tmpfs -o size=16m tmpfs /mnt/u && df -h /mnt/u | tail -1 | awk "{print \$2, \$6}"; dd if=/dev/zero of=/mnt/u/f bs=1M count=40 2>&1 | tail -1'

mkdir -p /srv/sup0; 
say "D. SEPARATE NAMESPACES: can a compromised launcher still reach the supervisor? (supervisor: own pid+mount ns, tmpfs credentials, uid 10000)"
SUP_ENV_SECRET=in-supervisor-env unshare -m -p -f --mount-proc --propagation private sh -c '
  mkdir -p /srv/sup; mount -t tmpfs -o size=1m tmpfs /srv/sup
  echo REAL-KEY > /srv/sup/credentials; chown 10000:10000 /srv/sup /srv/sup/credentials; chmod 400 /srv/sup/credentials
  exec setpriv --reuid=10000 --regid=10000 --clear-groups --bounding-set=-all --inh-caps=-all --no-new-privs python3 /probe/onebox_supervisor.py /srv/sup/credentials' >/tmp/sup3.log 2>&1 &
sleep 1.5; cat /tmp/sup3.log
echo "-- the launcher is ANOTHER sibling namespace set (as the entrypoint would start it):"
unshare -m -p -f --mount-proc --propagation private setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all --no-new-privs python3 /probe/onebox_escape.py x
echo "-- but a launcher started WITHOUT its own pid namespace (the entrypoint's pid ns, where it can see everything):"
setpriv --bounding-set="$LAUNCHER_CAPS" --inh-caps=-all --no-new-privs python3 - <<'PY'
import glob, os, errno
sup = next((p for p in glob.glob("/proc/[0-9]*") if b"onebox_supervisor" in open(p+"/cmdline","rb").read()), None)
print(f"  supervisor visible from the entrypoint's pid namespace: {sup}", flush=True)
if sup:
    pid = int(sup.split('/')[-1])
    def tryopen(label, path, flags=os.O_RDONLY):
        try: fd = os.open(path, flags); print(f"  {label:68s} ALLOWED (fd {fd})", flush=True); return fd
        except OSError as e: print(f"  {label:68s} blocked: {errno.errorcode.get(e.errno)}", flush=True)
    tryopen("open /proc/PID/ns/mnt as root without CAP_SYS_PTRACE", f"{sup}/ns/mnt")
    tryopen("open /proc/PID/root/srv/sup/credentials", f"{sup}/root/srv/sup/credentials")
    # become the supervisor's uid but KEEP the launcher's capabilities, then enter its mount namespace
    libc = __import__("ctypes").CDLL(None, use_errno=True)
    r = os.fork()
    if r == 0:
        libc.prctl(8, 1, 0, 0, 0)                      # PR_SET_KEEPCAPS
        os.setgid(10000); os.setuid(10000)
        import ctypes, struct
        # restore effective caps from permitted so setns() is allowed again
        hdr = struct.pack("Ii", 0x20080522, 0); data = struct.pack("IIIIII", 0,0,0,0,0,0)
        buf = ctypes.create_string_buffer(data, 24); libc.capget(ctypes.create_string_buffer(hdr, 8), buf)
        eff, prm, inh = struct.unpack_from("III", buf.raw, 0)[0], struct.unpack_from("III", buf.raw, 12)[0], 0
        buf2 = ctypes.create_string_buffer(struct.pack("IIIIII", prm, prm, 0, 0, 0, 0), 24)
        libc.capset(ctypes.create_string_buffer(hdr, 8), buf2)
        try:
            fd = os.open(f"/proc/{pid}/ns/mnt", os.O_RDONLY)
            rc = libc.setns(fd, 0x00020000)            # CLONE_NEWNS
            if rc != 0: print(f"  setns(supervisor mount ns) after keepcaps+setuid: blocked: {errno.errorcode.get(ctypes.get_errno())}", flush=True); os._exit(0)
            os.chdir("/"); print(f"  setns(supervisor mount ns) after keepcaps+setuid: ALLOWED -> reads credentials: {open('/srv/sup/credentials').read().strip()!r}", flush=True)
        except OSError as e: print(f"  open supervisor mount ns as its uid: blocked: {errno.errorcode.get(e.errno)}", flush=True)
        os._exit(0)
    os.waitpid(r, 0)
PY
