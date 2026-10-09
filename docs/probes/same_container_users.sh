#!/bin/sh
# Probe: what does a separate Unix account per user protect, when every user shares ONE container?
# Run inside a throwaway container, as root:
#   docker run --rm -v "$PWD/docs/probes:/probe:ro" debian:bookworm-slim sh -c \
#     'apt-get update -qq; apt-get install -y -qq python3 procps iproute2 sudo; sh /probe/same_container_users.sh'
# root = the supervisor stand-in, alice/bob = per-user worker accounts.
set -u
useradd -m -s /bin/sh alice; useradd -m -s /bin/sh bob
mkdir -p /srv/users/alice /srv/users/bob /run/supervisor
chown alice:alice /srv/users/alice; chown bob:bob /srv/users/bob; chmod 700 /srv/users/alice /srv/users/bob
echo "bob-private-data" > /srv/users/bob/secret.txt; chown bob:bob /srv/users/bob/secret.txt; chmod 600 /srv/users/bob/secret.txt
echo "REAL-PROVIDER-KEY" > /run/supervisor/credentials; chmod 600 /run/supervisor/credentials
echo "alice-worker-secret" > /run/supervisor/alice.secret; chown alice /run/supervisor/alice.secret; chmod 400 /run/supervisor/alice.secret
chmod 755 /run/supervisor
su bob -c 'BOB_ENV_SECRET=bob-env-secret sleep 300' & sleep 1
BOBPID=$(pgrep -u bob sleep | head -1)
(python3 -m http.server 18080 --bind 127.0.0.1 >/dev/null 2>&1 &) ; sleep 1

t() { printf "%-62s " "$1"; out=$(su alice -c "$2" 2>&1 | head -2 | tr '\n' ' ' | cut -c1-75); echo "$out"; }

echo "### 1. FILES"
t "alice reads bob's file"                       "cat /srv/users/bob/secret.txt 2>&1 && echo LEAKED"
t "alice lists bob's dir"                        "ls /srv/users/bob 2>&1 && echo LISTED"
t "alice reads supervisor credentials"           "cat /run/supervisor/credentials 2>&1 && echo LEAKED"
t "alice reads her OWN worker secret (intended)" "cat /run/supervisor/alice.secret"
t "alice reads /etc/passwd (sees all accounts)"  "grep -c . /etc/passwd"
t "alice can list other accounts' /home names"   "ls /home | tr '\\n' ' '"
echo "### 2. PROCESSES"
t "alice sees bob's processes"                   "ps -u bob -o comm= | wc -l"
t "alice reads bob's environ via /proc"          "cat /proc/$BOBPID/environ 2>&1 | tr '\\0' ' ' | grep -o BOB_ENV_SECRET=[a-z-]* || echo denied"
t "alice reads bob's cmdline via /proc"          "cat /proc/$BOBPID/cmdline 2>&1 | tr '\\0' ' '"
t "alice signals bob's process"                  "kill -0 $BOBPID 2>&1 && echo CAN-SIGNAL || echo denied"
t "alice reads bob's memory"                     "head -c 8 /proc/$BOBPID/mem >/dev/null 2>&1 && echo CAN-READ-MEM || echo denied"
echo "### 3. NETWORK (one shared network namespace)"
t "alice reaches a loopback service (supervisor port)" "python3 -c \"import urllib.request;print(urllib.request.urlopen('http://127.0.0.1:18080',timeout=2).status)\" 2>&1"
t "alice opens an outbound connection"           "python3 -c \"import socket;socket.create_connection(('1.1.1.1',53),timeout=3);print('CONNECTED')\" 2>&1 | tail -1"
t "alice binds a loopback port"                  "python3 -c \"import socket;s=socket.socket();s.bind(('127.0.0.1',18081));print('BOUND')\" 2>&1"
t "alice reads bob's sockets (/proc/net/tcp)"    "grep -c . /proc/net/tcp"
echo "### 4. PRIVILEGE"
t "alice runs sudo"                              "sudo -n true 2>&1 | head -1"
t "setuid binaries present"                      "find / -xdev -perm -4000 -type f 2>/dev/null | wc -l"
t "alice writes /etc"                            "touch /etc/x 2>&1 || true"
t "alice chmods bob's file"                      "chmod 777 /srv/users/bob/secret.txt 2>&1 || true"
echo "### 5. RESOURCES (no per-user limit inside one container)"
t "alice spawns 300 processes (count)"           "i=0; while [ \$i -lt 300 ]; do sleep 15 & i=\$((i+1)); done; ps -u alice -o pid= | wc -l"
pkill -u alice sleep 2>/dev/null
t "alice allocates 600MB"                        "python3 -c \"b=bytearray(600*1024*1024);print('ALLOCATED')\" 2>&1 | tail -1"
t "alice fills 300MB of shared /tmp"             "dd if=/dev/zero of=/tmp/fill bs=1M count=300 2>&1 | tail -1 | cut -c1-40; rm -f /tmp/fill"
echo "### 6. SAME-USER CONTROL (two sessions of ONE user)"
su alice -c 'ALICE_A=a-secret sleep 60 &'; sleep 1
APID=$(pgrep -u alice -f "sleep 60" | head -1)
t "alice session B reads session A's environ"    "cat /proc/$APID/environ 2>&1 | tr '\\0' ' ' | grep -o ALICE_A=[a-z-]* || echo denied"
echo "### 7. WHAT THE KERNEL SAYS ABOUT THE CONTAINER"
echo "caps of container root: $(grep CapEff /proc/self/status)  seccomp: $(grep Seccomp: /proc/self/status | tr -d '\t')"
echo "pid ns shared: $(readlink /proc/self/ns/pid)   net ns: $(readlink /proc/self/ns/net)   uid map: $(cat /proc/self/uid_map | tr -s ' ')"
