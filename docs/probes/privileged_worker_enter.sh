#!/bin/sh
# Runs as root INSIDE the worker's new mount+pid namespace (and its network namespace + cgroup).
# Builds a minimal root that contains only: read-only /usr, the worker's own volume, a size-limited /tmp,
# a few device nodes and the probe scripts - then pivots into it and drops to the worker's uid.
# usage: privileged_worker_enter.sh NAME UID CMD...
set -eu
n=$1; uid=$2; shift 2
NR=/run/root-$n
mkdir -p "$NR"; mount -t tmpfs -o size=8m tmpfs "$NR"
mkdir -p "$NR/usr" "$NR/proc" "$NR/work" "$NR/tmp" "$NR/probe" "$NR/old" "$NR/dev" "$NR/etc"
mount --bind /usr "$NR/usr"; mount -o remount,bind,ro "$NR/usr"
ln -s usr/bin "$NR/bin"; ln -s usr/sbin "$NR/sbin"; ln -s usr/lib "$NR/lib"; [ -e /lib64 ] && ln -s usr/lib64 "$NR/lib64"
mount --bind "/vol/$n" "$NR/work"
mount -t tmpfs -o size=30m,mode=1777 tmpfs "$NR/tmp"
mount --bind /probe "$NR/probe"; mount -o remount,bind,ro "$NR/probe"
mount -t proc proc "$NR/proc"
for d in null zero urandom full; do touch "$NR/dev/$d"; mount --bind "/dev/$d" "$NR/dev/$d"; done
cd "$NR"; pivot_root . old; cd /; umount -l /old; rmdir /old 2>/dev/null || true
exec setpriv --reuid="$uid" --regid="$uid" --clear-groups --bounding-set=-all --inh-caps=-all --no-new-privs -- "$@"
