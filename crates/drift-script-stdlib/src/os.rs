//! OS module bindings for Drift Script.
//!
//! Provides: `sleep`, `exit`.

use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};

use crate::error_object;

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![("sleep", native_os_sleep()), ("exit", native_os_exit())]
}

fn native_os_sleep() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let ms = match args.first() {
                Some(DriftValue::Number(n)) => *n,
                _ => {
                    return error_object("os.sleep: expected number argument (milliseconds)");
                }
            };

            if ms < 0.0 {
                return error_object("os.sleep: duration must be non-negative");
            }

            tokio::time::sleep(tokio::time::Duration::from_secs_f64(ms / 1000.0)).await;

            let mut map = std::collections::HashMap::new();
            map.insert("slept".to_string(), DriftValue::Number(ms));
            DriftValue::Object(map)
        })
    })
}

fn native_os_exit() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let code = match args.first() {
                Some(DriftValue::Number(n)) => *n as i32,
                None => 0,
                _ => {
                    return error_object("os.exit: expected number argument (exit code)");
                }
            };
            std::process::exit(code);
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    async fn call_native(fn_: &NativeFn, args: Vec<DriftValue>) -> DriftValue {
        fn_(args).await
    }

    #[tokio::test]
    async fn test_os_sleep_returns_slept() {
        let start = Instant::now();
        let result = call_native(&native_os_sleep(), vec![DriftValue::Number(50.0)]).await;
        let elapsed = start.elapsed();

        assert!(elapsed.as_millis() >= 40);

        if let DriftValue::Object(map) = result {
            assert!(matches!(map.get("slept"), Some(DriftValue::Number(n)) if *n == 50.0));
        } else {
            panic!("expected object, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_os_sleep_negative() {
        let result = call_native(&native_os_sleep(), vec![DriftValue::Number(-10.0)]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_os_sleep_no_args() {
        let result = call_native(&native_os_sleep(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_os_sleep_wrong_type() {
        let result = call_native(
            &native_os_sleep(),
            vec![DriftValue::String(Arc::new("100".to_string()))],
        )
        .await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }
}
