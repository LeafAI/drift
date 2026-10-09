# Probe: does Landlock confine an UNPRIVILEGED process inside an ordinary container?
# Run as a normal user (not root) in a container with python3. Forks a child that applies a Landlock
# ruleset (files: read+write only under ALLOWED; network: TCP connect only to port 18080) and then tries things.
import ctypes, os, socket, struct, sys, errno
libc = ctypes.CDLL(None, use_errno=True)
SYS_create, SYS_add, SYS_restrict = 444, 445, 446   # same numbers on x86_64 and arm64
FS_READ = 1<<2 | 1<<0 | 1<<3      # READ_FILE | EXECUTE | READ_DIR  (bits: EXECUTE=0, WRITE_FILE=1, READ_FILE=2, READ_DIR=3)
FS_WRITE = (1<<1)|(1<<4)|(1<<5)|(1<<6)|(1<<7)|(1<<8)|(1<<9)|(1<<10)|(1<<11)|(1<<12)   # write, remove dir/file, make *
ALL_FS = FS_READ | FS_WRITE | (1<<13) | (1<<14)       # + REFER, TRUNCATE (ABI>=2,3)
NET_BIND, NET_CONNECT = 1<<0, 1<<1                    # ABI 4

def confine(read_write_dir, read_only_dirs, connect_port):
    attr = struct.pack("QQ", ALL_FS, NET_BIND | NET_CONNECT)         # handled_access_fs, handled_access_net
    fd = libc.syscall(SYS_create, attr, len(attr), 0)
    assert fd >= 0, f"create_ruleset failed errno={ctypes.get_errno()}"
    def path_rule(path, access):
        pfd = os.open(path, os.O_PATH)
        rule = struct.pack("Qi", access, pfd)   # path_beneath: allowed_access(u64), parent_fd(i32) (packed)
        r = libc.syscall(SYS_add, fd, 1, rule, 0); os.close(pfd)
        assert r == 0, f"add_rule {path} errno={ctypes.get_errno()}"
    for d in read_only_dirs: path_rule(d, FS_READ)
    path_rule(read_write_dir, FS_READ | FS_WRITE)
    netrule = struct.pack("QQ", NET_CONNECT, connect_port)            # net_port: allowed_access, port
    assert libc.syscall(SYS_add, fd, 2, netrule, 0) == 0, f"add net rule errno={ctypes.get_errno()}"
    assert libc.prctl(38, 1, 0, 0, 0) == 0                            # PR_SET_NO_NEW_PRIVS
    assert libc.syscall(SYS_restrict, fd, 0) == 0, f"restrict_self errno={ctypes.get_errno()}"

def attempt(label, fn):
    sys.stdout.flush()
    try: fn(); res = "ALLOWED"
    except Exception as e: res = f"blocked ({e.__class__.__name__}: {getattr(e,'strerror',e)})"
    print(f"  {label:58s} {res}", flush=True)

work = "/tmp/work_alice"; other = "/tmp/work_bob"
os.makedirs(work, exist_ok=True); os.makedirs(other, exist_ok=True)
open(other + "/secret", "w").write("bob\n"); os.chmod(other, 0o755); os.chmod(other + "/secret", 0o644)   # world-readable on purpose

sys.stdout.reconfigure(line_buffering=True)
print("BEFORE confinement (plain unix permissions only; the 'other' dir is world-readable on purpose):")
attempt("read /tmp/work_bob/secret", lambda: open(other + "/secret").read())
attempt("connect to 127.0.0.1:18081", lambda: socket.create_connection(("127.0.0.1", 18081), timeout=1))

pid = os.fork()
if pid == 0:
    confine(work, ["/usr", "/lib", "/bin", "/etc"], 18080)
    print("AFTER Landlock (rw only in /tmp/work_alice; TCP connect only to :18080):")
    attempt("write inside the allowed dir",              lambda: open(work + "/ok", "w").write("x"))
    attempt("read /tmp/work_bob/secret (world-readable)", lambda: open(other + "/secret").read())
    attempt("write /tmp/escape",                          lambda: open("/tmp/escape", "w").write("x"))
    attempt("read /etc/passwd (granted read-only)",       lambda: open("/etc/passwd").read())
    attempt("write /etc/x",                               lambda: open("/etc/x", "w").write("x"))
    attempt("connect to the allowed port 127.0.0.1:18080", lambda: socket.create_connection(("127.0.0.1", 18080), timeout=1))
    attempt("connect to another port 127.0.0.1:18081",     lambda: socket.create_connection(("127.0.0.1", 18081), timeout=1))
    attempt("connect to the internet 1.1.1.1:443",         lambda: socket.create_connection(("1.1.1.1", 443), timeout=2))
    attempt("bind a listening port",                       lambda: socket.socket().bind(("127.0.0.1", 18082)))
    attempt("undo it: restrict_self is irreversible; re-open a denied path", lambda: open(other + "/secret").read())
    sys.stdout.flush()
    os._exit(0)
os.waitpid(pid, 0)

# ---- second half: what Landlock ABI 4 does NOT cover (UDP, unix sockets) -------------------------------------
import socket as _s
srv = _s.socket(_s.AF_UNIX, _s.SOCK_STREAM); sockpath = "/tmp/probe.sock"
try: os.unlink(sockpath)
except FileNotFoundError: pass
srv.bind(sockpath); os.chmod(sockpath, 0o777); srv.listen(1)
pid = os.fork()
if pid == 0:
    confine(work, ["/usr", "/lib", "/bin", "/etc"], 18080)
    print("AFTER Landlock, the cases ABI 4 documents as not handled:", flush=True)
    def udp():
        u = _s.socket(_s.AF_INET, _s.SOCK_DGRAM); u.sendto(b"x", ("1.1.1.1", 53))
    attempt("send a UDP datagram to 1.1.1.1:53",             udp)
    def uds():
        c = _s.socket(_s.AF_UNIX, _s.SOCK_STREAM); c.connect(sockpath)
    attempt("connect to a world-writable unix socket in /tmp", uds)
    os._exit(0)
os.waitpid(pid, 0)
