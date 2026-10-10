//! The seccomp policy as data: which syscalls are refused, and how sockets are narrowed.
//!
//! A denylist, because a worker runs arbitrary programs (a shell, compilers, git) whose syscalls
//! cannot be enumerated. Each entry is something no such program needs and that either exposes the
//! kernel to attack or lets one process reach another.

use std::collections::BTreeMap;

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

/// Not exported by every libc (musl lacks it); the numbers are the kernel's.
#[cfg(target_arch = "x86_64")]
const SYS_KEXEC_FILE_LOAD: i64 = 320;
#[cfg(target_arch = "aarch64")]
const SYS_KEXEC_FILE_LOAD: i64 = 294;

/// Refused outright with EPERM.
pub(crate) fn denied() -> Vec<(&'static str, i64)> {
    let v = vec![
        // Reaching into other processes. Same-uid workers and the supervisor are other processes.
        ("ptrace", libc::SYS_ptrace),
        ("process_vm_readv", libc::SYS_process_vm_readv),
        ("process_vm_writev", libc::SYS_process_vm_writev),
        ("kcmp", libc::SYS_kcmp),
        ("pidfd_getfd", libc::SYS_pidfd_getfd),
        // Kernel attack surface a worker never needs.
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
        ("kexec_file_load", SYS_KEXEC_FILE_LOAD),
        ("init_module", libc::SYS_init_module),
        ("finit_module", libc::SYS_finit_module),
        ("delete_module", libc::SYS_delete_module),
        ("lookup_dcookie", libc::SYS_lookup_dcookie),
        ("personality", libc::SYS_personality),
        // Namespaces and mounts: the way out of a path-based sandbox.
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
        // Resolves a handle to a file without going through any path.
        ("open_by_handle_at", libc::SYS_open_by_handle_at),
        ("name_to_handle_at", libc::SYS_name_to_handle_at),
        // The machine, not the worker.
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
    ];
    v.into_iter().chain(arch_specific()).collect()
}

#[cfg(target_arch = "x86_64")]
fn arch_specific() -> Vec<(&'static str, i64)> {
    vec![("iopl", libc::SYS_iopl), ("ioperm", libc::SYS_ioperm)]
}

#[cfg(not(target_arch = "x86_64"))]
fn arch_specific() -> Vec<(&'static str, i64)> {
    Vec::new()
}

/// `clone` flags that create a namespace; a process may not ask for any of them.
const NAMESPACE_FLAGS: [(&str, u64); 7] = [
    ("CLONE_NEWNS", libc::CLONE_NEWNS as u64),
    ("CLONE_NEWCGROUP", libc::CLONE_NEWCGROUP as u64),
    ("CLONE_NEWUTS", libc::CLONE_NEWUTS as u64),
    ("CLONE_NEWIPC", libc::CLONE_NEWIPC as u64),
    ("CLONE_NEWUSER", libc::CLONE_NEWUSER as u64),
    ("CLONE_NEWPID", libc::CLONE_NEWPID as u64),
    ("CLONE_NEWNET", libc::CLONE_NEWNET as u64),
];

fn target_arch() -> Result<TargetArch, String> {
    std::env::consts::ARCH.try_into().map_err(|e| {
        format!("seccomp has no support for architecture {}: {e}", std::env::consts::ARCH)
    })
}

fn cond(
    arg: u8,
    len: SeccompCmpArgLen,
    op: SeccompCmpOp,
    v: u64,
) -> Result<SeccompCondition, String> {
    SeccompCondition::new(arg, len, op, v).map_err(|e| e.to_string())
}

fn rule(conds: Vec<SeccompCondition>) -> Result<SeccompRule, String> {
    SeccompRule::new(conds).map_err(|e| e.to_string())
}

/// `socket(domain, type, protocol)`: only TCP over IPv4 or IPv6 survives.
///
/// Rules in one syscall's chain are alternatives (any match refuses); the conditions inside a
/// rule must all hold.
fn socket_rules() -> Result<Vec<SeccompRule>, String> {
    use SeccompCmpArgLen::Dword;
    use SeccompCmpOp::{MaskedEq, Ne};
    let mut rules = vec![
        // Not IPv4 and not IPv6: AF_UNIX, AF_NETLINK, AF_PACKET, AF_VSOCK, ...
        rule(vec![
            cond(0, Dword, Ne, libc::AF_INET as u64)?,
            cond(0, Dword, Ne, libc::AF_INET6 as u64)?,
        ])?,
        // A protocol other than "default" or TCP: SCTP, MPTCP, raw IP.
        rule(vec![cond(2, Dword, Ne, 0)?, cond(2, Dword, Ne, libc::IPPROTO_TCP as u64)?])?,
    ];
    // The type, ignoring the SOCK_NONBLOCK / SOCK_CLOEXEC flag bits, must be SOCK_STREAM (1).
    for ty in (0u64..=15).filter(|t| *t != libc::SOCK_STREAM as u64) {
        rules.push(rule(vec![cond(1, Dword, MaskedEq(0xf), ty)?])?);
    }
    Ok(rules)
}

/// `clone(flags, ...)`: refuse every flag that makes a namespace.
fn clone_rules() -> Result<Vec<SeccompRule>, String> {
    NAMESPACE_FLAGS
        .iter()
        .map(|(_, bit)| {
            rule(vec![cond(0, SeccompCmpArgLen::Qword, SeccompCmpOp::MaskedEq(*bit), *bit)?])
        })
        .collect()
}

/// The errnos the filters answer with. Production uses [`Errnos::PRODUCTION`]; tests pick values
/// nothing else returns, so a refusal can be attributed to the filter and not to a missing
/// capability or the container runtime's own filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Errnos {
    /// Answer for a refused syscall.
    pub(crate) denied: i32,
    /// Answer for `clone3`, which must look "not implemented" so libc falls back to `clone`.
    pub(crate) clone3: i32,
}

impl Errnos {
    pub(crate) const PRODUCTION: Errnos = Errnos { denied: libc::EPERM, clone3: libc::ENOSYS };
}

/// The filters to install, in order. Each is an independent program; the kernel applies the
/// strictest verdict of all of them.
pub(crate) fn programs(errnos: Errnos) -> Result<Vec<BpfProgram>, String> {
    let arch = target_arch()?;
    let eperm = SeccompAction::Errno(errnos.denied as u32);

    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for (_, nr) in denied() {
        rules.insert(nr, Vec::new()); // an empty chain matches every call
    }
    rules.insert(libc::SYS_socket, socket_rules()?);
    rules.insert(libc::SYS_clone, clone_rules()?);
    let main =
        SeccompFilter::new(rules, SeccompAction::Allow, eperm, arch).map_err(|e| e.to_string())?;

    // `clone3` takes its flags in a struct the filter cannot read, so it cannot be filtered by flag.
    // ENOSYS (not EPERM) tells libc to fall back to plain `clone`, which can be.
    let mut clone3 = BTreeMap::new();
    clone3.insert(libc::SYS_clone3, Vec::new());
    let clone3 = SeccompFilter::new(
        clone3,
        SeccompAction::Allow,
        SeccompAction::Errno(errnos.clone3 as u32),
        arch,
    )
    .map_err(|e| e.to_string())?;

    Ok(vec![
        BpfProgram::try_from(main).map_err(|e| e.to_string())?,
        BpfProgram::try_from(clone3).map_err(|e| e.to_string())?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn no_syscall_is_listed_twice_because_the_filter_keeps_only_one_rule_per_number() {
        let list = denied();
        let numbers: BTreeSet<i64> = list.iter().map(|(_, n)| *n).collect();
        assert_eq!(numbers.len(), list.len(), "a duplicate would silently replace an earlier rule");
    }

    #[test]
    fn socket_clone_and_clone3_have_their_own_rules_and_are_not_in_the_plain_denylist() {
        let plain: BTreeSet<i64> = denied().iter().map(|(_, n)| *n).collect();
        for special in [libc::SYS_socket, libc::SYS_clone, libc::SYS_clone3] {
            assert!(!plain.contains(&special), "{special} would be refused outright");
        }
    }

    #[test]
    fn the_programs_build_and_are_small_enough_for_the_kernel() {
        let programs = programs(Errnos::PRODUCTION).expect("programs");
        assert_eq!(programs.len(), 2);
        assert!(programs.iter().all(|p| !p.is_empty() && p.len() < 4096));
    }
}
