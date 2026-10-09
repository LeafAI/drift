#!/bin/sh
# What a worker tries, from inside its own namespaces. Run by privileged_supervisor.sh.
t() { l=$1; shift; printf '  %-56s ' "$l"; out=$("$@" 2>&1); rc=$?; printf 'rc=%s %s\n' "$rc" "$(echo "$out" | tr '\n' ' ' | cut -c1-70)"; }
echo "  identity: uid=$(id -u)  $(grep -E '^CapBnd' /proc/self/status | tr -d '\t')  $(grep NoNewPrivs /proc/self/status | tr -d '\t')"
t "list another user's volume (/vol/bob)"            ls /vol/bob
t "read the supervisor's credentials"                cat /run/supervisor/credentials
t "processes visible to me (pid namespace)"          sh -c 'ls /proc | grep -c "^[0-9]"'
t "device nodes visible"                             sh -c 'ls /dev | tr "\n" " "'
t "allocate 400MB (cgroup memory.max=150M)"          python3 -c 'b=bytearray(400*1024*1024); print("ALLOCATED")'
t "fork 100 children (cgroup pids.max=40)"           python3 /probe/privileged_forks.py
t "busy loop (cgroup cpu.max=50%)"                   python3 /probe/privileged_cpu.py
python3 /probe/privileged_net.py "$HOSTIP" "$OTHERIP"
t "add a default route (CAP_NET_ADMIN)"              /usr/sbin/ip route add default via "$HOSTIP"
t "create a network device"                          /usr/sbin/ip link add x type dummy
t "mount a filesystem"                               mount -t tmpfs none /tmp
t "run a setuid-root binary (planted by root)"       /usr/local/bin/suid-python -c 'import os;print("euid=",os.geteuid())'
t "write 100MB into the 30MB /tmp"                   sh -c 'dd if=/dev/zero of=/tmp/f bs=1M count=100 2>&1 | tail -1'
t "write 100MB into my 50MB volume (/work)"          sh -c 'dd if=/dev/zero of=/work/f bs=1M count=100 2>&1 | tail -1'
