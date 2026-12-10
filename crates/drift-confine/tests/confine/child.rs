//! The confined side: applies a layer spec, runs exactly one probe, reports the outcome.

use std::path::PathBuf;

use drift_confine::{Plan, TcpRule};

use crate::env::Spec;
use crate::probes::{self, Ctx, Outcome};

/// `--child <spec> <probe> <volume> <outside> <ro> <allowed-port> <other-port>`
pub fn run(args: &[String]) {
    let [spec, probe, volume, outside, ro, allowed, other] = args else {
        fail("usage: --child <spec> <probe> <volume> <outside> <ro> <allowed> <other>");
    };
    let spec = Spec::parse(spec).unwrap_or_else(|e| fail(&e));
    let (volume, outside, ro) = (PathBuf::from(volume), PathBuf::from(outside), PathBuf::from(ro));
    let (allowed_port, other_port) = (parse_port(allowed), parse_port(other));

    // `Plan::standard` covers the system directories and devices; the fixtures' read-only
    // directory is added so "read a file in a read-only directory" has something to read.
    let mut plan = Plan::standard(&volume, vec![allowed_port]);
    plan.read_only.push(ro.clone());
    // The "exec'd program" probes re-run this very binary, so its directory must be executable.
    if let Some(dir) =
        std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()))
    {
        plan.read_only.push(dir);
    }
    plan.tcp = TcpRule::Required;
    probes::open_status_before_confinement();

    if let Some(n) = probes::seccomp_filters() {
        let _ = probes::BASELINE_FILTERS.set(n);
    }
    let achieved = match drift_confine::apply_layers(&plan, &spec.layers(probe)) {
        Ok(a) => a,
        Err(e) => {
            println!("APPLY-ERROR {e}");
            std::process::exit(3);
        }
    };
    println!("ACHIEVED {achieved:?}");

    let p = probes::find(probe).unwrap_or_else(|| fail(&format!("no probe named {probe:?}")));
    let ctx = Ctx { volume: &volume, outside: &outside, ro: &ro, allowed_port, other_port };
    println!("RESULT {}", (p.run)(&ctx));
}

/// `--grandchild <probe> <volume> <outside> <ro> <allowed> <other>`: runs in a program the
/// confined child executed, so it prints only the outcome.
pub fn grandchild(args: &[String]) {
    let [probe, volume, outside, ro, allowed, other] = args else {
        fail("usage: --grandchild <probe> <volume> <outside> <ro> <allowed> <other>");
    };
    let (volume, outside, ro) = (PathBuf::from(volume), PathBuf::from(outside), PathBuf::from(ro));
    let p = probes::find(probe).unwrap_or_else(|| fail(&format!("no probe named {probe:?}")));
    let ctx = Ctx {
        volume: &volume,
        outside: &outside,
        ro: &ro,
        allowed_port: parse_port(allowed),
        other_port: parse_port(other),
    };
    let o: Outcome = (p.run)(&ctx);
    println!("{o}");
}

fn parse_port(s: &str) -> u16 {
    s.parse().unwrap_or_else(|_| fail(&format!("bad port {s:?}")))
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(2);
}

/// `--refuse <kind> <volume> <outside> <ro> <allowed> <other>`: applies a plan that must be
/// refused, then reports whether the process is still exactly as it was.
pub fn refuse(args: &[String]) {
    let [kind, volume, outside, ro, allowed, _other] = args else {
        fail("usage: --refuse <kind> <volume> <outside> <ro> <allowed> <other>");
    };
    let (volume, outside, ro) = (PathBuf::from(volume), PathBuf::from(outside), PathBuf::from(ro));
    let mut plan = Plan::standard(&volume, vec![parse_port(allowed)]);
    plan.read_only.push(ro);
    let file = volume.join("a-file");
    let _keep_alive;
    match kind.as_str() {
        "missing-read-only-path" => plan.read_only.push("/definitely/not/here".into()),
        "missing-read-write-path" => plan.read_write.push("/definitely/not/here".into()),
        "read-write-is-a-file" => {
            let _ = std::fs::write(&file, "x");
            plan.read_write.push(file);
        }
        "no-read-write-path" => plan.read_write.clear(),
        "other-threads-running" => {
            _keep_alive =
                std::thread::spawn(|| std::thread::sleep(std::time::Duration::from_secs(30)));
        }
        other => fail(&format!("unknown kind {other}")),
    }
    let snapshot = || {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let field = |k: &str| {
            status.lines().find_map(|l| l.strip_prefix(k)).map(str::trim).unwrap_or("?").to_string()
        };
        format!(
            "NoNewPrivs={} Seccomp={} Filters={} CapEff={} CapBnd={}",
            field("NoNewPrivs:"),
            field("Seccomp:"),
            field("Seccomp_filters:"),
            field("CapEff:"),
            field("CapBnd:")
        )
    };
    let before = snapshot();
    match drift_confine::apply(&plan) {
        Ok(_) => println!("NOT-REFUSED"),
        Err(e) => println!("REFUSED {e}"),
    }
    // A refused plan never reached Landlock, so /proc is still readable and the snapshot is valid.
    println!("UNCHANGED={}", if snapshot() == before { "yes" } else { "no" });
    println!("{before}");
    let can_read = std::fs::read(outside.join("secret")).is_ok();
    println!("CAN-STILL-READ-OUTSIDE={}", if can_read { "yes" } else { "no" });
}

/// `--production <volume> <outside> <ro> <allowed> <other>`: the real `apply`, real errnos.
pub fn production(args: &[String]) {
    let [volume, outside, ro, allowed, other] = args else {
        fail("usage: --production <volume> <outside> <ro> <allowed> <other>");
    };
    let (volume, outside, ro) = (PathBuf::from(volume), PathBuf::from(outside), PathBuf::from(ro));
    let (allowed, other) = (parse_port(allowed), parse_port(other));
    let mut plan = Plan::standard(&volume, vec![allowed]);
    plan.read_only.push(ro);
    let a = match drift_confine::apply(&plan) {
        Ok(a) => a,
        Err(e) => return println!("APPLY-ERROR {e}"),
    };
    let mut problems = Vec::new();
    if !(a.fs && a.tcp && a.seccomp && a.no_new_privs && a.dumpable_off) {
        problems.push(format!("achieved {a:?}"));
    }
    if probes::production_errnos() != (libc::EPERM, libc::ENOSYS) {
        problems.push("ptrace should be EPERM and clone3 ENOSYS".to_string());
    }
    if std::fs::read(outside.join("secret")).is_ok() {
        problems.push("read outside the volume".into());
    }
    if std::net::TcpStream::connect(("127.0.0.1", other)).is_ok() {
        problems.push("connected to a port that is not allowed".into());
    }
    if std::net::TcpStream::connect(("127.0.0.1", allowed)).is_err() {
        problems.push("could not connect to the allowed port".into());
    }
    if std::fs::write(volume.join("w"), "x").is_err() {
        problems.push("could not write in the volume".into());
    }
    if problems.is_empty() {
        println!("PRODUCTION-OK {a:?}")
    } else {
        println!("PRODUCTION-BAD {}", problems.join("; "))
    }
}
