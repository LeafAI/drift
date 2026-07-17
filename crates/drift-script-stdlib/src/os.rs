//! OS module bindings for Drift Script.
//!
//! Provides: `sleep`, `exit`.

use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};

use crate::error_object;

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![("sleep", native_os_sleep()), ("exit", native_os_exit())]
}

/// Bindings for scripts embedded in a host process (the agent's `script_exec`
/// tool, workflow `script` steps). Identical to `all_bindings()` except
/// `os.exit` returns an error object instead of calling
/// `std::process::exit` — an embedded script terminating the whole agent
/// process would end the user's chat/ACP session without their asking.
pub fn embedded_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![("sleep", native_os_sleep()), ("exit", native_os_exit_embedded())]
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

            // `Duration::from_secs_f64` panics on NaN, negative, or overflowing
            // input. `NaN < 0.0` is false, so the explicit negative check is not
            // enough — use the fallible constructor so a hostile or accidental
            // `os.sleep(0/0)` / `os.sleep(1e308)` surfaces as a catchable error
            // instead of an uncatchable process abort.
            let duration = match tokio::time::Duration::try_from_secs_f64(ms / 1000.0) {
                Ok(d) => d,
                Err(_) => {
                    return error_object(
                        "os.sleep: duration must be a non-negative, finite number of milliseconds",
                    );
                }
            };

            tokio::time::sleep(duration).await;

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

fn native_os_exit_embedded() -> NativeFn {
    Arc::new(|_args| {
        Box::pin(async move {
            error_object(
                "os.exit: not available in embedded scripts (it would terminate the host agent process)",
            )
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
            assert!(map.contains_key("error"));
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_os_sleep_no_args() {
        let result = call_native(&native_os_sleep(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.contains_key("error"));
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_os_sleep_nan_returns_error_not_panic() {
        // `Duration::from_secs_f64(NaN)` panics; the guard must catch NaN
        // (which slips past `ms < 0.0`) and surface a catchable error instead.
        let result = call_native(&native_os_sleep(), vec![DriftValue::Number(f64::NAN)]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.contains_key("error"));
        } else {
            panic!("expected error object, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_os_sleep_overflow_returns_error_not_panic() {
        // A value large enough to overflow `Duration` must error, not abort.
        let result = call_native(&native_os_sleep(), vec![DriftValue::Number(f64::MAX)]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.contains_key("error"));
        } else {
            panic!("expected error object, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_os_exit_embedded_returns_error_instead_of_exiting() {
        // If this ever regresses to `std::process::exit`, the whole test
        // process dies here — the assertion below never being reached is the
        // failure mode being guarded against.
        let result =
            call_native(&native_os_exit_embedded(), vec![DriftValue::Number(0.0)]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.contains_key("error"));
        } else {
            panic!("expected error object, got {:?}", result);
        }
    }

    #[tokio::test]
    async fn test_os_sleep_wrong_type() {
        let result =
            call_native(&native_os_sleep(), vec![DriftValue::String(Arc::new("100".to_string()))])
                .await;
        if let DriftValue::Object(map) = result {
            assert!(map.contains_key("error"));
        } else {
            panic!("expected error object");
        }
    }
}
