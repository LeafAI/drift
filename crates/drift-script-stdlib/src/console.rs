//! Console global object bindings for Drift Script.
//!
//! Provides: `log`, `error` — registered as the `console` global.

use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};

use crate::require_string;

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("log", native_console_log()),
        ("error", native_console_error()),
    ]
}

fn native_console_log() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let message = match require_string(&args, 0, "console.log") {
                Ok(m) => m,
                Err(e) => return e,
            };
            tracing::info!("[console] {}", message);
            DriftValue::Undefined
        })
    })
}

fn native_console_error() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let message = match require_string(&args, 0, "console.error") {
                Ok(m) => m,
                Err(e) => return e,
            };
            tracing::error!("[console] {}", message);
            DriftValue::Undefined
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
    async fn test_console_log_returns_undefined() {
        let result = call_native(
            &native_console_log(),
            vec![DriftValue::String(Arc::new("hello".to_string()))],
        )
        .await;
        assert!(matches!(result, DriftValue::Undefined));
    }

    #[tokio::test]
    async fn test_console_error_returns_undefined() {
        let result = call_native(
            &native_console_error(),
            vec![DriftValue::String(Arc::new("oops".to_string()))],
        )
        .await;
        assert!(matches!(result, DriftValue::Undefined));
    }

    #[tokio::test]
    async fn test_console_log_missing_arg() {
        let result = call_native(&native_console_log(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_console_error_wrong_type() {
        let result = call_native(
            &native_console_error(),
            vec![DriftValue::Bool(true)],
        )
        .await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }
}
