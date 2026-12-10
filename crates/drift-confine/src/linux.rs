//! The Linux implementation of [`crate::apply`]. Order matters, and is explained where it does.

use std::collections::BTreeSet;
use std::path::Path;

use caps::{CapSet, Capability};
use landlock::{
    ABI, Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, LandlockStatus, NetPort,
    PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, make_bitflags,
};

use crate::syscalls::Errnos;
use crate::{Achieved, ConfineError, Plan, syscalls};

/// Which layers to apply. Production always applies all of them.
#[derive(Debug, Clone, Copy)]
pub struct Layers {
    pub no_new_privs: bool,
    pub dumpable: bool,
    pub capabilities: bool,
    pub landlock: bool,
    pub seccomp: bool,
    /// What the seccomp filters answer with.
    pub(crate) errnos: Errnos,
}

impl Layers {
    pub const ALL: Layers = Layers {
        no_new_privs: true,
        dumpable: true,
        capabilities: true,
        landlock: true,
        seccomp: true,
        errnos: Errnos::PRODUCTION,
    };
    #[cfg(feature = "test-layers")]
    pub const NONE: Layers = Layers {
        no_new_privs: false,
        dumpable: false,
        capabilities: false,
        landlock: false,
        seccomp: false,
        errnos: Errnos::PRODUCTION,
    };

    /// These layers, answering refused syscalls with `denied` and `clone3` with `clone3` instead
    /// of the real errnos.
    #[cfg(feature = "test-layers")]
    pub fn with_errnos(self, denied: i32, clone3: i32) -> Self {
        Self { errnos: Errnos { denied, clone3 }, ..self }
    }
}

pub(crate) fn apply(plan: &Plan, layers: &Layers) -> Result<Achieved, ConfineError> {
    // Everything that can be checked without changing the process comes first, so a refusal leaves
    // it exactly as it was.
    check_single_threaded()?;
    if plan.read_write.is_empty() {
        return Err(ConfineError::NoWorkDirectory);
    }
    let devices = check_paths(plan)?;
    let tcp_supported = if layers.landlock { plan.tcp.decide(tcp_enforceable())? } else { false };
    let programs = syscalls::programs(layers.errnos).map_err(ConfineError::Seccomp)?;

    // no_new_privs first: it is required to install a seccomp filter without privilege, and
    // Landlock sets it too, but here it must not depend on either succeeding.
    if layers.no_new_privs || layers.seccomp {
        nix::sys::prctl::set_no_new_privs()
            .map_err(|e| ConfineError::Process { what: "no_new_privs", detail: e.to_string() })?;
    }
    if layers.dumpable {
        nix::sys::prctl::set_dumpable(false)
            .map_err(|e| ConfineError::Process { what: "non-dumpable", detail: e.to_string() })?;
    }
    let capabilities_clear = if layers.capabilities { drop_capabilities()? } else { false };

    let (landlock_abi, fs, tcp) = if layers.landlock {
        apply_landlock(plan, &devices, tcp_supported)?
    } else {
        (0, false, false)
    };

    if layers.seccomp {
        for program in &programs {
            seccompiler::apply_filter(program).map_err(|e| ConfineError::Seccomp(e.to_string()))?;
        }
    }

    Ok(Achieved {
        landlock_abi,
        fs,
        tcp,
        seccomp: layers.seccomp,
        no_new_privs: layers.no_new_privs || layers.seccomp || layers.landlock,
        dumpable_off: layers.dumpable,
        capabilities_clear,
    })
}

/// Checks every path the plan names, before anything irreversible happens: a plan mistake must
/// leave the process exactly as it was, not half confined. Returns the devices that can actually
/// be opened - a container may lack one, or (like `/dev/tty` in a daemon) have it unusable.
fn check_paths(plan: &Plan) -> Result<Vec<std::path::PathBuf>, ConfineError> {
    let groups: [(&'static str, &[std::path::PathBuf]); 2] =
        [("read-only path", &plan.read_only), ("read-write path", &plan.read_write)];
    for (what, paths) in groups {
        for p in paths {
            PathFd::new(p).map_err(|e| ConfineError::BadPath {
                what,
                path: p.display().to_string(),
                detail: e.to_string(),
            })?;
        }
    }
    if let Some(p) = plan.read_write.iter().find(|p| !p.is_dir()) {
        return Err(ConfineError::BadPath {
            what: "read-write path",
            path: p.display().to_string(),
            detail: "not a directory".into(),
        });
    }
    Ok(plan.devices.iter().filter(|d| PathFd::new(d).is_ok()).cloned().collect())
}

fn check_single_threaded() -> Result<(), ConfineError> {
    let count = std::fs::read_dir("/proc/self/task")
        .map_err(|e| ConfineError::Process { what: "thread count", detail: e.to_string() })?
        .count();
    if count == 1 { Ok(()) } else { Err(ConfineError::NotSingleThreaded(count)) }
}

/// Whether the kernel can restrict TCP. Creating a ruleset restricts nothing, so this is a safe way
/// to ask: with a hard requirement it fails on a kernel older than Landlock ABI 4.
fn tcp_enforceable() -> bool {
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessNet::from_all(ABI::V4))
        .and_then(|r| r.create())
        .is_ok()
}

fn apply_landlock(
    plan: &Plan,
    devices: &[std::path::PathBuf],
    tcp: bool,
) -> Result<(u8, bool, bool), ConfineError> {
    let fs_all = AccessFs::from_all(ABI::V6);
    let read = make_bitflags!(AccessFs::{Execute | ReadFile | ReadDir});
    let device = make_bitflags!(AccessFs::{ReadFile | WriteFile | IoctlDev});

    let mut ruleset = Ruleset::default().handle_access(fs_all).map_err(landlock_err)?;
    if tcp {
        ruleset = ruleset
            .handle_access(AccessNet::BindTcp | AccessNet::ConnectTcp)
            .map_err(landlock_err)?;
    }
    let mut ruleset = ruleset.create().map_err(landlock_err)?;

    for p in &plan.read_only {
        ruleset = add_path(ruleset, "read-only path", p, read)?;
    }
    for p in &plan.read_write {
        ruleset = add_path(ruleset, "read-write path", p, fs_all)?;
    }
    for p in devices {
        ruleset = add_path(ruleset, "device", p, device)?;
    }
    if tcp {
        // Only connect rules are added, so binding any TCP port stays refused.
        let ports: BTreeSet<u16> = plan.connect_ports.iter().copied().collect();
        for port in ports {
            ruleset = ruleset
                .add_rule(NetPort::new(port, AccessNet::ConnectTcp))
                .map_err(landlock_err)?;
        }
    }

    let status = ruleset.restrict_self().map_err(landlock_err)?;
    let abi = match status.landlock {
        LandlockStatus::Available { effective_abi, .. } => effective_abi as u8,
        LandlockStatus::NotEnabled => {
            return Err(ConfineError::LandlockUnavailable(
                "it is not enabled (boot with lsm=landlock)".into(),
            ));
        }
        LandlockStatus::NotImplemented => {
            return Err(ConfineError::LandlockUnavailable(
                "the kernel does not implement it".into(),
            ));
        }
    };
    if status.ruleset == RulesetStatus::NotEnforced {
        return Err(ConfineError::LandlockUnavailable("the rules were not enforced".into()));
    }
    Ok((abi, true, tcp))
}

fn add_path(
    ruleset: landlock::RulesetCreated,
    what: &'static str,
    path: &Path,
    access: BitFlags<AccessFs>,
) -> Result<landlock::RulesetCreated, ConfineError> {
    let fd = PathFd::new(path).map_err(|e| ConfineError::BadPath {
        what,
        path: path.display().to_string(),
        detail: e.to_string(),
    })?;
    // A file cannot carry directory-only rights; keep only what applies.
    let access = if path.is_dir() { access } else { access & AccessFs::from_file(ABI::V6) };
    ruleset.add_rule(PathBeneath::new(fd, access)).map_err(landlock_err)
}

fn landlock_err(e: impl std::fmt::Display) -> ConfineError {
    ConfineError::Landlock(e.to_string())
}

/// Empties every capability set it can, then checks the result. Returns whether nothing could
/// survive into a command the worker starts.
///
/// The bounding set matters only to a process that is (or can become) uid 0: on exec root's
/// permitted set becomes the bounding set. For anyone else, `no_new_privs` already stops file
/// capabilities from adding anything.
fn drop_capabilities() -> Result<bool, ConfineError> {
    // Bounding first: it needs CAP_SETPCAP in the effective set, which the next step removes.
    if caps::has_cap(None, CapSet::Permitted, Capability::CAP_SETPCAP).unwrap_or(false) {
        for cap in caps::all() {
            // A capability this kernel does not know cannot be dropped; the check below decides
            // whether that matters.
            let _ = caps::drop(None, CapSet::Bounding, cap);
        }
    }
    for set in [CapSet::Ambient, CapSet::Inheritable, CapSet::Effective, CapSet::Permitted] {
        caps::clear(None, set).map_err(|e| ConfineError::Process {
            what: "capabilities",
            detail: format!("{set:?}: {e}"),
        })?;
    }
    let left = |set| caps::read(None, set).map(|s| s.len()).unwrap_or(usize::MAX);
    let remaining = Remaining {
        effective: left(CapSet::Effective),
        permitted: left(CapSet::Permitted),
        inheritable: left(CapSet::Inheritable),
        ambient: left(CapSet::Ambient),
        bounding: left(CapSet::Bounding),
    };
    let can_be_root = nix::unistd::getresuid()
        .map(|r| r.real.is_root() || r.effective.is_root() || r.saved.is_root())
        .unwrap_or(true);
    judge_capabilities(remaining, can_be_root)
}

/// How many capabilities are left in each set after dropping.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Remaining {
    pub effective: usize,
    pub permitted: usize,
    pub inheritable: usize,
    pub ambient: usize,
    pub bounding: usize,
}

/// Decides whether what is left is acceptable, and whether it is *fully* clear.
///
/// Any effective, permitted, inheritable or ambient capability is a failure. A non-empty bounding
/// set is a failure only for a process that is, or can become, root: for anyone else
/// `no_new_privs` already stops a file capability from adding anything, so the leftovers cannot
/// be used - but they are then reported as "not fully clear".
pub(crate) fn judge_capabilities(r: Remaining, can_be_root: bool) -> Result<bool, ConfineError> {
    if r.effective + r.permitted + r.inheritable + r.ambient != 0 {
        return Err(ConfineError::CapabilitiesRetained {
            detail: format!(
                "effective {}, permitted {}, inheritable {}, ambient {}",
                r.effective, r.permitted, r.inheritable, r.ambient
            ),
        });
    }
    if r.bounding != 0 && can_be_root {
        return Err(ConfineError::CapabilitiesRetained {
            detail: format!(
                "the bounding set still holds {} capabilities and the process is root",
                r.bounding
            ),
        });
    }
    Ok(r.bounding == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(
        effective: usize,
        permitted: usize,
        inheritable: usize,
        ambient: usize,
        bounding: usize,
    ) -> Remaining {
        Remaining { effective, permitted, inheritable, ambient, bounding }
    }

    #[test]
    fn nothing_left_is_fully_clear_for_anyone() {
        assert!(judge_capabilities(r(0, 0, 0, 0, 0), true).unwrap());
        assert!(judge_capabilities(r(0, 0, 0, 0, 0), false).unwrap());
    }

    #[test]
    fn any_usable_capability_left_is_an_error_in_each_set() {
        for (name, left) in [
            ("effective", r(1, 0, 0, 0, 0)),
            ("permitted", r(0, 1, 0, 0, 0)),
            ("inheritable", r(0, 0, 1, 0, 0)),
            ("ambient", r(0, 0, 0, 1, 0)),
        ] {
            for root in [true, false] {
                let e = judge_capabilities(left, root).unwrap_err();
                assert!(e.to_string().contains(name), "{name}/{root}: {e}");
            }
        }
    }

    #[test]
    fn a_bounding_set_left_over_is_an_error_for_root_but_only_a_caveat_for_others() {
        assert!(judge_capabilities(r(0, 0, 0, 0, 5), true).is_err());
        assert!(
            !judge_capabilities(r(0, 0, 0, 0, 5), false).unwrap(),
            "unusable, but not reported as clear"
        );
    }
}
