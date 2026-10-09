# Assumed-compromised launcher, probing the HOST (not other users). Read-only checks.
import errno, glob, os, stat, sys
def t(what, fn):
    try: r = fn(); print(f"  {what:64s} ALLOWED{(' ('+str(r)+')') if r else ''}", flush=True)
    except Exception as e: print(f"  {what:64s} blocked: {errno.errorcode.get(getattr(e,'errno',0),'') or e.__class__.__name__}", flush=True)
blk = sorted(d for d in glob.glob("/dev/*") if stat.S_ISBLK(os.stat(d).st_mode)) if os.path.isdir("/dev") else []
print(f"\n  /dev entries: {len(os.listdir('/dev'))}   host block devices visible: {blk[:4]}", flush=True)
for d in blk[:1]: t(f"read the first sector of {d}", lambda: len(open(d, "rb").read(512)))
t("create a block device node (CAP_MKNOD)", lambda: os.mknod("/tmp/blk", 0o600 | stat.S_IFBLK, os.makedev(254, 0)))
t("read /proc/kcore (host kernel memory)", lambda: len(open("/proc/kcore", "rb").read(16)))
t("open /proc/sysrq-trigger for writing (NOT written)", lambda: os.access("/proc/sysrq-trigger", os.W_OK) or (_ for _ in ()).throw(OSError(errno.EACCES, "")))
t("open /dev/mem", lambda: open("/dev/mem", "rb").close())
t("load a kernel module (CAP_SYS_MODULE)", lambda: os.system("modprobe dummy >/dev/null 2>&1") == 0 or (_ for _ in ()).throw(OSError(errno.EPERM, "")))
