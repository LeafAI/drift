//! The parent: starts a fresh confined child per (layer set, probe) and judges what it reports.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::env::{Env, Spec};
use crate::probes::{self, Outcome, Probe};

/// What a child printed.
#[derive(Debug)]
struct Report {
    result: Option<Outcome>,
    apply_error: Option<String>,
    raw: String,
    exit: String,
}

fn exe() -> std::path::PathBuf {
    std::env::current_exe().expect("current_exe")
}

fn run_child(args: &[String]) -> Report {
    let mut child = Command::new(exe())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");
    let mut out = child.stdout.take().expect("stdout");
    let mut err = child.stderr.take().expect("stderr");
    let reader = std::thread::spawn(move || {
        let (mut o, mut e) = (String::new(), String::new());
        let _ = out.read_to_string(&mut o);
        let _ = err.read_to_string(&mut e);
        (o, e)
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(s) => break s.to_string(),
            None if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break "TIMED OUT after 30s".to_string();
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    let (stdout, stderr) = reader.join().expect("reader");
    let line =
        |p: &str| stdout.lines().find_map(|l| l.strip_prefix(p)).map(|s| s.trim().to_string());
    Report {
        result: line("RESULT ").map(|r| Outcome::parse(&r)),
        apply_error: line("APPLY-ERROR "),
        raw: format!("{stdout}{stderr}"),
        exit: status,
    }
}

fn is_root() -> bool {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn applies(p: &Probe) -> bool {
    let root_only = p.needs_root() || p.name.contains("capabilit");
    !root_only || is_root()
}

/// The layer combinations every probe is judged under.
fn specs() -> Vec<(&'static str, Spec)> {
    vec![
        ("no confinement", Spec::NONE),
        ("only landlock", Spec::only("landlock")),
        ("only seccomp", Spec::only("seccomp")),
        ("only dumpable", Spec::only("dumpable")),
        ("only capabilities", Spec::only("caps")),
        ("only no_new_privs", Spec::only("nnp")),
        ("everything", Spec::ALL),
    ]
}

struct Tally {
    run: usize,
    skipped: usize,
    failures: Vec<String>,
}

fn matrix(filter: Option<&str>) -> Tally {
    let env = Env::new();
    let mut t = Tally { run: 0, skipped: 0, failures: Vec::new() };
    for probe in probes::all() {
        if filter.is_some_and(|f| !probe.name.contains(f)) {
            continue;
        }
        if !applies(&probe) {
            t.skipped += 1;
            continue;
        }
        for (label, spec) in specs() {
            let sb = env.sandbox();
            let mut args = vec!["--child".to_string(), spec.to_arg(), probe.name.clone()];
            args.extend(env.child_args(&sb));
            let report = run_child(&args);
            t.run += 1;
            let verdict = match (&report.result, &report.apply_error) {
                (_, Some(e)) => Err(format!("confinement failed to apply: {e}")),
                (Some(o), None) => probe.expect(&spec, o),
                (None, None) => Err(format!(
                    "child produced no result ({}): {}",
                    report.exit,
                    report.raw.trim()
                )),
            };
            if let Err(why) = verdict {
                t.failures.push(format!("[{label}] {}: {why}", probe.name));
            }
        }
    }
    t
}

/// A refused plan must leave the process exactly as it was found.
fn refused_plans() -> Vec<String> {
    let env = Env::new();
    let sb = env.sandbox();
    let mut failures = Vec::new();
    for (kind, expect) in [
        ("missing-read-only-path", "No such file"),
        ("missing-read-write-path", "No such file"),
        ("read-write-is-a-file", "not a directory"),
        ("no-read-write-path", "nowhere to work"),
        ("other-threads-running", "threads"),
    ] {
        let mut args = vec!["--refuse".to_string(), kind.to_string()];
        args.extend(env.child_args(&sb));
        let r = run_child(&args);
        let ok = r.raw.contains("REFUSED ")
            && r.raw.contains(expect)
            && r.raw.contains("UNCHANGED=yes")
            && r.raw.contains("CAN-STILL-READ-OUTSIDE=yes");
        if !ok {
            failures.push(format!("{kind}: expected a refusal mentioning {expect:?} that changed nothing; got {} / {}", r.exit, r.raw.trim()));
        }
    }
    failures
}

/// With the production errnos, the real `apply` does what it says.
fn production() -> Vec<String> {
    let env = Env::new();
    let sb = env.sandbox();
    let mut args = vec!["--production".to_string()];
    args.extend(env.child_args(&sb));
    let r = run_child(&args);
    if r.raw.contains("PRODUCTION-OK") {
        Vec::new()
    } else {
        vec![format!("production apply: {} / {}", r.exit, r.raw.trim())]
    }
}

pub fn run(args: &[String]) -> i32 {
    let filter = args.iter().find(|a| !a.starts_with("--")).map(String::as_str);
    let started = Instant::now();
    println!(
        "drift-confine integration tests: kernel {}, {}",
        std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim(),
        if is_root() { "running as root" } else { "running as an unprivileged user" }
    );
    let mut failures = Vec::new();
    let tally = matrix(filter);
    println!(
        "matrix: {} runs, {} probes skipped (need root), {} failures",
        tally.run,
        tally.skipped,
        tally.failures.len()
    );
    failures.extend(tally.failures);
    if filter.is_none() {
        for (name, f) in [
            ("refused plans", refused_plans as fn() -> Vec<String>),
            ("production errnos", production),
        ] {
            let f = f();
            println!("{name}: {} failures", f.len());
            failures.extend(f);
        }
    }
    println!("finished in {:.1}s", started.elapsed().as_secs_f32());
    for f in &failures {
        println!("FAIL {f}");
    }
    if failures.is_empty() {
        println!("ALL PASSED");
        0
    } else {
        1
    }
}
