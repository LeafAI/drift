//! Object utility bindings for Drift Script.
//!
//! Provides: `keys`, `values`, `entries`.

use std::collections::HashMap;
use std::sync::Arc;

use drift_script::value::{DriftValue, NativeFn};

use crate::error_object;

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("keys", native_keys()),
        ("values", native_values()),
        ("entries", native_entries()),
    ]
}

fn native_keys() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let map = match args.first() {
                Some(DriftValue::Object(map)) => map,
                Some(other) => {
                    return error_object(&format!(
                        "Object.keys: expected object argument, got {}",
                        other.type_name()
                    ));
                }
                None => {
                    return error_object("Object.keys: missing argument");
                }
            };
            let keys: Vec<DriftValue> = map
                .keys()
                .map(|k| DriftValue::String(Arc::new(k.clone())))
                .collect();
            DriftValue::Array(keys)
        })
    })
}

fn native_values() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let map = match args.first() {
                Some(DriftValue::Object(map)) => map,
                Some(other) => {
                    return error_object(&format!(
                        "Object.values: expected object argument, got {}",
                        other.type_name()
                    ));
                }
                None => {
                    return error_object("Object.values: missing argument");
                }
            };
            let values: Vec<DriftValue> = map.values().cloned().collect();
            DriftValue::Array(values)
        })
    })
}

fn native_entries() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let map = match args.first() {
                Some(DriftValue::Object(map)) => map,
                Some(other) => {
                    return error_object(&format!(
                        "Object.entries: expected object argument, got {}",
                        other.type_name()
                    ));
                }
                None => {
                    return error_object("Object.entries: missing argument");
                }
            };
            let entries: Vec<DriftValue> = map
                .iter()
                .map(|(k, v)| {
                    let mut entry = HashMap::new();
                    entry.insert("key".to_string(), DriftValue::String(Arc::new(k.clone())));
                    entry.insert("value".to_string(), v.clone());
                    DriftValue::Object(entry)
                })
                .collect();
            DriftValue::Array(entries)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(f: &NativeFn, args: Vec<DriftValue>) -> DriftValue {
        f(args).await
    }

    fn obj(pairs: Vec<(&str, DriftValue)>) -> DriftValue {
        let mut map = HashMap::new();
        for (k, v) in pairs {
            map.insert(k.to_string(), v);
        }
        DriftValue::Object(map)
    }

    #[tokio::test]
    async fn test_keys() {
        let result = call(
            &native_keys(),
            vec![obj(vec![
                ("a", DriftValue::Number(1.0)),
                ("b", DriftValue::Number(2.0)),
            ])],
        )
        .await;

        match result {
            DriftValue::Array(arr) => {
                let mut names: Vec<String> = arr
                    .into_iter()
                    .filter_map(|v| match v {
                        DriftValue::String(s) => Some(s.to_string()),
                        _ => None,
                    })
                    .collect();
                names.sort();
                assert_eq!(names, vec!["a", "b"]);
            }
            _ => panic!("expected array"),
        }
    }

    #[tokio::test]
    async fn test_values() {
        let result = call(
            &native_values(),
            vec![obj(vec![
                ("x", DriftValue::Number(10.0)),
                ("y", DriftValue::Number(20.0)),
            ])],
        )
        .await;

        match result {
            DriftValue::Array(arr) => {
                assert_eq!(arr.len(), 2);
                assert!(arr.contains(&DriftValue::Number(10.0)));
                assert!(arr.contains(&DriftValue::Number(20.0)));
            }
            _ => panic!("expected array"),
        }
    }

    #[tokio::test]
    async fn test_entries() {
        let result = call(
            &native_entries(),
            vec![obj(vec![
                ("a", DriftValue::Number(1.0)),
            ])],
        )
        .await;

        match result {
            DriftValue::Array(arr) => {
                assert_eq!(arr.len(), 1);
                match &arr[0] {
                    DriftValue::Object(entry) => {
                        assert_eq!(
                            entry.get("key").and_then(|v| match v {
                                DriftValue::String(s) => Some(s.as_str()),
                                _ => None,
                            }),
                            Some("a")
                        );
                        assert_eq!(
                            entry.get("value"),
                            Some(&DriftValue::Number(1.0))
                        );
                    }
                    _ => panic!("expected entry object"),
                }
            }
            _ => panic!("expected array"),
        }
    }

    #[tokio::test]
    async fn test_keys_not_object() {
        let result = call(&native_keys(), vec![DriftValue::String(Arc::new("hi".to_string()))]).await;
        match result {
            DriftValue::Object(map) => assert!(map.contains_key("error")),
            _ => panic!("expected error"),
        }
    }

    #[tokio::test]
    async fn test_keys_missing_arg() {
        let result = call(&native_keys(), vec![]).await;
        match result {
            DriftValue::Object(map) => assert!(map.contains_key("error")),
            _ => panic!("expected error"),
        }
    }
}
