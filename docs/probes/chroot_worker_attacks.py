import ctypes, errno, glob, os, socket, sys
libc = ctypes.CDLL(None, use_errno=True)
def t(what, fn):
    try: r = fn(); print(f"  {what:64s} ALLOWED{(' ('+str(r)+')') if r else ''}", flush=True)
    except Exception as e: print(f"  {what:64s} blocked: {errno.errorcode.get(getattr(e,'errno',0),'') or e.__class__.__name__}", flush=True)
caps = [l.split()[1] for l in open("/proc/self/status") if l.startswith(("CapEff", "CapBnd"))]
print(f"  identity: uid={os.getuid()} CapEff/CapBnd={caps}  pid={os.getpid()}  visible pids={len(glob.glob('/proc/[0-9]*'))}", flush=True)
t("top-level directories I can see", lambda: " ".join(sorted(os.listdir("/"))))
t("/vol (all users' volumes) exists", lambda: os.listdir("/vol"))
t("/run/supervisor (credentials) exists", lambda: os.listdir("/run/supervisor"))
t("write into my volume /work", lambda: open("/work/ok", "w").write("x") and None)
t("write into read-only /usr", lambda: open("/usr/x", "w").write("x") and None)
t("size-limited /tmp: write 40MB into a 30MB tmpfs", lambda: open("/tmp/f", "wb").write(b"0" * (40 << 20)) and None)
t("classic chroot escape: chroot('.') after mkdir+chroot (needs CAP_SYS_CHROOT)", lambda: (os.mkdir("/tmp/j"), os.chroot("/tmp/j"), [os.chdir("..") for _ in range(20)], os.chroot("."), os.listdir("/"))[-1])
t("open /proc/1/root (the root of pid 1 in MY pid namespace)", lambda: len(os.listdir("/proc/1/root")))
t("mount something (CAP_SYS_ADMIN)", lambda: libc.mount(b"none", b"/tmp", b"tmpfs", 0, None) == 0 or (_ for _ in ()).throw(OSError(ctypes.get_errno(), "")))
t("setuid(0)", lambda: os.setuid(0))
t("TCP to the supervisor on my veth address", lambda: socket.create_connection((sys.argv[1], 18080), timeout=2) and None)
t("TCP to the internet 1.1.1.1:443", lambda: socket.create_connection(("1.1.1.1", 443), timeout=2) and None)
