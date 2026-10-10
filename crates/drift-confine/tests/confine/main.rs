//! Integration tests for `drift-confine`: the real thing, in a real process, on a real kernel.
//!
//! This is a custom test runner (`harness = false`) because confinement is irreversible: every
//! check runs in a freshly started child that confines itself and then reports what it can and
//! cannot do. The parent, which stays unconfined, judges the report.
//!
//! Each layer is proved on its own, in three steps that together mean the test cannot pass by
//! accident:
//!
//! 1. with **no** confinement the attack succeeds (so the attack is real in this environment);
//! 2. with **only that layer**, the attack fails, and fails with the layer's own signature
//!    (Landlock's `EACCES`/`EXDEV`; a sentinel errno that only our seccomp filter returns);
//! 3. with **everything**, the attack still fails and the operations a worker needs still work.
//!
//! Needs Linux, and must run as an ordinary user for the main suite (see
//! `scripts/docker-test.sh`, which also runs the root-only capability suites in containers).

#[cfg(not(target_os = "linux"))]
fn main() {
    println!(
        "drift-confine integration tests need Linux; run crates/drift-confine/scripts/docker-test.sh"
    );
}

#[cfg(target_os = "linux")]
mod child;
#[cfg(target_os = "linux")]
mod env;
#[cfg(target_os = "linux")]
mod probes;
#[cfg(target_os = "linux")]
mod suites;

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--child") => return child::run(&args[1..]),
        Some("--grandchild") => return child::grandchild(&args[1..]),
        Some("--refuse") => return child::refuse(&args[1..]),
        Some("--production") => return child::production(&args[1..]),
        _ => {}
    }
    std::process::exit(suites::run(&args));
}
