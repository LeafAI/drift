//! Shell module bindings for Drift Script.
//!
//! Provides: `exec` (synchronous execution returning `{stdout, stderr, code}`),
//! `spawn` (background process execution).

use std::collections::HashMap;
use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};

use crate::{error_object, require_string};

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("exec", native_shell_exec()),
        ("spawn", native_shell_spawn()),
    ]
}

fn native_shell_exec() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let command = match require_string(&args, 0, "shell.exec") {
                Ok(c) => c,
                Err(e) => return e,
            };

            if command.trim().is_empty() {
                return error_object("shell.exec: command must not be empty");
            }

            let cwd = match args.get(1) {
                Some(DriftValue::String(s)) => Some(s.to_string()),
                _ => None,
            };

            let output = tokio::task::spawn_blocking({
                let command = command.clone();
                let cwd = cwd.clone();
                move || {
                    let mut cmd = std::process::Command::new("sh");
                    cmd.arg("-c").arg(&command);

                    if let Some(dir) = cwd {
                        cmd.current_dir(&dir);
                    }

                    cmd.output()
                }
            })
            .await;

            match output {
                Ok(Ok(output)) => {
                    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                    let code = output.status.code();

                    let mut map = HashMap::new();
                    map.insert(
                        "stdout".to_string(),
                        DriftValue::String(Arc::new(stdout)),
                    );
                    map.insert(
                        "stderr".to_string(),
                        DriftValue::String(Arc::new(stderr)),
                    );
                    map.insert(
                        "code".to_string(),
                        code.map_or(DriftValue::Null, |c| DriftValue::Number(c as f64)),
                    );
                    DriftValue::Object(map)
                }
                Ok(Err(e)) => error_object(&format!(
                    "shell.exec: failed to execute command: {}",
                    e
                )),
                Err(e) => error_object(&format!(
                    "shell.exec: spawn_blocking failed: {}",
                    e
                )),
            }
        })
    })
}

fn native_shell_spawn() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let command = match require_string(&args, 0, "shell.spawn") {
                Ok(c) => c,
                Err(e) => return e,
            };

            if command.trim().is_empty() {
                return error_object("shell.spawn: command must not be empty");
            }

            let cwd = match args.get(1) {
                Some(DriftValue::String(s)) => Some(s.to_string()),
                _ => None,
            };

            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c").arg(&command);

            if let Some(dir) = cwd {
                cmd.current_dir(&dir);
            }

            match cmd.spawn() {
                Ok(child) => {
                    let mut map = HashMap::new();
                    map.insert("pid".to_string(), DriftValue::Number(child.id() as f64));
                    map.insert("running".to_string(), DriftValue::Bool(true));
                    DriftValue::Object(map)
                }
                Err(e) => error_object(&format!(
                    "shell.spawn: failed to spawn command: {}",
                    e
                )),
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call_native(fn_: &NativeFn, args: Vec<DriftValue>) -> DriftValue {
        fn_(args).await
    }

    #[tokio::test]
    async fn test_shell_exec_echo() {
        let result = call_native(
            &native_shell_exec(),
            vec![DriftValue::String(Arc::new("echo hello".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("code"), Some(DriftValue::Number(0.0))));
            if let Some(DriftValue::String(stdout)) = map.get("stdout") {
                assert!(stdout.contains("hello"));
            } else {
                panic!("expected stdout string");
            }
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_shell_exec_exit_code() {
        let result = call_native(
            &native_shell_exec(),
            vec![DriftValue::String(Arc::new("exit 1".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("code"), Some(DriftValue::Number(1.0))));
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_shell_exec_stderr() {
        let result = call_native(
            &native_shell_exec(),
            vec![DriftValue::String(Arc::new("echo error >&2".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            if let Some(DriftValue::String(stderr)) = map.get("stderr") {
                assert!(stderr.contains("error"));
            } else {
                panic!("expected stderr string");
            }
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_shell_exec_with_cwd() {
        let result = call_native(
            &native_shell_exec(),
            vec![
                DriftValue::String(Arc::new("pwd".to_string())),
                DriftValue::String(Arc::new("/tmp".to_string())),
            ],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("code"), Some(DriftValue::Number(0.0))));
            if let Some(DriftValue::String(stdout)) = map.get("stdout") {
                assert!(stdout.trim().ends_with("tmp"));
            } else {
                panic!("expected stdout string");
            }
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_shell_exec_empty_command() {
        let result = call_native(
            &native_shell_exec(),
            vec![DriftValue::String(Arc::new("   ".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_shell_exec_missing_command() {
        let result = call_native(&native_shell_exec(), vec![]).await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_shell_exec_wrong_type() {
        let result = call_native(
            &native_shell_exec(),
            vec![DriftValue::Number(42.0)],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_shell_spawn_success() {
        let result = call_native(
            &native_shell_spawn(),
            vec![DriftValue::String(Arc::new("sleep 0.1".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("pid"), Some(DriftValue::Number(_))));
            assert!(matches!(map.get("running"), Some(DriftValue::Bool(true))));
        } else {
            panic!("expected object");
        }
    }

    #[tokio::test]
    async fn test_shell_spawn_empty_command() {
        let result = call_native(
            &native_shell_spawn(),
            vec![DriftValue::String(Arc::new("   ".to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_shell_spawn_missing_command() {
        let result = call_native(&native_shell_spawn(), vec![]).await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }
}
