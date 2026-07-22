//! Integration tests that drive the *real* built-in tools through the public
//! `ToolRegistry` enforcement path (`execute_checked`) and the real SSRF guard.
//!
//! The unit tests in `lib.rs` exercise the permission machinery with mock
//! tools; these tests wire the actual `FileReadTool`, `FileGrepTool`, and
//! `WebFetchTool` into a configured registry and assert the opt-in security
//! features (allow/deny enforcement, recursive deny-skip, symlink-aware
//! canonicalization, and private-network blocking) behave end-to-end.

use drift_core::SessionContext;
use drift_core::permissions::PermissionSet;
use drift_tools::{FileGrepTool, FileReadTool, ToolRegistry, WebFetchTool};
use serde_json::json;
use tempfile::tempdir;

/// A real `file_read` through `execute_checked` runs when the path is allowed
/// and is blocked (without touching the filesystem) when explicitly denied.
#[test]
fn file_read_allow_deny_enforced_through_registry() {
    let dir = tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let allowed = base.join("ok.txt");
    let secret = base.join("secret.txt");
    std::fs::write(&allowed, "visible line\n").unwrap();
    std::fs::write(&secret, "secret line\n").unwrap();

    let mut registry = ToolRegistry::new();
    registry.register("file_read", FileReadTool);
    let mut perms = PermissionSet::new();
    perms.allow(format!("fs:read:{}*", base.to_string_lossy()));
    perms.deny(format!("fs:read:{}*", secret.to_string_lossy()));
    registry.set_permissions(perms);

    let allowed_input =
        json!({ "path": allowed.to_string_lossy(), "start_line": 1, "end_line": 1 });
    let ok =
        registry.execute_checked("file_read", &allowed_input, &SessionContext::test()).unwrap();
    assert_eq!(ok["content"].as_str().unwrap(), "visible line");

    let denied_input = json!({ "path": secret.to_string_lossy(), "start_line": 1, "end_line": 1 });
    let err = registry.execute_checked("file_read", &denied_input, &SessionContext::test());
    assert!(err.is_err(), "explicitly denied path must be rejected before execution");
}

/// `file_grep` recurses past the path it declares up front; an explicit
/// sub-path deny must subtract matching files from the results when routed
/// through `execute_checked` (which forwards the active `PermissionSet`).
#[test]
fn file_grep_skips_denied_subpath_through_registry() {
    let dir = tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let public = base.join("public.txt");
    let secret_dir = base.join("secret");
    std::fs::create_dir(&secret_dir).unwrap();
    let secret_file = secret_dir.join("hidden.txt");
    std::fs::write(&public, "needle here\n").unwrap();
    std::fs::write(&secret_file, "needle hidden\n").unwrap();

    let input = json!({ "path": base.to_string_lossy(), "pattern": "needle" });

    // Allow-only baseline: both files match.
    let mut allow_only = ToolRegistry::new();
    allow_only.register("file_grep", FileGrepTool);
    allow_only.set_permissions(PermissionSet::from_allowed_patterns([format!(
        "fs:read:{}*",
        base.to_string_lossy()
    )]));
    let baseline =
        allow_only.execute_checked("file_grep", &input, &SessionContext::test()).unwrap();
    assert_eq!(baseline["total_files"].as_u64().unwrap(), 2);

    // Explicit deny on the secret/ subtree: only the public file survives.
    let mut denied_registry = ToolRegistry::new();
    denied_registry.register("file_grep", FileGrepTool);
    let mut perms =
        PermissionSet::from_allowed_patterns([format!("fs:read:{}*", base.to_string_lossy())]);
    perms.deny(format!("fs:read:{}*", secret_dir.to_string_lossy()));
    denied_registry.set_permissions(perms);

    let result =
        denied_registry.execute_checked("file_grep", &input, &SessionContext::test()).unwrap();
    assert_eq!(result["total_files"].as_u64().unwrap(), 1);
    let only = result["files"][0]["file"].as_str().unwrap();
    assert!(only.contains("public.txt"));
    assert!(!only.contains("secret"));
}

/// Opt-in `set_canonicalize_paths(true)` rejects a symlink that sits on an
/// allowed path but resolves outside the allowed tree, while leaving the
/// default lexical contract permissive.
#[cfg(unix)]
#[test]
fn canonicalize_blocks_symlink_escape_through_registry() {
    let dir = tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let allowed = base.join("allowed");
    let secret = base.join("secret");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&secret).unwrap();
    let target = secret.join("target.txt");
    std::fs::write(&target, "escaped\n").unwrap();
    let link = allowed.join("link.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let input = json!({ "path": link.to_string_lossy(), "start_line": 1, "end_line": 1 });

    let make = |canonicalize: bool| {
        let mut registry = ToolRegistry::new();
        registry.register("file_read", FileReadTool);
        registry.set_permissions(PermissionSet::from_allowed_patterns([format!(
            "fs:read:{}*",
            allowed.to_string_lossy()
        )]));
        registry.set_canonicalize_paths(canonicalize);
        registry
    };

    // Lexical default: the symlink's declared path is under the allowed prefix.
    assert!(
        make(false).execute_checked("file_read", &input, &SessionContext::test()).is_ok(),
        "lexical default must stay backward compatible"
    );

    // Canonicalize mode: the resolved target escapes the allowed tree → blocked.
    assert!(
        make(true).execute_checked("file_read", &input, &SessionContext::test()).is_err(),
        "canonicalize mode must reject a symlink resolving outside the allowed set"
    );
}

/// `WebFetchTool::new(true)` enforces the SSRF guard: a loopback URL is
/// rejected by the tool before any socket is opened, even though the
/// `http:fetch:*` permission grants it.
#[test]
fn web_fetch_blocks_loopback_when_private_network_blocked() {
    let mut registry = ToolRegistry::new();
    registry.register("web_fetch", WebFetchTool::new(true));
    registry.set_permissions(PermissionSet::from_allowed_patterns(["http:fetch:*"]));

    let input = json!({ "url": "http://127.0.0.1:1/" });
    let err = registry
        .execute_checked("web_fetch", &input, &SessionContext::test())
        .expect_err("loopback fetch must be blocked when private-network blocking is on");
    let msg = err.to_string();
    assert!(
        msg.contains("private/internal") || msg.contains("blocked"),
        "error should explain the SSRF block, got: {msg}"
    );

    // Default (permissive) tool does not apply the guard — the request is
    // attempted (and fails on connection, not on policy), proving the block is
    // opt-in rather than always-on.
    let mut permissive = ToolRegistry::new();
    permissive.register("web_fetch", WebFetchTool::new(false));
    permissive.set_permissions(PermissionSet::from_allowed_patterns(["http:fetch:*"]));
    let permissive_err = permissive.execute_checked("web_fetch", &input, &SessionContext::test());
    assert!(
        permissive_err.is_err(),
        "connection to 127.0.0.1:1 should still fail, but not due to the SSRF guard"
    );
    let permissive_msg = permissive_err.unwrap_err().to_string();
    assert!(
        !permissive_msg.contains("private/internal"),
        "default tool must not apply the SSRF guard, got: {permissive_msg}"
    );
}
