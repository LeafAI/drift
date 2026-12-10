//! The parent's fixtures: a volume, a place the worker must not reach, listeners, a layer spec.

use std::net::TcpListener;
use std::path::PathBuf;

use drift_confine::Layers;

/// Listeners that outlive every run, so the "allowed" and "other" ports are always real servers.
pub struct Env {
    pub allowed_port: u16,
    pub other_port: u16,
    _listeners: Vec<TcpListener>,
}

/// A fresh set of directories for one run, so nothing one run leaves behind (a hard link, a
/// symlink) changes what the next one finds.
pub struct Sandbox {
    pub volume: PathBuf,
    pub outside: PathBuf,
    pub ro: PathBuf,
    _tmp: tempfile::TempDir,
}

impl Env {
    pub fn new() -> Env {
        let listen = || TcpListener::bind("127.0.0.1:0").expect("listener");
        let (a, b) = (listen(), listen());
        let port = |l: &TcpListener| l.local_addr().expect("addr").port();
        Env { allowed_port: port(&a), other_port: port(&b), _listeners: vec![a, b] }
    }

    pub fn sandbox(&self) -> Sandbox {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mk = |name: &str| {
            let p = tmp.path().join(name);
            std::fs::create_dir(&p).expect("mkdir");
            p
        };
        let (volume, outside, ro) = (mk("volume"), mk("outside"), mk("ro"));
        // World-readable on purpose: only the confinement may be what stops a read.
        for (dir, name) in [(&outside, "secret"), (&outside, "secret2"), (&ro, "lib.txt")] {
            std::fs::write(dir.join(name), "classified").expect("fixture");
        }
        Sandbox { volume, outside, ro, _tmp: tmp }
    }

    /// Arguments that describe a sandbox to a child.
    pub fn child_args(&self, sb: &Sandbox) -> Vec<String> {
        vec![
            sb.volume.display().to_string(),
            sb.outside.display().to_string(),
            sb.ro.display().to_string(),
            self.allowed_port.to_string(),
            self.other_port.to_string(),
        ]
    }
}

/// A set of layers, spelled the way it travels on a command line: `none`, `all`, or a comma list
/// of `nnp,dumpable,caps,landlock,seccomp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    pub nnp: bool,
    pub dumpable: bool,
    pub caps: bool,
    pub landlock: bool,
    pub seccomp: bool,
}

impl Spec {
    pub const NONE: Spec =
        Spec { nnp: false, dumpable: false, caps: false, landlock: false, seccomp: false };
    pub const ALL: Spec =
        Spec { nnp: true, dumpable: true, caps: true, landlock: true, seccomp: true };

    pub fn only(layer: &str) -> Spec {
        Spec::parse(layer).expect("a known layer")
    }

    pub fn parse(text: &str) -> Result<Spec, String> {
        match text {
            "none" => Ok(Spec::NONE),
            "all" => Ok(Spec::ALL),
            list => list.split(',').try_fold(Spec::NONE, |mut s, name| {
                match name {
                    "nnp" => s.nnp = true,
                    "dumpable" => s.dumpable = true,
                    "caps" => s.caps = true,
                    "landlock" => s.landlock = true,
                    "seccomp" => s.seccomp = true,
                    other => return Err(format!("unknown layer {other:?}")),
                }
                Ok(s)
            }),
        }
    }

    pub fn to_arg(self) -> String {
        if self == Spec::ALL {
            return "all".into();
        }
        let names: Vec<&str> = [
            (self.nnp, "nnp"),
            (self.dumpable, "dumpable"),
            (self.caps, "caps"),
            (self.landlock, "landlock"),
            (self.seccomp, "seccomp"),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| *n)
        .collect();
        if names.is_empty() { "none".into() } else { names.join(",") }
    }

    /// The crate's `Layers`, with sentinel errnos so a refusal can be attributed to our filter.
    ///
    /// Uses `ENOSYS` for `clone3` by default so glibc's `pthread_create` / `posix_spawn` / `fork`
    /// fall back to `clone` on modern Linux, and uses the `CLONE3` sentinel only when running
    /// the `clone3` probe itself.
    pub fn layers(self, probe: &str) -> Layers {
        let clone3 =
            if probe == crate::probes::CLONE3_PROBE { crate::probes::CLONE3 } else { libc::ENOSYS };
        let mut l = Layers::NONE.with_errnos(crate::probes::DENIED, clone3);
        l.no_new_privs = self.nnp;
        l.dumpable = self.dumpable;
        l.capabilities = self.caps;
        l.landlock = self.landlock;
        l.seccomp = self.seccomp;
        l
    }
}
