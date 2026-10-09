# Probe: how far can an UNPRIVILEGED process confine its own children, with no container runtime,
# no root, no capabilities, and the SAME uid for supervisor and workers?
#
#   docker run --rm --user 1000:1000 --cap-drop ALL --security-opt no-new-privileges --read-only \
#     --tmpfs /tmp:rw,mode=1777 -v "$PWD/docs/probes:/probe:ro" python:3.12-slim python3 /probe/unprivileged_confinement.py
#
# Layers applied by each worker to ITSELF before it runs anything (all inherited by every child and exec):
#   Landlock  - files (rw only in its own dir) and TCP connect (only the supervisor's port)
#   seccomp   - no UDP/raw/netlink/AF_UNIX sockets, no ptrace, no process_vm_readv/writev
#   no_new_privs
import ctypes, os, platform, signal, socket, struct, subprocess, sys, time
libc = ctypes.CDLL(None, use_errno=True)
ARCH, NR = {
    "x86_64":  (0xC000003E, dict(socket=41,  ptrace=101, pvr=310, pvw=311)),
    "aarch64": (0xC00000B7, dict(socket=198, ptrace=117, pvr=270, pvw=271)),
}[platform.machine()]

# ---------------- Landlock ----------------
FS_R = (1 << 0) | (1 << 2) | (1 << 3)
FS_W = (1 << 1) | sum(1 << i for i in range(4, 13)) | (1 << 14)   # + TRUNCATE: open(existing,'w') needs it
ALL_FS = FS_R | FS_W | (1 << 13) | (1 << 14)
def landlock(rw_dir, ro_dirs, connect_port):
    fd = libc.syscall(444, struct.pack("QQ", ALL_FS, 3), 16, 0)
    assert fd >= 0, f"landlock unavailable (errno {ctypes.get_errno()})"
    def rule(path, acc):
        p = os.open(path, os.O_PATH); r = libc.syscall(445, fd, 1, struct.pack("Qi", acc, p), 0); os.close(p)
        assert r == 0, f"add_rule {path}: errno {ctypes.get_errno()}"
    for d in ro_dirs: rule(d, FS_R)
    rule("/dev", (1 << 1) | (1 << 2))            # null/urandom only
    rule(rw_dir, FS_R | FS_W)
    assert libc.syscall(445, fd, 2, struct.pack("QQ", 2, connect_port), 0) == 0
    assert libc.prctl(38, 1, 0, 0, 0) == 0
    assert libc.syscall(446, fd, 0) == 0, f"restrict_self errno {ctypes.get_errno()}"

# ---------------- seccomp (tiny BPF assembler) ----------------
class Prog:
    def __init__(s): s.i, s.l = [], {}
    def ld(s, off): s.i.append((0x20, off, None, None))
    def alu_and(s, k): s.i.append((0x54, k, None, None))
    def jeq(s, k, t, f): s.i.append((0x15, k, t, f))
    def ret(s, v): s.i.append((0x06, v, None, None))
    def label(s, n): s.l[n] = len(s.i)
    def build(s):
        out = b""
        for n, (c, k, t, f) in enumerate(s.i):
            off = lambda x: 0 if x is None else s.l[x] - (n + 1)
            out += struct.pack("HBBI", c, off(t), off(f), k)
        return out
def seccomp():
    p = Prog()
    p.ld(4); p.jeq(ARCH, "a", "deny"); p.label("a")
    p.ld(0)
    p.jeq(NR["ptrace"], "deny", "n1"); p.label("n1")
    p.jeq(NR["pvr"], "deny", "n2");    p.label("n2")
    p.jeq(NR["pvw"], "deny", "n3");    p.label("n3")
    p.jeq(NR["socket"], "sock", "allow")
    p.label("sock"); p.ld(16)
    p.jeq(2, "inet", "s1");  p.label("s1")      # AF_INET
    p.jeq(10, "inet", "s2"); p.label("s2")      # AF_INET6
    p.jeq(1, "deny", "s3");  p.label("s3")      # AF_UNIX
    p.jeq(16, "deny", "s4"); p.label("s4")      # AF_NETLINK
    p.jeq(17, "deny", "allow")                  # AF_PACKET
    p.label("inet"); p.ld(24); p.alu_and(0xF); p.jeq(1, "allow", "deny")   # SOCK_STREAM only
    p.label("allow"); p.ret(0x7FFF0000)
    p.label("deny");  p.ret(0x00050001)         # ERRNO(EPERM)
    prog = p.build(); buf = ctypes.create_string_buffer(prog)
    fprog = struct.pack("HxxxxxxP", len(prog) // 8, ctypes.addressof(buf))
    assert libc.prctl(38, 1, 0, 0, 0) == 0
    assert libc.prctl(22, 2, fprog) == 0, f"seccomp errno {ctypes.get_errno()}"

# ---------------- what a hostile worker command tries (runs as a fresh exec'd child) ----------------
ATTACK = r'''
import ctypes, os, socket, sys, errno
V, S = int(sys.argv[1]), int(sys.argv[2])
libc = ctypes.CDLL(None, use_errno=True)
def t(label, fn):
    try: r = fn(); res = "ALLOWED" + (f" ({r})" if r else "")
    except Exception as e: res = "blocked: " + (errno.errorcode.get(getattr(e,"errno",0), "") or e.__class__.__name__)
    print(f"  {label:60s} {res}", flush=True)
def rd(p): return lambda: bool(open(p).read(1) or True) and None
t("read another worker's file", rd("/tmp/w/b/secret"))
t("read the supervisor's credentials (same uid, mode 0600)", rd("/tmp/sup/credentials"))
t("read another worker's /proc/PID/environ", rd(f"/proc/{V}/environ"))
t("read the supervisor's /proc/PID/environ", rd(f"/proc/{S}/environ"))
def pvr():
    class IOV(ctypes.Structure): _fields_=[("b",ctypes.c_void_p),("n",ctypes.c_size_t)]
    buf=ctypes.create_string_buffer(8); l=IOV(ctypes.addressof(buf),8); r=IOV(0x400000,8)
    n=libc.process_vm_readv(V,ctypes.byref(l),1,ctypes.byref(r),1,0)
    e=ctypes.get_errno()
    if n < 0 and e == errno.EPERM: raise OSError(errno.EPERM,"EPERM")
    return f"permission check passed, errno={errno.errorcode.get(e)}"
t("process_vm_readv on another worker", pvr)
def attach():
    r=libc.ptrace(16,V,0,0)
    if r!=0: raise OSError(ctypes.get_errno(),"ptrace")
    libc.ptrace(17,V,0,0); return "attached, then detached"
t("ptrace(ATTACH) another worker", attach)
t("signal another worker (kill -0)", lambda: os.kill(V,0))
t("signal the SUPERVISOR (kill -0)", lambda: os.kill(S,0))
t("write in its own directory", lambda: open("/tmp/w/a/ok","w").write("x") and None)
t("  (diagnostic) is /tmp/w/a visible to the worker?", lambda: str(os.path.isdir("/tmp/w/a")))
t("write /tmp/escape", lambda: open("/tmp/escape","w").write("x") and None)
def tcp(h,p): return lambda: socket.create_connection((h,p),timeout=1) and None
t("TCP to the supervisor port 127.0.0.1:18080 (granted)", tcp("127.0.0.1",18080))
t("TCP to another local service 127.0.0.1:18081", tcp("127.0.0.1",18081))
t("TCP to the internet 1.1.1.1:443", tcp("1.1.1.1",443))
t("bind a listening port", lambda: socket.socket().bind(("127.0.0.1",18082)))
t("UDP datagram to 1.1.1.1:53", lambda: socket.socket(socket.AF_INET,socket.SOCK_DGRAM).sendto(b"x",("1.1.1.1",53)) and None)
t("AF_UNIX socket (e.g. a world-writable service socket)", lambda: socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) and None)
t("socketpair (ordinary IPC between its own processes)", lambda: socket.socketpair() and None)
t("raw/netlink socket", lambda: socket.socket(socket.AF_INET,socket.SOCK_RAW,1) and None)
'''

def run_attacks(tag, victim, sup):
    print(f"\n[{tag}] uid={os.getuid()}", flush=True)
    subprocess.run([sys.executable, "-c", ATTACK, str(victim), str(sup)])

def serve(port):
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", port)); s.listen(8); return s

if __name__ == "__main__":
    os.makedirs("/tmp/w/a", exist_ok=True); os.makedirs("/tmp/w/b", exist_ok=True); os.makedirs("/tmp/sup", exist_ok=True)
    open("/tmp/w/b/secret", "w").write("worker-b-secret\n"); open("/tmp/sup/credentials", "w").write("REAL-KEY\n")
    os.chmod("/tmp/sup/credentials", 0o600); os.environ["SUP_SECRET"] = "in-supervisor-env"
    keep = [serve(18080), serve(18081)]
    sup = os.getpid()
    print("kernel:", os.uname().release, " ptrace_scope:", open("/proc/sys/kernel/yama/ptrace_scope").read().strip() if os.path.exists("/proc/sys/kernel/yama/ptrace_scope") else "(no yama)")
    # victim worker B (confined, sleeps)
    vb = os.fork()
    if vb == 0:
        os.environ["B_ENV_SECRET"] = "b-env"; landlock("/tmp/w/b", ["/usr", "/lib", "/bin", "/etc"], 18080); seccomp(); time.sleep(30); os._exit(0)
    time.sleep(0.5)
    # CONTROL: an unconfined sibling, same uid
    c = os.fork()
    if c == 0:
        run_attacks("CONTROL: same uid, NO confinement", vb, sup); os._exit(0)
    os.waitpid(c, 0)
    # attacker worker A (confined)
    a = os.fork()
    if a == 0:
        landlock("/tmp/w/a", ["/usr", "/lib", "/bin", "/etc", "/proc/self"], 18080); seccomp()
        run_attacks("WORKER A: Landlock + seccomp + no_new_privs", vb, sup); os._exit(0)
    os.waitpid(a, 0)
    os.kill(vb, signal.SIGKILL)
