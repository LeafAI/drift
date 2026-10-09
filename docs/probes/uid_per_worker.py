# Probe: add a UID PER WORKER, using a supervisor that holds only CAP_SETUID/CAP_SETGID (nothing else).
#
#   docker run --rm --user 0 --cap-drop ALL --cap-add SETUID --cap-add SETGID --cap-add KILL --security-opt no-new-privileges \
#     --read-only --tmpfs /tmp:rw,mode=1777 -v "$PWD/docs/probes:/probe:ro" python:3.12-slim python3 /probe/uid_per_worker.py
#
# CAP_KILL is needed because, after a child changes uid, root without it can no longer signal that child.
# The supervisor forks, drops to a fresh uid/gid, THEN applies Landlock + seccomp (reusing unprivileged_confinement.py).
import importlib.util, os, resource, signal, socket, subprocess, sys, time
spec = importlib.util.spec_from_file_location("u", os.path.join(os.path.dirname(os.path.abspath(__file__)), "unprivileged_confinement.py"))
u = importlib.util.module_from_spec(spec); spec.loader.exec_module(u)

def drop_to(uid):
    os.setgroups([]); os.setgid(uid); os.setuid(uid)          # irreversible: caps are gone once uid != 0
    assert os.getuid() == uid and os.geteuid() == uid
    try: os.setuid(0); sys.exit("BUG: regained root")
    except PermissionError: pass

def caps():
    return [l.split()[1] for l in open("/proc/self/status") if l.startswith(("CapEff", "CapPrm"))]

if __name__ == "__main__":
    # No CAP_CHOWN here: the supervisor CANNOT hand a directory to a worker uid. A worker's directory must
    # therefore be created by the worker itself after it drops (below), or pre-provisioned with the right
    # owner by whatever builds the volume. The supervisor's own files stay uid 0 / mode 0600.
    os.makedirs("/tmp/w", exist_ok=True); os.chmod("/tmp/w", 0o1777)      # sticky: each worker makes its own dir, cannot touch others'
    os.makedirs("/tmp/sup", exist_ok=True); open("/tmp/sup/credentials", "w").write("REAL-KEY\n"); os.chmod("/tmp/sup/credentials", 0o600)
    os.chmod("/tmp/sup", 0o700)
    try: os.chown("/tmp/w", 20001, 20001)
    except PermissionError as e: print("supervisor chown to a worker uid with only SETUID/SETGID: blocked (", e.strerror, ")", flush=True)
    keep = [u.serve(18080), u.serve(18081)]
    sup = os.getpid()
    print(f"supervisor: uid={os.getuid()} caps(eff,prm)={caps()}", flush=True)

    vb = os.fork()                                           # victim worker B (uid 20002, fully confined)
    if vb == 0:
        drop_to(20002); os.makedirs("/tmp/w/b", mode=0o700, exist_ok=True); open("/tmp/w/b/secret","w").write("worker-b-secret\n"); os.chmod("/tmp/w/b/secret",0o600); u.landlock("/tmp/w/b", ["/usr", "/lib", "/bin", "/etc"], 18080); u.seccomp(); time.sleep(30); os._exit(0)
    time.sleep(0.5)

    c = os.fork()                                            # CONTROL: uid 20001 only, no Landlock, no seccomp
    if c == 0:
        drop_to(20001); os.makedirs("/tmp/w/a", mode=0o700, exist_ok=True); u.run_attacks("CONTROL: own uid, NO Landlock, NO seccomp", vb, sup); os._exit(0)
    os.waitpid(c, 0)

    a = os.fork()                                            # attacker worker A: uid + Landlock + seccomp
    if a == 0:
        drop_to(20001); os.makedirs("/tmp/w/a", mode=0o700, exist_ok=True); u.landlock("/tmp/w/a", ["/usr", "/lib", "/bin", "/etc", "/proc/self"], 18080); u.seccomp()
        print(f"worker A after drop: uid={os.getuid()} caps(eff,prm)={caps()}", flush=True)
        u.run_attacks("WORKER A: own uid + Landlock + seccomp", vb, sup); os._exit(0)
    os.waitpid(a, 0)

    # ---- resource limits that only work because the uid is distinct ----
    r = os.fork()
    if r == 0:
        drop_to(20003)
        resource.setrlimit(resource.RLIMIT_NPROC, (40, 40))
        started = 0; kids = []
        for _ in range(150):
            try:
                pid = os.fork()
                if pid == 0: time.sleep(5); os._exit(0)
                kids.append(pid); started += 1
            except OSError: break
        print(f"\n[RLIMIT_NPROC=40 for uid 20003] fork bomb stopped after {started} children", flush=True)
        for k in kids: os.kill(k, signal.SIGKILL)
        resource.setrlimit(resource.RLIMIT_AS, (300 * 1024 * 1024, 300 * 1024 * 1024))
        try: bytearray(600 * 1024 * 1024); print("[RLIMIT_AS=300MB] 600MB allocation: ALLOWED", flush=True)
        except MemoryError: print("[RLIMIT_AS=300MB] 600MB allocation: blocked (MemoryError)", flush=True)
        os._exit(0)
    os.waitpid(r, 0)
    # the supervisor (uid 0) is unaffected by uid 20003's limit
    ok = 0
    for _ in range(20):
        p = os.fork()
        if p == 0: os._exit(0)
        os.waitpid(p, 0); ok += 1
    print(f"supervisor can still fork while a worker is at its limit: {ok}/20", flush=True)
    os.kill(vb, signal.SIGKILL)
