#!/bin/sh
# Probe: what can a supervisor in a PRIVILEGED container do for each user?
#   docker run --rm --privileged -v "$PWD/docs/probes:/probe:ro" debian:bookworm-slim sh -c \
#     'apt-get update -qq; apt-get install -y -qq python3 iproute2 util-linux procps e2fsprogs; sh /probe/privileged_supervisor.sh'
set -u
CG=/sys/fs/cgroup; say() { printf '\n### %s\n' "$*"; }
say "0. THE PRIVILEGED CONTAINER ITSELF"
grep -E '^(CapEff|CapBnd|Seccomp:|NoNewPrivs)' /proc/self/status
echo "cgroupfs options: $(awk '$2=="/sys/fs/cgroup"{print $4}' /proc/mounts | cut -c1-30)   /dev entries: $(ls /dev | wc -l)   ip_forward=$(cat /proc/sys/net/ipv4/ip_forward)"
mkdir -p /vol /run/supervisor; echo REAL-KEY > /run/supervisor/credentials; chmod 600 /run/supervisor/credentials
for u in alice bob; do mkdir -p /vol/$u; done; echo bob-private > /vol/bob/secret

say "1. CONTROL: only a uid drop (no bounding-set drop, no no_new_privs) in the privileged container"
cp /usr/bin/python3 /usr/local/bin/suid-python; chmod 4755 /usr/local/bin/suid-python      # stands in for ANY setuid-root binary with a bug
setpriv --reuid=20001 --regid=20001 --clear-groups sh -c '
  echo "uid=$(id -u)  $(grep CapBnd /proc/self/status)"
  /usr/local/bin/suid-python -c "import os;print(\"setuid-root binary -> euid=\",os.geteuid(), [l.strip() for l in open(\"/proc/self/status\") if l.startswith(\"CapEff\")][0])"
  echo "reads host-ish device node: $(head -c 0 /dev/kmsg 2>&1 | head -1 || true)   devices: $(ls /dev | wc -l)"'
echo "-- same, with --bounding-set=-all --no-new-privs:"
setpriv --reuid=20001 --regid=20001 --clear-groups --bounding-set=-all --inh-caps=-all --no-new-privs sh -c '
  /usr/local/bin/suid-python -c "import os;print(\"setuid-root binary -> euid=\",os.geteuid(), [l.strip() for l in open(\"/proc/self/status\") if l.startswith(\"CapEff\")][0])"'

say "2. PER-USER CGROUPS (memory / pids / cpu)"
mkdir -p $CG/supervisor; for p in $(cat $CG/cgroup.procs); do echo $p > $CG/supervisor/cgroup.procs 2>/dev/null; done
echo "+memory +pids +cpu" > $CG/cgroup.subtree_control && echo "controllers delegated to children: $(cat $CG/cgroup.subtree_control)"

say "3. PER-USER VOLUME QUOTA (size-limited loop-mounted filesystem)"
for u in alice bob; do
  dd if=/dev/zero of=/vol/$u.img bs=1M count=50 2>/dev/null && mkfs.ext4 -q -F /vol/$u.img 2>&1 | head -1
  mount -o loop /vol/$u.img /vol/$u 2>&1 | head -1 && echo "$u: $(df -h /vol/$u | tail -1 | awk '{print $2" "$6}')"
done
echo bob-private > /vol/bob/secret; chown 20001:20001 /vol/alice; chown 20002:20002 /vol/bob

say "4. PER-USER NETWORK NAMESPACES (veth to the supervisor only)"
n=0; for u in alice bob; do
  n=$((n+1)); ip netns add w-$u; ip link add vh-$u type veth peer name vw-$u; ip link set vw-$u netns w-$u
  ip addr add 10.200.$n.1/30 dev vh-$u; ip link set vh-$u up
  ip -n w-$u addr add 10.200.$n.2/30 dev vw-$u; ip -n w-$u link set vw-$u up; ip -n w-$u link set lo up
done
python3 -m http.server 18080 --bind 127.0.0.1 >/dev/null 2>&1 &
python3 -m http.server 18080 --bind 10.200.1.1 >/dev/null 2>&1 &
python3 -m http.server 18080 --bind 10.200.2.1 >/dev/null 2>&1 &
sleep 1; echo "host-side listeners: $(ss -ltn 2>/dev/null | grep -c 18080) on :18080 (loopback, alice's veth, bob's veth)"

say "5. WORKER alice: own uid + cgroup + netns + pid ns + mount ns/pivot_root + caps dropped + no_new_privs"
launch() { # name uid hostip otherip mem
  mkdir -p $CG/w-$1; echo ${5}M > $CG/w-$1/memory.max; echo 0 > $CG/w-$1/memory.swap.max; echo 40 > $CG/w-$1/pids.max; echo "50000 100000" > $CG/w-$1/cpu.max
  HOSTIP=$3 OTHERIP=$4 sh -c "echo \$\$ > $CG/w-$1/cgroup.procs; exec ip netns exec w-$1 unshare -m -p -f --propagation private sh /probe/privileged_worker_enter.sh $1 $2 sh /probe/privileged_attacks.sh"
}
launch alice 20001 10.200.1.1 10.200.2.1 150
say "6. THE SUPERVISOR AFTER ALL THAT"
echo "supervisor still alive and able to fork: $(sh -c 'echo yes')   memory.events(alice): $(grep -E 'oom_kill|max ' $CG/w-alice/memory.events | tr '\n' ' ')"
echo "pids.events(alice): $(cat $CG/w-alice/pids.events | tr '\n' ' ')"
