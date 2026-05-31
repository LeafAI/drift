//! Logging module bindings for Drift Script.
//!
//! Provides: `info`, `warn`, `error`, `debug`.

use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};

use crate::require_string;

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("info", native_log_info()),
        ("warn", native_log_warn()),
        ("error", native_log_error()),
        ("debug", native_log_debug()),
    ]
}

fn native_log_info() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let message = match require_string(&args, 0, "log.info") {
                Ok(m) => m,
                Err(e) => return e,
            };
            tracing::info!("[drift-script] {}", message);
            DriftValue::Undefined
        })
    })
}

fn native_log_warn() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let message = match require_string(&args, 0, "log.warn") {
                Ok(m) => m,
                Err(e) => return e,
            };
            tracing::warn!("[drift-script] {}", message);
            DriftValue::Undefined
        })
    })
}

fn native_log_error() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let message = match require_string(&args, 0, "log.error") {
                Ok(m) => m,
                Err(e) => return e,
            };
            tracing::error!("[drift-script] {}", message);
            DriftValue::Undefined
        })
    })
}

fn native_log_debug() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let message = match require_string(&args, 0, "log.debug") {
                Ok(m) => m,
                Err(e) => return e,
            };
            tracing::debug!("[drift-script] {}", message);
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
    async fn test_log_info_returns_undefined() {
        let result = call_native(
            &native_log_info(),
            vec![DriftValue::String(Arc::new("test info".to_string()))],
        )
        .await;
        assert!(matches!(result, DriftValue::Undefined));
    }

    #[tokio::test]
    async fn test_log_warn_returns_undefined() {
        let result = call_native(
            &native_log_warn(),
            vec![DriftValue::String(Arc::new("test warn".to_string()))],
        )
        .await;
        assert!(matches!(result, DriftValue::Undefined));
    }

    #[tokio::test]
    async fn test_log_error_returns_undefined() {
        let result = call_native(
            &native_log_error(),
            vec![DriftValue::String(Arc::new("test error".to_string()))],
        )
        .await;
        assert!(matches!(result, DriftValue::Undefined));
    }

    #[tokio::test]
    async fn test_log_debug_returns_undefined() {
        let result = call_native(
            &native_log_debug(),
            vec![DriftValue::String(Arc::new("test debug".to_string()))],
        )
        .await;
        assert!(matches!(result, DriftValue::Undefined));
    }

    #[tokio::test]
    async fn test_log_info_missing_arg() {
        let result = call_native(&native_log_info(), vec![]).await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }

    #[tokio::test]
    async fn test_log_error_wrong_type() {
        let result = call_native(
            &native_log_error(),
            vec![DriftValue::Number(42.0)],
        )
        .await;
        if let DriftValue::Object(map) = result {
            assert!(map.get("error").is_some());
        } else {
            panic!("expected error object");
        }
    }
}
