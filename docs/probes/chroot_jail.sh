#!/bin/sh
# Filesystem + pid + net isolation for a worker WITHOUT pivot_root (blocked by Docker's default seccomp):
# bind-mount a minimal root, chroot into it, then drop every capability. Needs only CAP_SYS_ADMIN (mounts, unshare),
# CAP_SYS_CHROOT, CAP_NET_ADMIN (veth), CAP_SETUID/SETGID in the LAUNCHER; the worker keeps none.
#   docker run --rm --cap-drop ALL --cap-add SYS_ADMIN --cap-add NET_ADMIN --cap-add SETUID --cap-add SETGID --cap-add KILL \
#     --cap-add CHOWN --cap-add SYS_CHROOT --cap-add SETPCAP --cap-add FOWNER --security-opt apparmor=unconfined \
#     -v "$PWD/docs/probes:/probe:ro" <image with python3 iproute2 util-linux> sh /probe/chroot_jail.sh
set -u
CAPS='-all,+sys_admin,+net_admin,+setuid,+setgid,+kill,+chown,+sys_chroot,+setpcap'
mkdir -p /vol/alice /vol/bob /run/supervisor; echo REAL-KEY > /run/supervisor/credentials; chmod 600 /run/supervisor/credentials
echo bob-private > /vol/bob/secret; chown 20001:20001 /vol/alice
ip netns add w-alice; ip link add vh-a type veth peer name vw-a; ip link set vw-a netns w-alice
ip addr add 10.200.1.1/30 dev vh-a; ip link set vh-a up; ip -n w-alice addr add 10.200.1.2/30 dev vw-a; ip -n w-alice link set vw-a up
python3 -m http.server 18080 --bind 10.200.1.1 >/dev/null 2>&1 & sleep 1
cat > /tmp/enter.sh <<'IN'
set -eu
R=/run/root-alice; mkdir -p $R; mount -t tmpfs -o size=8m tmpfs $R
mkdir -p $R/usr $R/work $R/tmp $R/proc $R/dev $R/probe $R/etc
mount --bind /usr $R/usr; mount -o remount,bind,ro $R/usr
ln -s usr/bin $R/bin; ln -s usr/lib $R/lib; [ -e /lib64 ] && ln -s usr/lib64 $R/lib64 || true
mount --bind /vol/alice $R/work
mount -t tmpfs -o size=30m,mode=1777 tmpfs $R/tmp
mount -t proc proc $R/proc
for d in null zero urandom; do touch $R/dev/$d; mount --bind /dev/$d $R/dev/$d; done
mount --bind /probe $R/probe; mount -o remount,bind,ro $R/probe
exec chroot $R setpriv --reuid=20001 --regid=20001 --clear-groups --bounding-set=-all --inh-caps=-all --no-new-privs python3 /probe/chroot_worker_attacks.py 10.200.1.1
IN
echo "### worker in: netns + pid ns + private mount ns + bind-mounted minimal root + chroot + uid + no caps"
setpriv --bounding-set="$CAPS" --inh-caps=-all ip netns exec w-alice unshare -m -p -f --propagation private sh /tmp/enter.sh
