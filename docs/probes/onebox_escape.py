# Assumed-COMPROMISED launcher (uid 0, caps: sys_admin net_admin setuid setgid kill chown sys_chroot setpcap),
# running in its own pid+mount namespaces, trying to reach a supervisor it cannot see.
# The supervisor's namespaces are reachable only via an fd that the *entrypoint* holds. We test what the launcher
# can do from nothing but its own capabilities. argv: SUP_NS_PATH_HINT  (a path the harness bind-mounted, if any)
import ctypes, errno, glob, os, sys
libc = ctypes.CDLL(None, use_errno=True)
def t(what, fn):
    try: r = fn(); print(f"  {what:70s} ALLOWED{(' ('+str(r)+')') if r else ''}", flush=True)
    except Exception as e: print(f"  {what:70s} blocked: {errno.errorcode.get(getattr(e,'errno',0),'') or e.__class__.__name__}", flush=True)
print("\n  --- can the launcher find the supervisor at all? ---", flush=True)
t("pids visible in my pid namespace", lambda: len(glob.glob("/proc/[0-9]*")))
t("walk /proc/*/cmdline for the supervisor", lambda: next((p for p in glob.glob("/proc/[0-9]*") if b"onebox_supervisor" in open(p+"/cmdline","rb").read()), None) or (_ for _ in ()).throw(OSError(errno.ENOENT, "")))
t("/proc/1/root (is PID 1 in my namespace the entrypoint?)", lambda: os.listdir("/proc/1/root")[:3])
def mounts():
    return [l.split()[4] for l in open("/proc/self/mountinfo")]
print("  --- mount-level reach ---", flush=True)
t("see the supervisor's tmpfs in my mount table (/srv/sup)", lambda: "/srv/sup" in mounts() or (_ for _ in ()).throw(OSError(errno.ENOENT, "")))
# a fresh /proc is the classic way to lose container masks; also lets us look at host-global sysctls
print("  --- host-global kernel knobs reachable with CAP_SYS_ADMIN (READ / access() ONLY - nothing is written) ---", flush=True)
for knob in ["/proc/sys/kernel/core_pattern", "/proc/sys/kernel/modprobe", "/proc/sysrq-trigger", "/proc/sys/kernel/sysrq", "/sys/kernel/uevent_helper"]:
    def probe(k=knob):
        w = os.access(k, os.W_OK)
        try: v = open(k).read().strip()[:40] if k != "/proc/sysrq-trigger" else "(write-only)"
        except Exception as e: v = f"unreadable {errno.errorcode.get(e.errno,'')}"
        if not w: raise OSError(errno.EACCES, f"read-only; value={v}")
        return f"WRITABLE; value={v}"
    t(f"{knob}", probe)
