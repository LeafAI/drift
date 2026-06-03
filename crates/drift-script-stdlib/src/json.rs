//! JSON module bindings for Drift Script.
//!
//! Provides: `parse` (JSON string → DriftValue),
//! `stringify` (DriftValue → JSON string).

use std::collections::HashMap;
use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};

use crate::{error_object, require_string};

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("parse", native_json_parse()),
        ("stringify", native_json_stringify()),
    ]
}

fn json_to_drift(value: serde_json::Value) -> DriftValue {
    match value {
        serde_json::Value::Null => DriftValue::Null,
        serde_json::Value::Bool(b) => DriftValue::Bool(b),
        serde_json::Value::Number(n) => {
            n.as_f64().map_or(DriftValue::Null, |f| DriftValue::Number(f))
        }
        serde_json::Value::String(s) => DriftValue::String(Arc::new(s)),
        serde_json::Value::Array(arr) => {
            DriftValue::Array(arr.into_iter().map(json_to_drift).collect())
        }
        serde_json::Value::Object(obj) => {
            let mut map = HashMap::new();
            for (k, v) in obj {
                map.insert(k, json_to_drift(v));
            }
            DriftValue::Object(map)
        }
    }
}

fn drift_to_json(value: &DriftValue) -> Result<serde_json::Value, String> {
    match value {
        DriftValue::Null | DriftValue::Undefined => Ok(serde_json::Value::Null),
        DriftValue::Bool(b) => Ok(serde_json::Value::Bool(*b)),
        DriftValue::Number(n) => {
            if n.is_finite() {
                // Preserve integer representation for whole numbers
                if n.fract() == 0.0 && n.abs() < (1i64 << 53) as f64 {
                    Ok(serde_json::Value::Number(serde_json::Number::from(*n as i64)))
                } else {
                    serde_json::Number::from_f64(*n)
                        .map(serde_json::Value::Number)
                        .ok_or_else(|| format!("json.stringify: cannot represent number {}", n))
                }
            } else {
                Ok(serde_json::Value::Null)
            }
        }
        DriftValue::String(s) => Ok(serde_json::Value::String(s.to_string())),
        DriftValue::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                out.push(drift_to_json(v)?);
            }
            Ok(serde_json::Value::Array(out))
        }
        DriftValue::Object(obj) => {
            let mut map = serde_json::Map::new();
            for (k, v) in obj {
                map.insert(k.clone(), drift_to_json(v)?);
            }
            Ok(serde_json::Value::Object(map))
        }
        DriftValue::Function(_) => {
            Err("json.stringify: cannot serialize function".to_string())
        }
        DriftValue::NativeFunction(_) => {
            Err("json.stringify: cannot serialize native function".to_string())
        }
        DriftValue::Promise(_) => {
            Err("json.stringify: cannot serialize promise".to_string())
        }
        DriftValue::Regex { pattern, flags } => {
            Ok(serde_json::Value::String(format!("/{}/{}", pattern, flags)))
        }
    }
}

fn native_json_parse() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let input = match require_string(&args, 0, "json.parse") {
                Ok(s) => s,
                Err(e) => return e,
            };

            match serde_json::from_str::<serde_json::Value>(&input) {
                Ok(value) => json_to_drift(value),
                Err(e) => error_object(&format!("json.parse: invalid JSON: {}", e)),
            }
        })
    })
}

fn native_json_stringify() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let value = match args.first() {
                Some(v) => v,
                None => return error_object("json.stringify: expected a value argument"),
            };

            let pretty = match args.get(1) {
                Some(DriftValue::Number(n)) if *n > 0.0 => true,
                Some(DriftValue::Bool(true)) => true,
                _ => false,
            };

            let json_val = match drift_to_json(value) {
                Ok(v) => v,
                Err(e) => return error_object(&e),
            };

            let output = if pretty {
                serde_json::to_string_pretty(&json_val)
            } else {
                serde_json::to_string(&json_val)
            };

            match output {
                Ok(s) => DriftValue::String(Arc::new(s)),
                Err(e) => error_object(&format!("json.stringify: serialization failed: {}", e)),
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(f: &NativeFn, args: Vec<DriftValue>) -> DriftValue {
        f(args).await
    }

    #[tokio::test]
    async fn test_parse_object() {
        let result = call(
            &native_json_parse(),
            vec![DriftValue::String(Arc::new(
                r#"{"name":"test","count":42}"#.to_string(),
            ))],
        )
        .await;

        match result {
            DriftValue::Object(map) => {
                match map.get("name").unwrap() {
                    DriftValue::String(s) => assert_eq!(s.as_ref(), "test"),
                    _ => panic!("expected string"),
                }
                match map.get("count").unwrap() {
                    DriftValue::Number(n) => assert_eq!(*n, 42.0),
                    _ => panic!("expected number"),
                }
            }
            _ => panic!("expected object"),
        }
    }

    #[tokio::test]
    async fn test_parse_array() {
        let result = call(
            &native_json_parse(),
            vec![DriftValue::String(Arc::new("[1,2,3]".to_string()))],
        )
        .await;

        match result {
            DriftValue::Array(arr) => {
                assert_eq!(arr.len(), 3);
                assert!(matches!(arr[0], DriftValue::Number(1.0)));
            }
            _ => panic!("expected array"),
        }
    }

    #[tokio::test]
    async fn test_parse_nested() {
        let result = call(
            &native_json_parse(),
            vec![DriftValue::String(Arc::new(
                r#"{"items":[{"id":1},{"id":2}]}"#.to_string(),
            ))],
        )
        .await;

        match result {
            DriftValue::Object(map) => {
                match map.get("items").unwrap() {
                    DriftValue::Array(arr) => assert_eq!(arr.len(), 2),
                    _ => panic!("expected nested array"),
                }
            }
            _ => panic!("expected object"),
        }
    }

    #[tokio::test]
    async fn test_parse_invalid() {
        let result = call(
            &native_json_parse(),
            vec![DriftValue::String(Arc::new("not json".to_string()))],
        )
        .await;

        match result {
            DriftValue::Object(map) => assert!(map.contains_key("error")),
            _ => panic!("expected error object"),
        }
    }

    #[tokio::test]
    async fn test_parse_empty_string() {
        let result = call(
            &native_json_parse(),
            vec![DriftValue::String(Arc::new("".to_string()))],
        )
        .await;

        match result {
            DriftValue::Object(map) => assert!(map.contains_key("error")),
            _ => panic!("expected error object"),
        }
    }

    #[tokio::test]
    async fn test_stringify_object() {
        let mut map = HashMap::new();
        map.insert("key".to_string(), DriftValue::String(Arc::new("value".to_string())));

        let result = call(&native_json_stringify(), vec![DriftValue::Object(map)]).await;

        match result {
            DriftValue::String(s) => {
                let parsed: serde_json::Value = serde_json::from_str(&s).unwrap();
                assert_eq!(parsed["key"], "value");
            }
            _ => panic!("expected string"),
        }
    }

    #[tokio::test]
    async fn test_stringify_pretty() {
        let mut map = HashMap::new();
        map.insert("a".to_string(), DriftValue::Number(1.0));

        let result = call(
            &native_json_stringify(),
            vec![DriftValue::Object(map), DriftValue::Bool(true)],
        )
        .await;

        match result {
            DriftValue::String(s) => {
                assert!(s.contains('\n'));
                assert!(s.contains("  "));
            }
            _ => panic!("expected pretty string"),
        }
    }

    #[tokio::test]
    async fn test_stringify_pretty_number() {
        let mut map = HashMap::new();
        map.insert("a".to_string(), DriftValue::Number(1.0));

        let result = call(
            &native_json_stringify(),
            vec![DriftValue::Object(map), DriftValue::Number(2.0)],
        )
        .await;

        match result {
            DriftValue::String(s) => {
                assert!(s.contains('\n'));
            }
            _ => panic!("expected pretty string"),
        }
    }

    #[tokio::test]
    async fn test_stringify_function_errors() {
        let drift_fn = drift_script::DriftFunction {
            name: Some("f".to_string()),
            async_: false,
            params: vec![],
            body: vec![],
            closure: Arc::new(drift_script::Environment::new()),
            compiled_chunk: None,
            compiled_upvalues: vec![],
        };

        let result = call(
            &native_json_stringify(),
            vec![DriftValue::Function(drift_fn)],
        )
        .await;

        match result {
            DriftValue::Object(map) => assert!(map.contains_key("error")),
            _ => panic!("expected error object"),
        }
    }

    #[tokio::test]
    async fn test_stringify_nan_is_null() {
        let result = call(
            &native_json_stringify(),
            vec![DriftValue::Number(f64::NAN)],
        )
        .await;

        match result {
            DriftValue::String(s) => assert_eq!(s.as_ref(), "null"),
            _ => panic!("expected string"),
        }
    }

    #[tokio::test]
    async fn test_roundtrip() {
        let original = r#"{"items":[1,2,3],"nested":{"key":"value"}}"#;
        let parsed = call(
            &native_json_parse(),
            vec![DriftValue::String(Arc::new(original.to_string()))],
        )
        .await;

        match &parsed {
            DriftValue::Object(_) => {}
            _ => panic!("expected object"),
        }

        let stringified = call(&native_json_stringify(), vec![parsed]).await;

        match stringified {
            DriftValue::String(s) => {
                let back: serde_json::Value = serde_json::from_str(&s).unwrap();
                let orig: serde_json::Value = serde_json::from_str(original).unwrap();
                assert_eq!(back, orig);
            }
            _ => panic!("expected string"),
        }
    }
}
