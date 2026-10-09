echo "apparmor module in this kernel: $(cat /sys/module/apparmor/parameters/enabled 2>&1)   own label: $(cat /proc/self/attr/current 2>&1)   seccomp: $(grep Seccomp: /proc/self/status | tr -d '\t')"
unshare -m --propagation private sh -c 'mkdir -p /nr/old && mount -t tmpfs tmpfs /nr && mkdir -p /nr/old && cd /nr && pivot_root . old 2>&1 && echo "pivot_root: OK" || echo "pivot_root: FAILED"'
