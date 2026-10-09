#!/usr/bin/env python3
"""drift isolation probe: how well can THIS environment confine an agent worker?

Run it inside the container drift will run in, as the user drift will run as:

    python3 drift_isolation_probe.py            # human report
    python3 drift_isolation_probe.py --json     # machine-readable
    python3 drift_isolation_probe.py --brief    # one line per layer
    python3 drift_isolation_probe.py --require 2   # exit 1 unless level >= 2 (for use as a startup gate)
    python3 drift_isolation_probe.py --aggressive  # also create + exercise a throwaway cgroup (needs a writable cgroup2)

Design rules (so the answer can be trusted):
  * It ATTEMPTS each layer, in a forked child, and reports what happened. It never infers from
    capability bits: AppArmor, seccomp and sysctls can each refuse an action the capabilities allow.
  * Python 3 standard library only. Linux only. No network access. No third-party tools required;
    when a helper binary (ip, unshare, ...) would help but is missing, that is reported as "not checked",
    not as "denied".
  * Non-destructive: everything created is inside throwaway namespaces/tmpdirs and goes away with the child.
    --aggressive creates one cgroup directory and removes it. Nothing is written to /proc/sys or /sys.
  * When a layer is refused it says WHY where that can be told (seccomp, AppArmor, a sysctl, a missing
    capability, a missing device), because the remedy differs.

A result has three states: ok (worked), no (refused, with a reason), unknown (could not be tried).
"""
import argparse, ctypes, errno, json, os, platform, resource, shutil, signal, socket, struct, subprocess, sys, tempfile, time

libc = ctypes.CDLL(None, use_errno=True)
CLONE_NEWNS, CLONE_NEWUSER, CLONE_NEWPID, CLONE_NEWNET = 0x00020000, 0x10000000, 0x20000000, 0x40000000
MS_BIND, MS_REC, MS_PRIVATE, MS_RDONLY, MS_REMOUNT = 4096, 16384, 1 << 18, 1, 32
SYSCALL = {"x86_64": dict(landlock_create=444, landlock_add=445, landlock_restrict=446, pivot_root=155),
           "aarch64": dict(landlock_create=444, landlock_add=445, landlock_restrict=446, pivot_root=41)}.get(platform.machine(), {})
SECCOMP_ARCH = {"x86_64": 0xC000003E, "aarch64": 0xC00000B7}.get(platform.machine())
SOCKET_NR = {"x86_64": 41, "aarch64": 198}.get(platform.machine())


# ----------------------------------------------------------------------------------------------- plumbing
class R:
    """A single check's outcome."""
    def __init__(self, state, detail="", why=None):
        self.state, self.detail, self.why = state, detail, why   # state: ok | no | unknown
    def as_dict(self):
        return {"state": self.state, "detail": self.detail, **({"why": self.why} if self.why else {})}
OK = lambda d="": R("ok", d)
NO = lambda d="", why=None: R("no", d, why)
UNKNOWN = lambda d="": R("unknown", d)


_TMP_BEFORE = set()


def _cleanup_tmp():
    """Remove the (empty or tmpfs-mount-point) directories the probes created under the temp dir."""
    base = tempfile.gettempdir()
    for n in os.listdir(base):
        if n.startswith(("llprobe", "rootprobe", "pivotprobe", "unsprobe", "nsprobe", "cgprobe", "procprobe", "cglim", "pv")) and n not in _TMP_BEFORE:
            path = os.path.join(base, n)
            try:
                shutil.rmtree(path, ignore_errors=True)
                if os.path.isdir(path):
                    os.rmdir(path)
            except OSError:
                pass


def in_child(fn, timeout=8):
    """Runs fn() in a forked child; returns its R. A crash/timeout in the child cannot affect the parent."""
    r, w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(r)
        try:
            res = fn()
            os.write(w, json.dumps(res.as_dict()).encode())
        except BaseException as e:   # noqa: BLE001 - the child must report, not die silently
            os.write(w, json.dumps(R("unknown", f"probe crashed: {e!r}").as_dict()).encode())
        os._exit(0)
    os.close(w)
    deadline = time.time() + timeout
    buf = b""
    os.set_blocking(r, False)
    while time.time() < deadline:
        try:
            chunk = os.read(r, 65536)
            if chunk:
                buf += chunk
                continue
            break                                   # EOF: child closed its end
        except BlockingIOError:
            time.sleep(0.02)
    else:
        os.kill(pid, signal.SIGKILL)
    try:
        os.waitpid(pid, 0)
    except ChildProcessError:
        pass
    os.close(r)
    if not buf:
        return UNKNOWN("probe timed out or produced no result")
    d = json.loads(buf)
    return R(d["state"], d.get("detail", ""), d.get("why"))


def read(path, default=""):
    try:
        with open(path) as f:
            return f.read().strip()
    except OSError:
        return default


def status_field(name):
    for line in read("/proc/self/status").splitlines():
        if line.startswith(name + ":"):
            return line.split(":", 1)[1].strip()
    return ""


def unshare(flags):
    return libc.unshare(flags) == 0


def errno_name():
    return errno.errorcode.get(ctypes.get_errno(), str(ctypes.get_errno()))


def mount(src, tgt, fstype, flags=0, data=None):
    return libc.mount(src.encode() if src else None, tgt.encode(), fstype.encode() if fstype else None, flags,
                      data.encode() if data else None) == 0


def which(tool):
    return shutil.which(tool)


# ----------------------------------------------------------------------------------------------- facts
def facts():
    caps_eff = int(status_field("CapEff") or "0", 16)
    names = {0: "chown", 1: "dac_override", 3: "fowner", 5: "kill", 6: "setgid", 7: "setuid", 8: "setpcap", 12: "net_admin",
             18: "sys_chroot", 19: "sys_ptrace", 21: "sys_admin", 27: "mknod"}
    have = [n for bit, n in names.items() if caps_eff >> bit & 1]
    attr = read("/proc/self/attr/current")
    kernel = platform.release()
    return {
        "kernel": kernel, "arch": platform.machine(), "uid": os.getuid(), "gid": os.getgid(),
        "capabilities_effective": have, "capeff_hex": "%016x" % caps_eff,
        "no_new_privs": status_field("NoNewPrivs"), "seccomp_mode": {"0": "none", "1": "strict", "2": "filter"}.get(status_field("Seccomp"), "?"),
        "apparmor_label": attr or None,
        "in_container": os.path.exists("/.dockerenv") or "docker" in read("/proc/1/cgroup") or "kubepods" in read("/proc/1/cgroup")
                        or os.environ.get("container") is not None,
        "sysctl": {
            "apparmor_restrict_unprivileged_userns": read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns", None),
            "unprivileged_userns_clone": read("/proc/sys/kernel/unprivileged_userns_clone", None),
            "max_user_namespaces": read("/proc/sys/user/max_user_namespaces", None),
            "yama_ptrace_scope": read("/proc/sys/kernel/yama/ptrace_scope", None),
        },
        "lsm": read("/sys/kernel/security/lsm", None),
        "cgroup": read("/proc/self/cgroup"),
        "cgroup_fs": next((l.split() for l in read("/proc/mounts").splitlines() if " /sys/fs/cgroup " in l), None),
        "tools": {t: bool(which(t)) for t in ("ip", "unshare", "nsenter", "setpriv", "mount", "chroot", "pivot_root")},
    }


def kver():
    parts = platform.release().split(".")
    try:
        return int(parts[0]), int(parts[1].split("-")[0])
    except (ValueError, IndexError):
        return 0, 0


# ----------------------------------------------------------------------------------------------- checks
def apparmor_hint():
    """Why might a mount-like operation be refused for reasons other than capabilities?"""
    label = read("/proc/self/attr/current")
    if label and "unconfined" not in label:
        return f"AppArmor profile {label!r} is in force"
    return None


def check_landlock():
    """Can this process confine ITSELF to a directory + one TCP port? (works unprivileged)"""
    if not SYSCALL:
        return NO("unsupported architecture")
    fs_r, fs_w = (1 << 0) | (1 << 2) | (1 << 3), (1 << 1) | sum(1 << i for i in range(4, 13)) | (1 << 14)
    # Ask the kernel which ABI it has (flag 1 = LANDLOCK_CREATE_RULESET_VERSION).
    abi = libc.syscall(SYSCALL["landlock_create"], None, 0, 1)
    if abi < 0:
        e = ctypes.get_errno()
        why = {errno.ENOSYS: "kernel built without Landlock", errno.EOPNOTSUPP: "Landlock disabled at boot (lsm=...)"}.get(e, errno.errorcode.get(e, ""))
        return NO(f"landlock_create_ruleset: {why}", why="kernel")

    def child():
        d = tempfile.mkdtemp(prefix="llprobe")
        handled_net = 3 if abi >= 4 else 0
        attr = struct.pack("QQ", fs_r | fs_w | (1 << 13), handled_net) if abi >= 4 else struct.pack("Q", fs_r | fs_w)
        fd = libc.syscall(SYSCALL["landlock_create"], attr, len(attr), 0)
        if fd < 0:
            return NO(f"create_ruleset failed: {errno_name()}")
        pfd = os.open(d, os.O_PATH)
        if libc.syscall(SYSCALL["landlock_add"], fd, 1, struct.pack("Qi", fs_r | fs_w, pfd), 0) != 0:
            return NO(f"add_rule failed: {errno_name()}")
        libc.prctl(38, 1, 0, 0, 0)
        if libc.syscall(SYSCALL["landlock_restrict"], fd, 0) != 0:
            return NO(f"restrict_self failed: {errno_name()}")
        try:
            open("/etc/hostname" if os.path.exists("/etc/hostname") else "/proc/self/status").read(1)
            return NO("filesystem was NOT restricted after landlock_restrict_self")
        except PermissionError:
            pass
        try:
            open(os.path.join(d, "f"), "w").write("x")
        except OSError as e:
            return NO(f"could not write inside the granted directory: {e}")
        net = "; TCP connect/bind rules available" if abi >= 4 else "; no TCP rules (needs kernel >= 6.7)"
        sig = "; signal scoping available" if abi >= 6 else "; no signal scoping (needs kernel >= 6.12)"
        return OK(f"ABI {abi}: files confined{net}{sig}")
    r = in_child(child)
    if r.state == "ok":
        r.detail = r.detail
    return r


def check_seccomp_self():
    """Can this process install its own seccomp filter (to remove UDP/AF_UNIX/ptrace from a worker)?"""
    if SECCOMP_ARCH is None:
        return UNKNOWN("unsupported architecture")

    def child():
        def ins(code, jt, jf, k):
            return struct.pack("HBBI", code, jt, jf, k)
        # Allow everything except socket(AF_UNIX,...): kernel returns EPERM for that one call.
        prog = (ins(0x20, 0, 0, 4) + ins(0x15, 1, 0, SECCOMP_ARCH) + ins(0x06, 0, 0, 0x7FFF0000)
                + ins(0x20, 0, 0, 0) + ins(0x15, 0, 3, SOCKET_NR) + ins(0x20, 0, 0, 16) + ins(0x15, 0, 1, 1)
                + ins(0x06, 0, 0, 0x00050001) + ins(0x06, 0, 0, 0x7FFF0000))
        buf = ctypes.create_string_buffer(prog)
        fprog = struct.pack("HxxxxxxP", len(prog) // 8, ctypes.addressof(buf))
        libc.prctl(38, 1, 0, 0, 0)
        if libc.prctl(22, 2, fprog) != 0:
            return NO(f"prctl(SECCOMP) failed: {errno_name()}", why="seccomp")
        try:
            socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            return NO("filter installed but AF_UNIX socket() still worked")
        except PermissionError:
            pass
        socket.socket(socket.AF_INET, socket.SOCK_STREAM).close()
        return OK("a worker can drop AF_UNIX/UDP/ptrace syscalls for itself")
    return in_child(child)


def check_userns():
    """Zero-capability route. Inside a fresh user namespace: write uid_map, make mount+pid+net namespaces, build a
    minimal root (tmpfs + read-only bind of /usr) and chroot into it. If this works with no capabilities at all,
    profile [U] can build every worker's isolation without privilege."""
    def child():
        uid, gid = os.getuid(), os.getgid()
        if not unshare(CLONE_NEWUSER):
            e = errno_name()
            if e == "EPERM" and status_field("Seccomp") == "2":
                why = "a seccomp filter is active (Docker's default profile blocks unshare); also check AppArmor"
            elif e in ("EINVAL", "ENOSPC"):
                why = "user namespaces are disabled or exhausted (user.max_user_namespaces)"
            else:
                why = None
            return NO(f"unshare(CLONE_NEWUSER): {e}", why=why)
        try:
            open("/proc/self/setgroups", "w").write("deny")
            open("/proc/self/uid_map", "w").write(f"0 {uid} 1")
            open("/proc/self/gid_map", "w").write(f"0 {gid} 1")
        except OSError as e:
            if read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns") == "1":
                why = "AppArmor restricts unprivileged user namespaces: kernel.apparmor_restrict_unprivileged_userns=1"
            else:
                why = apparmor_hint() or "the LSM or runtime refused the id mapping"
            return NO(f"writing uid_map: {e.strerror}", why=why)
        mapped = read("/proc/self/uid_map").split()
        if os.getuid() != 0 or not mapped:
            return NO(f"the uid map did not take effect (uid inside is {os.getuid()}, uid_map={mapped or 'empty'}); "
                      "a worker could not own files in its own namespace", why="this is typical when the launcher is already root: run this probe as the unprivileged user the launcher will run as")
        if not unshare(CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWNET):
            return NO(f"unshare(mount|pid|net) inside the user namespace: {errno_name()}")
        mount(None, "/", None, MS_REC | MS_PRIVATE)
        root = tempfile.mkdtemp(prefix="unsprobe")
        if not mount("tmpfs", root, "tmpfs", 0, "size=2m"):
            return NO(f"mounting tmpfs inside the user namespace: {errno_name()}", why=apparmor_hint())
        try:
            os.makedirs(root + "/usr")
        except OSError as e:
            return NO(f"creating directories in the worker's tmpfs root: {e.strerror}", why="id mapping problem")
        if not mount("/usr", root + "/usr", None, MS_BIND) or not mount(None, root + "/usr", None, MS_BIND | MS_REMOUNT | MS_RDONLY):
            return NO(f"bind-mounting /usr read-only inside the user namespace: {errno_name()}", why=apparmor_hint())
        try:
            os.chroot(root)
            os.chdir("/")
        except OSError as e:
            return NO(f"chroot inside the user namespace: {e.strerror}", why="no CAP_SYS_CHROOT in the user namespace" if e.errno == errno.EPERM else None)
        try:
            open("/usr/x", "w")
            return NO("the read-only /usr was writable")
        except OSError as e:
            if e.errno not in (errno.EROFS, errno.EACCES, errno.EPERM):
                return NO(f"unexpected error writing to the read-only /usr: {e.strerror}")
        return OK("zero-capability worker isolation works: user+mount+pid+net namespaces and a private minimal root. "
                  "(A worker in its own network namespace reaches the supervisor over an inherited socket, not a veth.)")
    return in_child(child)


def check_caps_namespaces():
    """Capability route: with CAP_SYS_ADMIN can we make mount/pid/net namespaces and mount a tmpfs?"""
    def child():
        if not unshare(CLONE_NEWNS):
            e = errno_name()
            return NO(f"unshare(CLONE_NEWNS): {e}", why="no CAP_SYS_ADMIN, or blocked by seccomp" if e == "EPERM" else e)
        if not mount(None, "/", None, MS_REC | MS_PRIVATE):
            return NO(f"making mounts private: {errno_name()}", why=apparmor_hint() or "no CAP_SYS_ADMIN")
        d = tempfile.mkdtemp(prefix="nsprobe")
        if not mount("tmpfs", d, "tmpfs", 0, "size=1m"):
            return NO(f"mount tmpfs: {errno_name()}", why=apparmor_hint() or "no CAP_SYS_ADMIN")
        return OK("can create private mount namespaces and mount filesystems")
    return in_child(child)


def check_pid_ns():
    def child():
        if not unshare(CLONE_NEWPID):
            return NO(f"unshare(CLONE_NEWPID): {errno_name()}")
        pid = os.fork()
        if pid == 0:
            os._exit(0 if os.getpid() == 1 else 3)
        _, st = os.waitpid(pid, 0)
        return OK("a worker can get its own pid namespace (sees only its own processes)") if os.WEXITSTATUS(st) == 0 else NO("child was not pid 1")
    return in_child(child)


def check_proc_view():
    """A worker in its own pid namespace needs a /proc that shows only its own processes. Mounting a fresh procfs is
    refused inside an unprivileged user namespace when the container masks parts of /proc (Docker does by default)."""
    def child():
        route = "capabilities"
        if os.getuid() != 0 or int(status_field("CapEff") or "0", 16) == 0:
            if not unshare(CLONE_NEWUSER):
                return UNKNOWN("no way to create a user namespace here; see the userns check")
            uid, gid = os.getuid(), os.getgid()
            try:
                open("/proc/self/setgroups", "w").write("deny")
                open("/proc/self/uid_map", "w").write(f"0 {uid} 1")
                open("/proc/self/gid_map", "w").write(f"0 {gid} 1")
            except OSError:
                return UNKNOWN("user namespace id mapping refused; see the userns check")
            route = "user namespace"
        if not unshare(CLONE_NEWNS | CLONE_NEWPID):
            return UNKNOWN(f"cannot create mount+pid namespaces ({errno_name()}); see the mount_ns/pid_ns checks")
        mount(None, "/", None, MS_REC | MS_PRIVATE)
        r, w = os.pipe()
        pid = os.fork()                                # first child is pid 1 of the new namespace
        if pid == 0:
            os.close(r)
            d = tempfile.mkdtemp(prefix="pv")
            if not mount("proc", d, "proc"):
                os.write(w, f"no:{errno_name()}".encode()); os._exit(0)
            n = len([x for x in os.listdir(d) if x.isdigit()])
            os.write(w, f"ok:{n}".encode()); os._exit(0)
        os.close(w); os.waitpid(pid, 0)
        res = os.read(r, 100).decode()
        masked = sum(1 for l in read("/proc/self/mountinfo").splitlines() if " /proc/" in l.split(" - ")[0])
        if res.startswith("ok:"):
            return OK(f"a fresh /proc works via the {route} route (the worker sees {res[3:]} process(es))")
        return NO(f"mounting a fresh /proc via the {route} route: {res[3:]}",
                  why=f"{masked} masked paths under /proc (Docker's default); the kernel refuses a fresh procfs that would reveal them. "
                      "Either run the container with --security-opt systempaths=unconfined, or give workers NO /proc "
                      "(then ps/top fail but most programs work), or skip the pid namespace" if masked else "no CAP_SYS_ADMIN")
    return in_child(child)


def check_net_ns():
    def child():
        if not unshare(CLONE_NEWNET):
            return NO(f"unshare(CLONE_NEWNET): {errno_name()}")
        try:
            socket.create_connection(("1.1.1.1", 443), timeout=1)
            return NO("new network namespace still reached the internet")
        except OSError as e:
            return OK(f"worker gets an isolated network namespace (internet unreachable: {e.strerror})")
    return in_child(child)


def check_veth():
    """To give a worker a path to the supervisor only, a veth pair is needed (CAP_NET_ADMIN)."""
    if not which("ip"):
        return UNKNOWN("the 'ip' tool is not installed; cannot test veth creation (not a denial)")

    def child():
        if not unshare(CLONE_NEWNET):
            return NO(f"unshare(CLONE_NEWNET): {errno_name()}")
        p = subprocess.run(["ip", "link", "add", "dprobe0", "type", "veth", "peer", "name", "dprobe1"], capture_output=True, text=True)
        if p.returncode == 0:
            return OK("can create veth pairs (a worker can reach the supervisor and nothing else)")
        msg = (p.stderr or p.stdout).strip().splitlines()[-1:] or [""]
        return NO(f"ip link add veth: {msg[0]}", why="no CAP_NET_ADMIN" if "ermitted" in msg[0] or "denied" in msg[0].lower() else None)
    return in_child(child)


def check_chroot_root():
    """Can a worker be given a minimal root (bind mounts + chroot)? pivot_root is reported separately."""
    def child():
        if not unshare(CLONE_NEWNS):
            return NO(f"unshare(CLONE_NEWNS): {errno_name()}")
        mount(None, "/", None, MS_REC | MS_PRIVATE)
        root = tempfile.mkdtemp(prefix="rootprobe")
        if not mount("tmpfs", root, "tmpfs", 0, "size=2m"):
            return NO(f"mount tmpfs: {errno_name()}", why=apparmor_hint())
        os.makedirs(root + "/usr")
        if not mount("/usr", root + "/usr", None, MS_BIND):
            return NO(f"bind mount /usr: {errno_name()}", why=apparmor_hint())
        if not mount(None, root + "/usr", None, MS_BIND | MS_REMOUNT | MS_RDONLY):
            return NO(f"remount read-only: {errno_name()}")
        try:
            os.chroot(root)
            os.chdir("/")
        except OSError as e:
            return NO(f"chroot: {e.strerror}", why="no CAP_SYS_CHROOT")
        try:
            os.listdir("/usr")
            open("/usr/x", "w")
            return NO("the bind-mounted /usr was writable")
        except OSError:
            pass
        return OK("a worker can be given a minimal root with read-only /usr (bind mounts + chroot)")
    return in_child(child)


def check_pivot_root():
    if not SYSCALL:
        return UNKNOWN("unsupported architecture")

    def child():
        if not unshare(CLONE_NEWNS):
            return NO(f"unshare(CLONE_NEWNS): {errno_name()}")
        mount(None, "/", None, MS_REC | MS_PRIVATE)
        root = tempfile.mkdtemp(prefix="pivotprobe")
        if not mount("tmpfs", root, "tmpfs", 0, "size=1m"):
            return NO(f"mount tmpfs: {errno_name()}", why=apparmor_hint())
        os.makedirs(root + "/old")
        os.chdir(root)
        if libc.syscall(SYSCALL["pivot_root"], b".", b"old") != 0:
            e = errno_name()
            return NO(f"pivot_root: {e}", why="Docker's default seccomp profile blocks pivot_root; chroot is an equivalent" if e == "EPERM" and status_field("Seccomp") == "2" else None)
        return OK("pivot_root works (a stronger root switch than chroot)")
    return in_child(child)


def check_cgroup_write():
    """Can we create per-user cgroups? (a) in the existing tree, (b) by mounting a fresh cgroup2."""
    base = "/sys/fs/cgroup"
    if not os.path.isdir(base):
        return NO("no cgroup filesystem mounted", why="no cgroup")
    opts = next((l.split()[3] for l in read("/proc/mounts").splitlines() if " /sys/fs/cgroup " in l), "")
    is_v2 = os.path.exists(base + "/cgroup.controllers")
    if not is_v2:
        return NO("cgroup v1 layout; only cgroup v2 is supported by drift's launcher", why="cgroup v1")
    controllers = read(base + "/cgroup.controllers").split()
    detail = f"controllers here: {' '.join(controllers) or 'none'}"
    # (a) existing mount
    if "rw" in opts.split(","):
        d = base + f"/dprobe-{os.getpid()}"
        try:
            os.mkdir(d)
            os.rmdir(d)
            return OK("the cgroup tree is writable; per-user cgroups can be created directly. " + detail)
        except OSError as e:
            ra = f"direct mkdir failed: {e.strerror}"
    else:
        ra = "mounted read-only"

    # (b) fresh cgroup2 mount in a private mount namespace
    def child():
        if not unshare(CLONE_NEWNS):
            return NO(f"{ra}; and cannot unshare a mount namespace to mount cgroup2 ourselves: {errno_name()}", why="no CAP_SYS_ADMIN")
        mount(None, "/", None, MS_REC | MS_PRIVATE)
        d = tempfile.mkdtemp(prefix="cgprobe")
        if not mount("none", d, "cgroup2"):
            return NO(f"{ra}; mounting a fresh cgroup2 failed: {errno_name()}", why=apparmor_hint() or "no CAP_SYS_ADMIN")
        try:
            os.mkdir(d + "/dprobe")
            os.rmdir(d + "/dprobe")
        except OSError as e:
            return NO(f"{ra}; fresh cgroup2 mounted but mkdir failed: {e.strerror}", why="not delegated to this container")
        return OK(f"{ra}, but a fresh cgroup2 mount is writable: per-user cgroups work. " + detail)
    return in_child(child)


def check_cgroup_limits():
    """--aggressive only: actually enforce memory.max on a throwaway cgroup. cgroup v2's "no internal processes" rule
    means controllers can only be enabled for children once the cgroup's own processes sit in a leaf, so the probe
    moves them into one first (inside its private mount namespace; the real tree is untouched by the move's undo)."""
    def child():
        if not unshare(CLONE_NEWNS):
            return NO(f"unshare: {errno_name()}")
        mount(None, "/", None, MS_REC | MS_PRIVATE)
        d = tempfile.mkdtemp(prefix="cglim")
        if not mount("none", d, "cgroup2"):
            return NO(f"mount cgroup2: {errno_name()}", why=apparmor_hint())
        procs = read(d + "/cgroup.procs").split()
        try:
            os.mkdir(d + "/dleaf")
            for pid in procs:
                try:
                    open(d + "/dleaf/cgroup.procs", "w").write(pid)
                except OSError:
                    pass                                   # a process that exited meanwhile
            open(d + "/cgroup.subtree_control", "w").write("+memory +pids")
            os.mkdir(d + "/dlim")
            open(d + "/dlim/memory.max", "w").write(str(24 << 20))
            open(d + "/dlim/pids.max", "w").write("8")
        except OSError as e:
            return NO(f"could not set limits: {e.strerror}", why="memory/pids controllers not delegated to this container")
        pid = os.fork()
        if pid == 0:
            open(d + "/dlim/cgroup.procs", "w").write(str(os.getpid()))
            try:
                bytearray(120 << 20)
                os._exit(0)
            except MemoryError:
                os._exit(2)
        _, st = os.waitpid(pid, 0)
        killed = os.WIFSIGNALED(st) or os.WEXITSTATUS(st) == 2
        # put everything back where it was, then remove what we made
        for pid_ in read(d + "/dleaf/cgroup.procs").split():
            try:
                open(d + "/cgroup.procs", "w").write(pid_)
            except OSError:
                pass
        for sub in ("dlim", "dleaf"):
            try:
                os.rmdir(f"{d}/{sub}")
            except OSError:
                pass
        if killed:
            return OK("memory.max is enforced: a 120 MB allocation under a 24 MB cap was killed")
        return NO("memory.max did not stop a 120 MB allocation", why="controller not enforcing")
    return in_child(child, timeout=15)


def check_setuid():
    """Can the launcher give a worker its own uid? Needs CAP_SETUID/SETGID (or root)."""
    def child():
        target = 41000 + (os.getpid() % 1000)
        try:
            os.setgroups([])
            os.setgid(target)
            os.setuid(target)
        except PermissionError:
            return NO("setuid/setgid to another uid: EPERM", why="no CAP_SETUID/CAP_SETGID")
        try:
            os.setuid(0)
            return NO("regained uid 0 after dropping")
        except PermissionError:
            return OK(f"a worker can run as its own uid (dropped to {target}, cannot return)")
    return in_child(child)


def check_signal_isolation():
    """With a distinct uid the supervisor cannot be signalled by a worker. Without one, can a sibling be signalled?"""
    def child():
        sib = os.fork()
        if sib == 0:
            time.sleep(3)
            os._exit(0)
        try:
            os.kill(sib, 0)
            same_uid_signal = True
        except PermissionError:
            same_uid_signal = False
        os.kill(sib, signal.SIGKILL)
        os.waitpid(sib, 0)
        return NO("processes of one uid can signal each other. Matters only if workers share the supervisor's uid: a distinct uid per worker, or Landlock signal scoping (kernel >= 6.12), closes it") if same_uid_signal else OK("same-uid signalling is blocked")
    return in_child(child)


def check_bounding_drop():
    """Can a worker's capabilities be dropped permanently (bounding set + no_new_privs)?
    PR_CAPBSET_READ=23, PR_CAPBSET_DROP=24. Dropping needs CAP_SETPCAP unless the set is already empty."""
    def child():
        if libc.prctl(38, 1, 0, 0, 0) != 0:
            return NO(f"PR_SET_NO_NEW_PRIVS: {errno_name()}")
        before = int(status_field("CapBnd") or "0", 16)
        dropped = 0
        for cap in range(0, 41):
            if libc.prctl(23, cap, 0, 0, 0) == 1 and libc.prctl(24, cap, 0, 0, 0) == 0:
                dropped += 1
        left = int(status_field("CapBnd") or "0", 16)
        if left != 0:
            return NO(f"could not clear the bounding set (mask {left:#x} remains)", why="no CAP_SETPCAP")
        how = f"cleared {dropped} capabilities" if before else "already empty in this container"
        return OK(f"bounding set {how}; no_new_privs set: a setuid binary cannot regain privilege")
    return in_child(child)


def check_rlimits():
    def child():
        try:
            resource.setrlimit(resource.RLIMIT_NPROC, (30, 30))
            resource.setrlimit(resource.RLIMIT_AS, (256 << 20, 256 << 20))
        except (ValueError, OSError) as e:
            return NO(f"setrlimit: {e}")
        return OK("RLIMIT_NPROC / RLIMIT_AS can be set per worker (only meaningful with a distinct uid per worker; RLIMIT_AS limits address space, not resident memory)")
    return in_child(child)


def check_loop_quota():
    loops = [n for n in os.listdir("/dev") if n.startswith("loop")] if os.path.isdir("/dev") else []
    if "loop-control" in loops or any(n.startswith("loop") and n[4:].isdigit() for n in loops):
        return OK(f"loop devices present ({len(loops)} nodes): a size-limited ext4 image per user is possible if mount is permitted")
    return NO("no /dev/loop* devices: real per-user disk quotas need operator-provided volumes; a size-limited tmpfs per user (RAM-backed) is the fallback", why="no loop devices")


def check_fresh_proc_exposure():
    """Does the capability set let a compromised launcher reach host-global sysctls by mounting a fresh /proc?
    Opens each knob O_WRONLY and immediately closes it. Nothing is written."""
    def child():
        if not unshare(CLONE_NEWNS):
            return UNKNOWN("cannot create a mount namespace here, so this exposure does not apply to this process")
        mount(None, "/", None, MS_REC | MS_PRIVATE)
        d = tempfile.mkdtemp(prefix="procprobe")
        if not mount("proc", d, "proc"):
            return UNKNOWN("cannot mount a fresh /proc here, so this exposure does not apply")
        hits = []
        for knob in ("core_pattern", "modprobe"):
            try:
                os.close(os.open(f"{d}/sys/kernel/{knob}", os.O_WRONLY))
                hits.append(knob)
            except OSError:
                pass
        if hits:
            return NO("a process with these capabilities can mount a fresh /proc and open host-global knobs for writing "
                      f"({', '.join(hits)}). Treat the launcher as host-equivalent.", why="exposure")
        return OK("a fresh /proc does not expose writable host sysctls")
    return in_child(child)


# ----------------------------------------------------------------------------------------------- verdict
def run_checks(aggressive):
    names = [
        ("landlock", check_landlock), ("seccomp_self", check_seccomp_self), ("userns", check_userns),
        ("mount_ns", check_caps_namespaces), ("pid_ns", check_pid_ns), ("proc_view", check_proc_view), ("net_ns", check_net_ns), ("veth", check_veth),
        ("chroot_root", check_chroot_root), ("pivot_root", check_pivot_root), ("cgroup_write", check_cgroup_write),
        ("setuid", check_setuid), ("bounding_drop", check_bounding_drop), ("signal_isolation", check_signal_isolation),
        ("rlimits", check_rlimits), ("loop_quota", check_loop_quota), ("fresh_proc_exposure", check_fresh_proc_exposure),
    ]
    results = {n: f() for n, f in names}
    if aggressive:
        results["cgroup_limits"] = check_cgroup_limits() if results["cgroup_write"].state == "ok" else UNKNOWN("skipped: cgroups are not writable here")
    return results


def decide(f, c):
    """Levels (higher = more of the isolation a container-per-user would give):
         0  nothing: workers cannot be confined
         1  self-confinement: Landlock + seccomp (files, TCP, syscalls); same kernel view, no namespaces
         2  per-user namespaces (private root, own pid and network namespace) but no per-user cgroup limits
         3  per-user namespaces AND per-user cgroup limits
       A launcher PROFILE is a way of building the namespaces:
         U  zero capabilities, user namespaces        P  capability launcher (SYS_ADMIN & co), separate process
         L  no launcher at all: each worker confines itself"""
    ok = lambda k: c[k].state == "ok"
    usable = lambda k: c[k].state in ("ok", "unknown")          # unknown = could not be tried, not a refusal
    profiles = []
    if ok("userns"):
        profiles.append(("U", "zero-capability user-namespace launcher",
                         "no capabilities needed; each worker is built inside its own user+mount+pid+net namespaces"))
    if ok("mount_ns") and ok("pid_ns") and ok("net_ns") and (ok("chroot_root") or ok("pivot_root")) \
            and ok("setuid") and ok("bounding_drop") and usable("veth"):
        note = "" if ok("veth") else " (veth creation not verified: install iproute2 and re-run)"
        profiles.append(("P", "capability launcher (a separate process in its own pid+mount namespaces)",
                         "SYS_ADMIN/NET_ADMIN/SETUID/SETGID/KILL/CHOWN/SYS_CHROOT/SETPCAP held by a tiny launcher only" + note))
    if ok("landlock") and ok("seccomp_self"):
        profiles.append(("L", "self-confinement (Landlock + seccomp), no namespaces",
                         "each worker confines itself; no privilege needed"))
    namespaced = any(p[0] in ("U", "P") for p in profiles)
    limited = ok("cgroup_write")
    if namespaced and limited and ok("landlock"):
        level, name = 3, "STRONG: per-user namespaces and per-user cgroup limits"
    elif namespaced:
        level, name = 2, "GOOD: per-user namespaces; no per-user CPU/memory cap"
    elif any(p[0] == "L" for p in profiles):
        level, name = 1, "BASIC: self-confinement only (files, TCP, syscalls); no namespaces, no per-user cgroups"
    else:
        level, name = 0, "NONE: workers cannot be confined in this environment; do not host untrusted users"
    return level, name, profiles, (profiles[0][0] if profiles else None)


def restriction_plan(f, c, level, primary):
    """The ordered list of restrictions `drift worker` should apply, given what this environment allows."""
    ok = lambda k: c[k].state == "ok"
    plan = []
    if ok("setuid"):
        plan.append(("own uid + gid per worker, supplementary groups cleared", "setuid"))
    if ok("bounding_drop"):
        plan.append(("drop the capability bounding set and set no_new_privs BEFORE exec (a uid change alone leaves setuid-root binaries able to regain root)", "bounding_drop"))
    if primary in ("U", "P"):
        plan.append(("private mount namespace with a minimal root: read-only /usr, the worker's own volume, a size-limited /tmp, null/zero/urandom only; no other users' data, no supervisor files", "chroot_root"))
        plan.append(("own pid namespace (the worker sees only its own processes)", "pid_ns"))
        plan.append(("own network namespace: reach the supervisor only; no internet, no loopback services, no UDP", "net_ns"))
    if ok("landlock"):
        plan.append(("Landlock: write only inside the worker's volume; TCP connect only to the supervisor's port" + ("" if "TCP" in c["landlock"].detail else " (file rules only on this kernel)"), "landlock"))
    if ok("seccomp_self"):
        plan.append(("seccomp: no ptrace / process_vm_*; no AF_UNIX, AF_NETLINK, AF_PACKET, UDP or raw sockets", "seccomp_self"))
    if ok("cgroup_write"):
        plan.append(("per-user cgroup: memory.max, pids.max, cpu.max", "cgroup_write"))
    elif ok("rlimits") and ok("setuid"):
        plan.append(("per-uid RLIMIT_NPROC and RLIMIT_AS as a partial substitute for cgroups (virtual memory only)", "rlimits"))
    return plan


def gaps(f, c, level):
    ok = lambda k: c[k].state == "ok"
    g = []
    if not ok("cgroup_write"):
        g.append("No per-user CPU or resident-memory cap: one user can exhaust the container and take the supervisor down with it. Size the container for the worst user, or provide one container per user.")
    if not ok("loop_quota"):
        g.append("No real per-user disk quota. Provide one size-limited volume per user from outside, or accept a RAM-backed tmpfs limit.")
    if not ok("signal_isolation") and not ok("setuid"):
        g.append("A compromised worker can signal the supervisor and other workers (same uid, no Landlock scoping).")
    if not (ok("net_ns") and ok("veth")):
        g.append("No per-worker network namespace: workers share the container's network. Rely on Landlock TCP rules (kernel >= 6.7) to restrict connects; UDP is blocked only by seccomp.")
    if ok("pid_ns") and c["proc_view"].state == "no":
        g.append("A worker in its own pid namespace cannot get a matching /proc here (" + (c["proc_view"].why or "refused") + "). Give workers no /proc, or run with systempaths=unconfined; otherwise /proc shows the container's processes.")
    if not ok("userns") and not ok("mount_ns"):
        g.append("No mount namespaces: workers cannot be given a private root; filesystem isolation relies on Landlock alone.")
    g.append("All workers share one kernel. A kernel bug in a permitted syscall escapes to container root. Prefer a container per user if your platform can provide it.")
    if c["fresh_proc_exposure"].state == "no":
        g.append("The capability set needed for the P profile lets its holder reach host-global sysctls via a fresh /proc. The launcher must be tiny, in its own pid+mount namespaces, and accept only a fixed command set.")
    return g


def policy_fragment(level, c):
    """Compensating policy: the weaker the environment, the less the agent is allowed to do."""
    ok = lambda k: c[k].state == "ok"
    pol = {"disabled_tools": ["delegate", "delegation_check"], "allow_always": False,
           "permitted_modes": ["enforce", "ask", "plan"], "disable_shell_escape": True}
    notes = ["delegate is always disabled: a delegated sub-agent can take a more permissive mode than its parent (see the design document, 8.1)."]
    if level <= 1:
        pol["permitted_modes"] = ["enforce", "plan"]
        pol["critical_patterns"] = ["shell:exec:*", "fs:write:*", "http:fetch:*"]
        notes.append("level <= 1: no namespaces, so every shell/file-write/fetch needs a fresh approval and `ask` mode is not offered.")
    if level == 0:
        pol["disabled_tools"] += ["shell_exec", "script_exec", "web_download", "web_crawl", "schedule_wakeup"]
        notes.append("level 0: the agent gets read-only tools only. Do not host untrusted users here.")
    if not ok("cgroup_write"):
        pol["max_pending_wakeups"] = 3
        pol["min_recurring_wakeup_seconds"] = 900
        notes.append("no cgroup limits: wakeups are tightened (max 3 pending, recurring >= 15 min) because a held-open container cannot be capped per user.")
    return pol, notes


# ----------------------------------------------------------------------------------------------- output
SYMBOL = {"ok": "✔", "no": "✘", "unknown": "?"}
DESC = {
    "landlock": "Landlock self-confinement (files + TCP)", "seccomp_self": "worker can install its own seccomp filter",
    "userns": "user namespaces without capabilities", "mount_ns": "mount namespaces + mounts (needs CAP_SYS_ADMIN)",
    "pid_ns": "pid namespace", "proc_view": "a /proc that shows only the worker's own processes", "net_ns": "network namespace", "veth": "veth to supervisor (needs CAP_NET_ADMIN)",
    "chroot_root": "minimal root via bind mounts + chroot", "pivot_root": "pivot_root (optional)",
    "cgroup_write": "per-user cgroups (memory/pids/cpu)", "setuid": "distinct uid per worker (needs CAP_SETUID/SETGID)",
    "bounding_drop": "drop capability bounding set + no_new_privs", "signal_isolation": "workers cannot signal each other / the supervisor",
    "rlimits": "per-worker RLIMIT_NPROC / RLIMIT_AS", "loop_quota": "size-limited disk image per user (loop devices)",
    "fresh_proc_exposure": "launcher cannot reach host sysctls via a fresh /proc", "cgroup_limits": "cgroup memory limit actually enforced",
}


def report(f, c, level, name, profiles, primary, plan, g, pol, notes, brief):
    out = []
    p = out.append
    p(f"drift isolation probe — kernel {f['kernel']} {f['arch']} — uid {f['uid']} — {'container' if f['in_container'] else 'not obviously a container'}")
    p(f"  capabilities: {', '.join(f['capabilities_effective']) or 'none of the relevant ones'}   no_new_privs={f['no_new_privs']}   seccomp={f['seccomp_mode']}   AppArmor={f['apparmor_label'] or 'n/a'}")
    sc = f["sysctl"]
    p(f"  sysctl: apparmor_restrict_unprivileged_userns={sc['apparmor_restrict_unprivileged_userns']}  max_user_namespaces={sc['max_user_namespaces']}  yama_ptrace_scope={sc['yama_ptrace_scope']}")
    p("")
    p("LAYERS (each was attempted, not inferred)")
    for k, r in c.items():
        if brief:
            p(f"  {SYMBOL[r.state]} {k:20s} {r.detail[:90]}")
        else:
            p(f"  {SYMBOL[r.state]} {DESC.get(k, k)}")
            if r.detail:
                p(f"      {r.detail}")
            if r.why:
                p(f"      why: {r.why}")
    p("")
    p(f"ISOLATION LEVEL {level}: {name}")
    if profiles:
        p("  usable launcher profiles (best first):")
        for code, title, how in profiles:
            p(f"    [{code}] {title} — {how}")
    else:
        p("  no launcher profile is usable here.")
    if brief:
        return "\n".join(out)
    p("")
    p("RESTRICTIONS `drift worker` SHOULD APPLY HERE (in order)")
    for i, (what, _) in enumerate(plan, 1):
        p(f"  {i}. {what}")
    p("")
    p("GAPS THAT REMAIN")
    for line in g:
        p(f"  - {line}")
    p("")
    p("COMPENSATING POLICY (restrict the agent where the environment cannot)")
    for line in json.dumps(pol, indent=2).splitlines():
        p("  " + line)
    for n in notes:
        p(f"  * {n}")
    p("")
    p("HOW TO RAISE THE LEVEL")
    hints = []
    if c["userns"].state == "no" and "AppArmor restricts unprivileged user namespaces" in (c["userns"].why or ""):
        hints.append("Set kernel.apparmor_restrict_unprivileged_userns=0 on the HOST (or ship an AppArmor profile that allows userns for drift): enables the zero-capability profile [U].")
    if c["mount_ns"].state == "no" and f["apparmor_label"] and "unconfined" not in f["apparmor_label"]:
        hints.append("Run the container with --security-opt apparmor=unconfined (or a custom profile that permits mount/unshare): the default 'docker-default' profile refuses all mounts even with CAP_SYS_ADMIN.")
    if c["mount_ns"].state == "no" and "sys_admin" not in f["capabilities_effective"] and c["userns"].state != "ok":
        hints.append("Add CAP_SYS_ADMIN (plus NET_ADMIN, SETUID, SETGID, KILL, CHOWN, SYS_CHROOT, SETPCAP) to the container for the launcher process only: enables profile [P].")
    if c["landlock"].state == "ok" and "no TCP" in c["landlock"].detail:
        hints.append("Kernel >= 6.7 adds Landlock TCP rules; >= 6.12 adds signal scoping.")
    if c["cgroup_write"].state != "ok":
        hints.append("Per-user CPU/memory needs a writable cgroup2 (CAP_SYS_ADMIN, or an operator-delegated subtree); otherwise run one container per user.")
    for h in hints or ["Nothing further is needed to reach the best level this kernel supports."]:
        p(f"  - {h}")
    return "\n".join(out)


def main():
    ap = argparse.ArgumentParser(description="Detect how strongly drift can isolate an agent worker in this environment.")
    ap.add_argument("--json", action="store_true"); ap.add_argument("--brief", action="store_true")
    ap.add_argument("--aggressive", action="store_true", help="also enforce a memory limit on a throwaway cgroup (needs a writable cgroup2)")
    ap.add_argument("--require", type=int, metavar="N", help="exit 1 if the isolation level is below N")
    a = ap.parse_args()
    if sys.platform != "linux":
        print("this probe supports Linux only", file=sys.stderr)
        return 2
    _TMP_BEFORE.update(os.listdir(tempfile.gettempdir()))
    f = facts()
    try:
        c = run_checks(a.aggressive)
    finally:
        _cleanup_tmp()
    level, name, profiles, primary = decide(f, c)
    plan = restriction_plan(f, c, level, primary)
    g = gaps(f, c, level)
    pol, notes = policy_fragment(level, c)
    if a.json:
        print(json.dumps({"facts": f, "checks": {k: v.as_dict() for k, v in c.items()}, "level": level, "level_name": name,
                          "profiles": [{"code": p, "title": t, "how": h} for p, t, h in profiles], "primary_profile": primary,
                          "worker_restrictions": [w for w, _ in plan], "gaps": g, "policy": pol, "policy_notes": notes}, indent=2))
    else:
        print(report(f, c, level, name, profiles, primary, plan, g, pol, notes, a.brief))
    if a.require is not None and level < a.require:
        print(f"\nrequired isolation level {a.require} not met (got {level})", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
