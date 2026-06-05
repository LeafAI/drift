//! Process module bindings for Drift Script.
//!
//! Provides: `cwd`, `chdir`.

use std::collections::HashMap;
use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};

use crate::{error_object, require_string};

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![("cwd", native_process_cwd()), ("chdir", native_process_chdir())]
}

fn native_process_cwd() -> NativeFn {
    Arc::new(|_args| {
        Box::pin(async move {
            match std::env::current_dir() {
                Ok(path) => {
                    let mut map = HashMap::new();
                    map.insert(
                        "cwd".to_string(),
                        DriftValue::String(Arc::new(path.display().to_string())),
                    );
                    DriftValue::Object(map)
                }
                Err(e) => error_object(&format!("process.cwd: {}", e)),
            }
        })
    })
}

fn native_process_chdir() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let path = match require_string(&args, 0, "process.chdir") {
                Ok(p) => p,
                Err(e) => return e,
            };

            match std::env::set_current_dir(&path) {
                Ok(()) => {
                    let new_cwd = std::env::current_dir()
                        .map(|p| p.display().to_string())
                        .unwrap_or(path);
                    let mut map = HashMap::new();
                    map.insert(
                        "cwd".to_string(),
                        DriftValue::String(Arc::new(new_cwd)),
                    );
                    DriftValue::Object(map)
                }
                Err(e) => error_object(&format!("process.chdir: {}", e)),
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
    async fn test_process_cwd_returns_path() {
        let result = call_native(&native_process_cwd(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.contains_key("cwd"));
            if let Some(DriftValue::String(s)) = map.get("cwd") {
                assert!(!s.is_empty());
            } else {
                panic!("expected string cwd");
            }
        } else {
            panic!("expected object, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_process_chdir_success() {
        let tmp = std::env::temp_dir();
        let result = call_native(
            &native_process_chdir(),
            vec![DriftValue::String(Arc::new(tmp.display().to_string()))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.contains_key("cwd"));
            if let Some(DriftValue::String(s)) = map.get("cwd") {
                // macOS symlinks: /var -> /private/var, use canonicalize
                let expected = std::fs::canonicalize(&tmp)
                    .unwrap_or_else(|_| tmp.clone())
                    .display()
                    .to_string();
                assert_eq!(s.as_str(), expected);
            } else {
                panic!("expected string cwd");
            }
        } else {
            panic!("expected object, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_process_chdir_nonexistent() {
        let result = call_native(
            &native_process_chdir(),
            vec![DriftValue::String(Arc::new(
                "/nonexistent/directory/path".to_string(),
            ))],
        )
        .await;

        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_process_chdir_missing_arg() {
        let result = call_native(&native_process_chdir(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }
}
