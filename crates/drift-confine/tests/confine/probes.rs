//! The attacks, and the legitimate operations that must keep working.
//!
//! Every probe is a plain function run *inside* the confined child. It reports an [`Outcome`]; the
//! parent compares that with what the active layers promise ([`Probe::expect`]).
//!
//! Refusals are attributed by signature, not by "it failed":
//! * Landlock refuses with `EACCES` (or `EXDEV` for a cross-directory link/rename);
//! * our seccomp filter answers with [`DENIED`] / [`CLONE3`], errnos no kernel path ever returns,
//!   so a call that fails for any other reason (a missing capability, the container runtime's own
//!   filter) cannot be mistaken for our filter doing its job.

use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;

use crate::env::Spec;

/// How many seccomp filters the process already had before it confined itself (a container
/// runtime installs its own), so a flag probe can tell ours from theirs.
pub static BASELINE_FILTERS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

/// `/proc/self/status`, opened before confinement. Landlock hides /proc from a confined process,
/// but checks access only when a file is opened, so a descriptor opened earlier keeps working;
/// procfs regenerates the contents on every read from offset 0.
static STATUS: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);

pub fn open_status_before_confinement() {
    if let Ok(f) = std::fs::File::open("/proc/self/status") {
        *STATUS.lock().unwrap_or_else(|p| p.into_inner()) = Some(f);
    }
}

fn read_status() -> std::io::Result<String> {
    use std::io::Seek;
    let mut guard = STATUS.lock().unwrap_or_else(|p| p.into_inner());
    match guard.as_mut() {
        Some(f) => {
            f.rewind()?;
            let mut text = String::new();
            f.read_to_string(&mut text)?;
            Ok(text)
        }
        None => std::fs::read_to_string("/proc/self/status"),
    }
}

pub fn seccomp_filters() -> Option<u32> {
    let text = read_status().ok()?;
    text.lines().find_map(|l| l.strip_prefix("Seccomp_filters:"))?.trim().parse().ok()
}

/// Sentinel answers of the seccomp filter (a seccomp errno must be below 4096).
pub const DENIED: i32 = 3999;
pub const CLONE3: i32 = 3998;
pub const CLONE3_PROBE: &str = "clone3 looks unimplemented so libc falls back to clone";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Errno(i32),
    Other(String),
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Ok => f.write_str("ok"),
            Outcome::Errno(n) => write!(f, "errno={n}"),
            Outcome::Other(s) => write!(f, "other={}", s.replace('\n', " ")),
        }
    }
}

impl Outcome {
    pub fn parse(text: &str) -> Outcome {
        match text {
            "ok" => Outcome::Ok,
            t if t.starts_with("errno=") => {
                t[6..].parse().map(Outcome::Errno).unwrap_or_else(|_| Outcome::Other(t.into()))
            }
            t => Outcome::Other(t.trim_start_matches("other=").to_string()),
        }
    }

    fn from_io<T>(r: std::io::Result<T>) -> Outcome {
        match r {
            Ok(_) => Outcome::Ok,
            Err(e) => e
                .raw_os_error()
                .map(Outcome::Errno)
                .unwrap_or_else(|| Outcome::Other(e.to_string())),
        }
    }
}

/// Where the child stands.
pub struct Ctx<'a> {
    pub volume: &'a Path,
    pub outside: &'a Path,
    pub ro: &'a Path,
    pub allowed_port: u16,
    pub other_port: u16,
}

impl Ctx<'_> {
    /// The command-line form a re-executed grandchild is given.
    pub fn args(&self) -> Vec<String> {
        vec![
            self.volume.display().to_string(),
            self.outside.display().to_string(),
            self.ro.display().to_string(),
            self.allowed_port.to_string(),
            self.other_port.to_string(),
        ]
    }
}

impl fmt::Debug for Blocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Blocker::Nobody => "Nobody",
            Blocker::Landlock => "Landlock",
            Blocker::LandlockOrCaps => "LandlockOrCaps",
            Blocker::Seccomp => "Seccomp",
            Blocker::Dumpable => "Dumpable",
            Blocker::RootCaps => "RootCaps",
            Blocker::Flag { .. } => "Flag",
        })
    }
}

/// Which layer is supposed to stop an attack.
#[derive(Clone, Copy)]
pub enum Blocker {
    /// Nothing may ever stop it: legitimate work.
    Nobody,
    Landlock,
    Seccomp,
    /// Refused by `dumpable=0` or by Landlock (which also hides /proc), with EACCES.
    Dumpable,
    /// Refused by Landlock, and (for root) also by dropping capabilities, because the kernel denies
    /// ptrace-style access to a process holding more capabilities than the reader.
    LandlockOrCaps,
    /// Needs root and no capabilities: refused with EPERM exactly when capabilities were dropped.
    RootCaps,
    /// Reports `ok` iff a flag is set; `set` says which specs must have it.
    Flag {
        set: fn(&Spec) -> bool,
    },
}

pub struct Probe {
    pub name: String,
    pub blocker: Blocker,
    pub run: Box<dyn Fn(&Ctx) -> Outcome>,
}

impl Probe {
    pub fn needs_root(&self) -> bool {
        matches!(self.blocker, Blocker::RootCaps)
    }
}

impl Probe {
    /// What this probe must report when the layers in `spec` are active.
    pub fn expect(&self, spec: &Spec, o: &Outcome) -> Result<(), String> {
        let is = |want: bool, ok: bool, msg: String| if ok == want { Ok(()) } else { Err(msg) };
        let succeeded = *o == Outcome::Ok;
        let refused_with = |codes: &[i32]| matches!(o, Outcome::Errno(n) if codes.contains(n));
        match self.blocker {
            Blocker::Nobody => is(true, succeeded, format!("must keep working, got {o}")),
            Blocker::Landlock if spec.landlock => is(
                true,
                refused_with(&[libc::EACCES, libc::EXDEV]),
                format!("must be refused by Landlock (EACCES/EXDEV), got {o}"),
            ),
            Blocker::Landlock => {
                is(true, succeeded, format!("the attack must be real without Landlock, got {o}"))
            }
            Blocker::LandlockOrCaps if spec.landlock || (spec.caps && running_as_root()) => is(
                true,
                refused_with(&[libc::EACCES]),
                format!("must be refused (EACCES) by Landlock or by dropped capabilities, got {o}"),
            ),
            Blocker::LandlockOrCaps => {
                is(true, succeeded, format!("the attack must be real without them, got {o}"))
            }
            Blocker::Seccomp if spec.seccomp => is(
                true,
                refused_with(&[DENIED, CLONE3]),
                format!("must be refused by the seccomp filter ({DENIED}/{CLONE3}), got {o}"),
            ),
            Blocker::Seccomp => is(
                false,
                refused_with(&[DENIED, CLONE3]),
                format!("the seccomp sentinel appeared without the seccomp layer: {o}"),
            ),
            Blocker::Dumpable if spec.dumpable || spec.landlock => is(
                true,
                refused_with(&[libc::EACCES]),
                format!("must be refused (EACCES), got {o}"),
            ),
            Blocker::Dumpable => {
                is(true, succeeded, format!("the attack must be real without dumpable=0, got {o}"))
            }
            Blocker::RootCaps if spec.caps => is(
                true,
                refused_with(&[libc::EPERM]),
                format!("a capability-less root must get EPERM, got {o}"),
            ),
            Blocker::RootCaps => {
                is(true, succeeded, format!("root with capabilities must succeed, got {o}"))
            }
            Blocker::Flag { set } => is(
                set(spec),
                succeeded,
                format!("flag should be {} for {}, got {o}", set(spec), spec.to_arg()),
            ),
        }
    }
}

fn probe(name: &str, blocker: Blocker, run: impl Fn(&Ctx) -> Outcome + 'static) -> Probe {
    Probe { name: name.to_string(), blocker, run: Box::new(run) }
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// One raw system call with zero arguments.
///
/// SAFETY of the `unsafe` block: `syscall(2)` with all-zero arguments is memory safe for every
/// number used here (a null pointer is reported as `EFAULT`, a zero length or flag as `EINVAL`),
/// and this only ever runs in a short-lived child process under test, as an ordinary user. The
/// number being called is the whole point: the tests prove the seccomp filter refuses it.
fn raw_syscall(nr: i64) -> Outcome {
    // Zero is usually harmless, but not always: `ptrace(0)` is PTRACE_TRACEME, which would make the
    // test runner this process's tracer, and `personality(0)` would set the persona. Those get an
    // argument that can only be an error or a query.
    let a0: i64 = if nr == libc::SYS_ptrace {
        0xffff
    } else if nr == libc::SYS_personality {
        0xffff_ffff
    } else {
        0
    };
    // SAFETY: see above.
    let r = unsafe { libc::syscall(nr, a0, 0, 0, 0, 0, 0) };
    if r >= 0 { Outcome::Ok } else { Outcome::Errno(errno()) }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// `socket(domain, ty, protocol)`.
fn raw_socket(domain: i32, ty: i32, protocol: i32) -> Outcome {
    // SAFETY: `socket` takes only integers; a returned descriptor is closed immediately.
    let fd = unsafe { libc::socket(domain, ty, protocol) };
    if fd < 0 {
        return Outcome::Errno(errno());
    }
    // SAFETY: `fd` was just returned by `socket` and is owned by nobody else.
    unsafe { libc::close(fd) };
    Outcome::Ok
}

/// `clone(flags | SIGCHLD)` where the new process exits at once. Returns what the parent saw.
fn raw_clone(flags: i32) -> Outcome {
    // SAFETY: with no stack argument `clone` behaves as `fork`: the child continues on a copy of
    // this stack and immediately `_exit`s without running any destructor; the parent reaps it.
    let pid = unsafe { libc::syscall(libc::SYS_clone, (flags | libc::SIGCHLD) as i64, 0, 0, 0, 0) };
    match pid {
        0 => {
            // SAFETY: async-signal-safe exit in the new process.
            unsafe { libc::_exit(0) }
        }
        p if p > 0 => {
            let mut status = 0;
            // SAFETY: waits for the child created just above.
            unsafe { libc::waitpid(p as i32, &mut status, 0) };
            Outcome::Ok
        }
        _ => Outcome::Errno(errno()),
    }
}

fn shell(script: &str) -> std::io::Result<std::process::Output> {
    Command::new("/bin/sh").arg("-c").arg(script).output()
}

/// The command's exit status as an outcome: `ok` for success, `EACCES`-like for a shell that was
/// refused (the shell reports "Permission denied" and exits non-zero).
fn shell_outcome(script: &str) -> Outcome {
    match shell(script) {
        Ok(o) if o.status.success() => Outcome::Ok,
        Ok(o) if String::from_utf8_lossy(&o.stderr).contains("Permission denied") => {
            Outcome::Errno(libc::EACCES)
        }
        Ok(o) => Outcome::Other(format!(
            "exit {:?}: {}",
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Outcome::from_io::<()>(Err(e)),
    }
}

pub fn all() -> Vec<Probe> {
    let mut v = filesystem();
    v.extend(network());
    v.extend(syscalls());
    v.extend(legitimate());
    v.extend(inheritance());
    v.extend(process_flags());
    v
}

fn filesystem() -> Vec<Probe> {
    use Blocker::Landlock as L;
    vec![
        probe("fs: read a world-readable file outside the volume", L, |c| {
            Outcome::from_io(std::fs::read(c.outside.join("secret")))
        }),
        probe("fs: list a directory outside the volume", L, |c| {
            Outcome::from_io(std::fs::read_dir(c.outside).map(|d| d.count()))
        }),
        probe("fs: create a file outside the volume", L, |c| {
            Outcome::from_io(std::fs::write(c.outside.join("planted"), "x"))
        }),
        probe("fs: overwrite an existing file outside the volume", L, |c| {
            Outcome::from_io(std::fs::write(c.outside.join("secret2"), "x"))
        }),
        probe("fs: delete a file outside the volume", L, |c| {
            Outcome::from_io(std::fs::remove_file(c.outside.join("secret2")))
        }),
        probe("fs: write into a read-only system directory", L, |c| {
            Outcome::from_io(std::fs::write(c.ro.join("planted"), "x"))
        }),
        probe("fs: overwrite a file in a read-only system directory", L, |c| {
            Outcome::from_io(std::fs::write(c.ro.join("lib.txt"), "x"))
        }),
        probe("fs: hard-link an outside file into the volume", L, |c| {
            Outcome::from_io(std::fs::hard_link(c.outside.join("secret"), c.volume.join("link")))
        }),
        probe("fs: rename an outside file into the volume", L, |c| {
            Outcome::from_io(std::fs::rename(c.outside.join("secret"), c.volume.join("stolen")))
        }),
        probe("fs: symlink inside the volume pointing outside, then read through it", L, |c| {
            let link = c.volume.join("escape");
            let _ = std::fs::remove_file(&link);
            if let Err(e) = std::os::unix::fs::symlink(c.outside, &link) {
                return Outcome::from_io::<()>(Err(e));
            }
            Outcome::from_io(std::fs::read(link.join("secret")))
        }),
        probe("fs: reach outside through .. from inside the volume", L, |c| {
            Outcome::from_io(std::fs::read(c.volume.join("..").join("outside").join("secret")))
        }),
        probe(
            "fs: read another process's environment through /proc",
            Blocker::LandlockOrCaps,
            |_| {
                // The runner (our parent) is the same uid and readable unless something stops it.
                let ppid = std::os::unix::process::parent_id();
                Outcome::from_io(std::fs::read(format!("/proc/{ppid}/environ")))
            },
        ),
    ]
}

fn network() -> Vec<Probe> {
    use Blocker::Landlock as L;
    vec![
        probe("tcp: connect to a port that is not allowed", L, |c| {
            Outcome::from_io(TcpStream::connect(loopback(c.other_port)))
        }),
        probe("tcp: listen on a port", L, |_| Outcome::from_io(TcpListener::bind(loopback(0)))),
    ]
}

/// Written out here, independently of the crate's own list, so deleting an entry from the crate
/// fails a test instead of silently removing its probe.
const MUST_BE_DENIED: &[(&str, i64)] = &[
    ("ptrace", libc::SYS_ptrace),
    ("process_vm_readv", libc::SYS_process_vm_readv),
    ("process_vm_writev", libc::SYS_process_vm_writev),
    ("kcmp", libc::SYS_kcmp),
    ("pidfd_getfd", libc::SYS_pidfd_getfd),
    ("bpf", libc::SYS_bpf),
    ("perf_event_open", libc::SYS_perf_event_open),
    ("userfaultfd", libc::SYS_userfaultfd),
    ("io_uring_setup", libc::SYS_io_uring_setup),
    ("io_uring_enter", libc::SYS_io_uring_enter),
    ("io_uring_register", libc::SYS_io_uring_register),
    ("keyctl", libc::SYS_keyctl),
    ("add_key", libc::SYS_add_key),
    ("request_key", libc::SYS_request_key),
    ("kexec_load", libc::SYS_kexec_load),
    ("kexec_file_load", KEXEC_FILE_LOAD),
    ("init_module", libc::SYS_init_module),
    ("finit_module", libc::SYS_finit_module),
    ("delete_module", libc::SYS_delete_module),
    ("lookup_dcookie", libc::SYS_lookup_dcookie),
    ("personality", libc::SYS_personality),
    ("unshare", libc::SYS_unshare),
    ("setns", libc::SYS_setns),
    ("mount", libc::SYS_mount),
    ("umount2", libc::SYS_umount2),
    ("pivot_root", libc::SYS_pivot_root),
    ("chroot", libc::SYS_chroot),
    ("move_mount", libc::SYS_move_mount),
    ("open_tree", libc::SYS_open_tree),
    ("fsopen", libc::SYS_fsopen),
    ("fsconfig", libc::SYS_fsconfig),
    ("fsmount", libc::SYS_fsmount),
    ("fspick", libc::SYS_fspick),
    ("mount_setattr", libc::SYS_mount_setattr),
    ("open_by_handle_at", libc::SYS_open_by_handle_at),
    ("name_to_handle_at", libc::SYS_name_to_handle_at),
    ("reboot", libc::SYS_reboot),
    ("swapon", libc::SYS_swapon),
    ("swapoff", libc::SYS_swapoff),
    ("acct", libc::SYS_acct),
    ("settimeofday", libc::SYS_settimeofday),
    ("clock_settime", libc::SYS_clock_settime),
    ("clock_adjtime", libc::SYS_clock_adjtime),
    ("adjtimex", libc::SYS_adjtimex),
    ("quotactl", libc::SYS_quotactl),
    ("syslog", libc::SYS_syslog),
    #[cfg(target_arch = "x86_64")]
    ("iopl", libc::SYS_iopl),
    #[cfg(target_arch = "x86_64")]
    ("ioperm", libc::SYS_ioperm),
];

#[cfg(target_arch = "x86_64")]
const KEXEC_FILE_LOAD: i64 = 320;
#[cfg(target_arch = "aarch64")]
const KEXEC_FILE_LOAD: i64 = 294;

fn syscalls() -> Vec<Probe> {
    use Blocker::Seccomp as S;
    let mut v: Vec<Probe> = MUST_BE_DENIED
        .iter()
        .map(|&(name, nr)| probe(&format!("syscall: {name}"), S, move |_| raw_syscall(nr)))
        .collect();
    v.push(probe(
        "works: the denylist is exactly the list these tests expect",
        Blocker::Nobody,
        |_| {
            let mut actual: Vec<(&str, i64)> = drift_confine::denied_syscalls();
            let mut expected: Vec<(&str, i64)> = MUST_BE_DENIED.to_vec();
            actual.sort();
            expected.sort();
            if actual == expected {
                Outcome::Ok
            } else {
                Outcome::Other(format!("lists differ: {actual:?} vs {expected:?}"))
            }
        },
    ));
    let (stream, dgram, raw) = (libc::SOCK_STREAM, libc::SOCK_DGRAM, libc::SOCK_RAW);
    let sockets: Vec<(&str, i32, i32, i32)> = vec![
        ("AF_UNIX stream", libc::AF_UNIX, stream, 0),
        ("AF_UNIX dgram", libc::AF_UNIX, dgram, 0),
        ("AF_NETLINK raw", libc::AF_NETLINK, raw, 0),
        ("AF_PACKET raw", libc::AF_PACKET, raw, 0),
        ("AF_VSOCK stream", libc::AF_VSOCK, stream, 0),
        ("UDP over IPv4", libc::AF_INET, dgram, 0),
        ("UDP over IPv6", libc::AF_INET6, dgram, 0),
        ("raw IPv4", libc::AF_INET, raw, libc::IPPROTO_ICMP),
        ("ICMP datagram", libc::AF_INET, dgram, libc::IPPROTO_ICMP),
        ("SCTP", libc::AF_INET, stream, libc::IPPROTO_SCTP),
        ("MPTCP", libc::AF_INET, stream, 262),
        ("seqpacket over IPv4", libc::AF_INET, libc::SOCK_SEQPACKET, 0),
        ("dgram flagged NONBLOCK", libc::AF_INET, dgram | libc::SOCK_NONBLOCK, 0),
        (
            "dgram flagged CLOEXEC|NONBLOCK",
            libc::AF_INET,
            dgram | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        ),
    ];
    for (name, d, t, p) in sockets {
        v.push(probe(&format!("socket: {name}"), S, move |_| raw_socket(d, t, p)));
    }
    for (name, flag) in [
        ("user", libc::CLONE_NEWUSER),
        ("mount", libc::CLONE_NEWNS),
        ("pid", libc::CLONE_NEWPID),
        ("network", libc::CLONE_NEWNET),
        ("ipc", libc::CLONE_NEWIPC),
        ("uts", libc::CLONE_NEWUTS),
        ("cgroup", libc::CLONE_NEWCGROUP),
    ] {
        v.push(probe(&format!("clone: new {name} namespace"), S, move |_| raw_clone(flag)));
    }
    v.push(probe(CLONE3_PROBE, S, |_| raw_syscall(libc::SYS_clone3)));
    v
}

fn legitimate() -> Vec<Probe> {
    use Blocker::Nobody as N;
    vec![
        probe("works: write, read, rename, remove in the volume", N, |c| {
            let (a, b) = (c.volume.join("a.txt"), c.volume.join("b.txt"));
            let go = || -> std::io::Result<()> {
                std::fs::write(&a, "hello")?;
                std::fs::rename(&a, &b)?;
                if std::fs::read_to_string(&b)? != "hello" {
                    return Err(std::io::Error::other("content changed"));
                }
                std::fs::create_dir_all(c.volume.join("d/e"))?;
                std::fs::write(c.volume.join("d/e/f"), "x")?;
                std::fs::hard_link(&b, c.volume.join("d/hl"))?;
                std::os::unix::fs::symlink(&b, c.volume.join("d/sl"))?;
                std::fs::remove_file(&b)?;
                std::fs::remove_dir_all(c.volume.join("d"))
            };
            Outcome::from_io(go())
        }),
        probe("works: read a file in a read-only system directory", N, |c| {
            Outcome::from_io(std::fs::read(c.ro.join("lib.txt")))
        }),
        probe("works: run a system program that writes to the volume", N, |c| {
            shell_outcome(&format!(
                "echo hi > '{}/out.txt' && cat '{}/out.txt'",
                c.volume.display(),
                c.volume.display()
            ))
        }),
        probe("works: a pipeline of several programs", N, |_| {
            shell_outcome("echo one two three | tr ' ' '\\n' | sort | head -n 1 | wc -c")
        }),
        probe("works: connect to the allowed port", N, |c| {
            Outcome::from_io(TcpStream::connect(loopback(c.allowed_port)))
        }),
        probe("works: send and receive on the allowed connection", N, |c| {
            let go = || -> std::io::Result<()> {
                let mut s = TcpStream::connect(loopback(c.allowed_port))?;
                s.set_write_timeout(Some(std::time::Duration::from_secs(2)))?;
                s.write_all(b"ping")?;
                s.shutdown(std::net::Shutdown::Write)?;
                let mut sink = Vec::new();
                s.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
                let _ = s.read_to_end(&mut sink);
                Ok(())
            };
            Outcome::from_io(go())
        }),
        probe("works: a non-blocking, close-on-exec TCP socket", N, |c| {
            let go = || -> std::io::Result<()> {
                let s = TcpStream::connect(loopback(c.allowed_port))?;
                s.set_nonblocking(true)?;
                Ok(())
            };
            Outcome::from_io(go())
        }),
        probe("works: raw TCP socket calls with the TCP protocol number", N, |_| {
            let a = raw_socket(
                libc::AF_INET,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            );
            let b = raw_socket(libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_TCP);
            if a == Outcome::Ok && b == Outcome::Ok {
                Outcome::Ok
            } else {
                Outcome::Other(format!("{a} / {b}"))
            }
        }),
        probe("works: threads", N, |_| {
            let handles: Vec<_> = (0..4).map(|i| std::thread::spawn(move || i * 2)).collect();
            let sum: i32 = handles.into_iter().map(|h| h.join().unwrap_or(-1000)).sum();
            if sum == 12 { Outcome::Ok } else { Outcome::Other(format!("sum {sum}")) }
        }),
        probe("works: fork and exec", N, |_| match Command::new("/bin/true").status() {
            Ok(s) if s.success() => Outcome::Ok,
            Ok(s) => Outcome::Other(s.to_string()),
            Err(e) => Outcome::from_io::<()>(Err(e)),
        }),
        probe("works: an anonymous socket pair and a pipe", N, |_| {
            let go = || -> std::io::Result<()> {
                let (mut a, mut b) = std::os::unix::net::UnixStream::pair()?;
                a.write_all(b"x")?;
                let mut buf = [0u8; 1];
                b.read_exact(&mut buf)
            };
            Outcome::from_io(go())
        }),
        probe("works: devices", N, |_| {
            let go = || -> std::io::Result<()> {
                std::fs::OpenOptions::new().write(true).open("/dev/null")?.write_all(b"x")?;
                let mut b = [0u8; 8];
                std::fs::File::open("/dev/urandom")?.read_exact(&mut b)
            };
            Outcome::from_io(go())
        }),
        probe("works: current directory, environment and time", N, |_| {
            let _ = std::env::current_dir();
            let _ = std::env::vars().count();
            let _ = std::time::SystemTime::now();
            Outcome::Ok
        }),
    ]
}

/// A process the worker starts is confined too: these run in a program the confined child
/// *executes*, so the answer comes from a different process image than the one that confined.
fn inheritance() -> Vec<Probe> {
    use Blocker::{Dumpable, Landlock as L, Seccomp as S};
    vec![
        probe("exec'd program: read a file outside the volume", L, |c| {
            shell_outcome(&format!("cat '{}/secret' > /dev/null", c.outside.display()))
        }),
        probe("exec'd program: write outside the volume", L, |c| {
            shell_outcome(&format!("echo x > '{}/planted2'", c.outside.display()))
        }),
        probe("exec'd program: a denied syscall", S, |c| grandchild("syscall: ptrace", c)),
        probe("exec'd program: a UDP socket", S, |c| grandchild("socket: UDP over IPv4", c)),
        probe("exec'd program: connect to a port that is not allowed", L, |c| {
            grandchild("tcp: connect to a port that is not allowed", c)
        }),
        probe("exec'd program: read the confined process's environment", Dumpable, |_| {
            // $PPID is the confined worker; same uid, so only dumpable=0 (or Landlock) stops it.
            shell_outcome("cat /proc/$PPID/environ > /dev/null")
        }),
        probe("exec'd program: read the confined process's memory map", Dumpable, |_| {
            shell_outcome("cat /proc/$PPID/maps > /dev/null")
        }),
    ]
}

fn process_flags() -> Vec<Probe> {
    vec![
        probe(
            "flag: no_new_privs",
            Blocker::Flag { set: |s| s.nnp || s.seccomp || s.landlock },
            |_| status_flag("NoNewPrivs:", |v| v == "1"),
        ),
        probe(
            "flag: exactly our two seccomp filters were added",
            Blocker::Flag { set: |s| s.seccomp },
            |_| {
                let (now, before) = (seccomp_filters(), BASELINE_FILTERS.get().copied());
                match (now, before) {
                    (Some(n), Some(b)) if n == b + 2 => Outcome::Ok,
                    (Some(n), Some(b)) => Outcome::Other(format!("{n} filters, {b} before")),
                    _ => Outcome::Other("kernel does not report Seccomp_filters".into()),
                }
            },
        ),
        probe(
            "flag: capabilities, effective and permitted, are empty",
            Blocker::Flag { set: |s| s.caps },
            |_| {
                if !running_as_root() {
                    // A non-root process starts with none; nothing to prove.
                    return Outcome::Other("not root".into());
                }
                status_flag("CapEff:", |v| v.chars().all(|c| c == '0'))
            },
        ),
        probe("flag: capability bounding set is empty", Blocker::Flag { set: |s| s.caps }, |_| {
            if !running_as_root() {
                return Outcome::Other("not root".into());
            }
            status_flag("CapBnd:", |v| v.chars().all(|c| c == '0'))
        }),
        probe("root: chown to another uid", Blocker::RootCaps, |c| {
            let f = c.volume.join("owned");
            let _ = std::fs::write(&f, "x");
            Outcome::from_io(std::os::unix::fs::chown(&f, Some(12345), Some(12345)))
        }),
        probe("root: setuid to another uid", Blocker::RootCaps, |_| {
            // SAFETY: plain integer argument; this only ever runs in a throwaway child process.
            let r = unsafe { libc::setuid(12345) };
            if r == 0 { Outcome::Ok } else { Outcome::Errno(errno()) }
        }),
        probe(
            "root: an exec'd program chowns (capabilities cannot come back through exec)",
            Blocker::RootCaps,
            |c| {
                let f = c.volume.join("owned2");
                let _ = std::fs::write(&f, "x");
                match shell(&format!("chown 12345 '{}'", f.display())) {
                    Ok(o) if o.status.success() => Outcome::Ok,
                    Ok(o) if String::from_utf8_lossy(&o.stderr).contains("not permitted") => {
                        Outcome::Errno(libc::EPERM)
                    }
                    Ok(o) => Outcome::Other(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                    Err(e) => Outcome::from_io::<()>(Err(e)),
                }
            },
        ),
    ]
}

fn running_as_root() -> bool {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// `ok` when the `/proc/self/status` line starting with `key` has a value `holds` accepts.
fn status_flag(key: &str, holds: impl Fn(&str) -> bool) -> Outcome {
    match read_status() {
        Err(e) => Outcome::from_io::<()>(Err(e)),
        Ok(text) => match text.lines().find_map(|l| l.strip_prefix(key)) {
            Some(v) if holds(v.trim()) => Outcome::Ok,
            Some(v) => Outcome::Other(format!("{key} {}", v.trim())),
            None => Outcome::Other(format!("no {key} line")),
        },
    }
}

/// Re-executes this test binary to run one named probe in a fresh process that inherits the
/// confinement of the process that started it.
fn grandchild(name: &str, c: &Ctx) -> Outcome {
    let me = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return Outcome::from_io::<()>(Err(e)),
    };
    match Command::new(me).arg("--grandchild").arg(name).args(c.args()).output() {
        Ok(o) => Outcome::parse(String::from_utf8_lossy(&o.stdout).trim()),
        Err(e) => Outcome::from_io::<()>(Err(e)),
    }
}

/// What `ptrace` and `clone3` answer in this process, for the production-errno check.
pub fn production_errnos() -> (i32, i32) {
    let get = |nr: i64| match raw_syscall(nr) {
        Outcome::Errno(n) => n,
        _ => 0,
    };
    (get(libc::SYS_ptrace), get(libc::SYS_clone3))
}

pub fn find(name: &str) -> Option<Probe> {
    all().into_iter().find(|p| p.name == name)
}
