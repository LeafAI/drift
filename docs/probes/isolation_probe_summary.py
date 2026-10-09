# Reads drift_isolation_probe.py --json on stdin; prints two compact lines; optional argv[1] = expected level.
# Exits 1 when the level differs from the expectation (so the matrix script can be used as a regression check).
import json, sys
raw = sys.stdin.read()
try:
    d = json.loads(raw)
except Exception:
    print("  (no JSON from the probe) " + raw.strip()[:300]); sys.exit(1)
c = d["checks"]
sym = {"ok": "Y", "no": "-", "unknown": "?"}
order = ["landlock", "seccomp_self", "userns", "mount_ns", "pid_ns", "net_ns", "veth", "chroot_root", "pivot_root",
         "proc_view", "cgroup_write", "setuid", "bounding_drop", "loop_quota", "fresh_proc_exposure"]
print("  " + " ".join(f"{k}={sym[c[k]['state']]}" for k in order))
verdict = f"LEVEL {d['level']}  profiles={[p['code'] for p in d['profiles']]}  primary={d['primary_profile']}"
if len(sys.argv) > 1:
    want = int(sys.argv[1])
    verdict += "   expected " + str(want) + ("  PASS" if d["level"] == want else "  ** FAIL **")
    print("  " + verdict); sys.exit(0 if d["level"] == want else 1)
print("  " + verdict)
