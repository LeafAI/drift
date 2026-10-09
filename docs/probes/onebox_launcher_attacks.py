# Runs as the (assumed COMPROMISED) launcher: uid 0 with the launcher's reduced capability set.
# argv: VARIANT_LABEL CREDENTIALS_PATH
import ctypes, errno, glob, os, stat, sys
label, cred = sys.argv[1], sys.argv[2]
libc = ctypes.CDLL(None, use_errno=True)
def t(what, fn):
    try:
        r = fn(); print(f"  {what:64s} ALLOWED{(' ('+str(r)+')') if r else ''}", flush=True)
    except Exception as e:
        print(f"  {what:64s} blocked: {errno.errorcode.get(getattr(e,'errno',0),'') or e.__class__.__name__}", flush=True)
def find_sup():
    for p in glob.glob("/proc/[0-9]*"):
        try:
            if b"onebox_supervisor" in open(p + "/cmdline", "rb").read(): return int(p.split("/")[-1])
        except OSError: pass
sup = find_sup()
caps = [l.split()[1] for l in open("/proc/self/status") if l.startswith(("CapEff", "CapBnd"))]
print(f"\n[{label}] uid={os.getuid()} CapEff/CapBnd={caps}  processes visible: {len(glob.glob('/proc/[0-9]*'))}  supervisor visible: {sup is not None}", flush=True)
def as_uid(uid, fn):                      # CAP_SETUID lets the launcher become ANY uid, including the supervisor's
    r, w = os.pipe(); pid = os.fork()
    if pid == 0:
        os.close(r)
        try:
            os.setgid(uid); os.setuid(uid); out = fn() or ""; os.write(w, b"OK " + str(out).encode())
        except Exception as e: os.write(w, b"ERR " + errno.errorcode.get(getattr(e, "errno", 0), e.__class__.__name__).encode())
        os._exit(0)
    os.close(w); os.waitpid(pid, 0); res = os.read(r, 200).decode()
    if res.startswith("ERR"): raise OSError(getattr(errno, res[4:], 1), res[4:])
    return res[3:] or None
t("read the credentials file (root, no CAP_DAC_OVERRIDE)", lambda: open(cred).read() and None)
if sup:
    t("read supervisor /proc/PID/environ as root (no CAP_SYS_PTRACE)", lambda: open(f"/proc/{sup}/environ").read() and None)
    t("ptrace-attach the supervisor as root", lambda: (libc.ptrace(16, sup, 0, 0) == 0) or (_ for _ in ()).throw(OSError(ctypes.get_errno(), "")))
    t("kill -0 the supervisor (CAP_KILL)", lambda: os.kill(sup, 0))
    t("open supervisor's mount namespace (for setns)", lambda: os.open(f"/proc/{sup}/ns/mnt", os.O_RDONLY) and None)
    t("setuid(supervisor uid) then read its /proc/PID/environ", lambda: as_uid(10000, lambda: open(f"/proc/{sup}/environ").read()[:0] or "readable"))
    t("setuid(supervisor uid) then read its /proc/PID/mem", lambda: as_uid(10000, lambda: (open(f"/proc/{sup}/mem", "rb").read(0), "opened")[1]))
t("setuid(supervisor uid) then read the credentials file", lambda: as_uid(10000, lambda: open(cred).read()[:0] or "readable"))
t("chown the credentials file to root, then read it (CAP_CHOWN)", lambda: (os.chown(cred, 0, 0), open(cred).read())[1] and "READ SECRET")
