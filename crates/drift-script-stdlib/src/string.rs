//! String utility bindings for Drift Script.
//!
//! Provides: `indexOf`, `contains`, `split`, `trim`, `startsWith`,
//! `endsWith`, `replace`, `replaceAll`, `replaceRegex`, `replaceAllRegex`,
//! `slice`, `length`, `toLowerCase`, `toUpperCase`.

use std::sync::Arc;

use drift_script::{DriftValue, NativeFn};
use regex::Regex;

use crate::{error_object, require_string};

pub fn all_bindings() -> Vec<(&'static str, NativeFn)> {
    vec![
        ("indexOf", native_index_of()),
        ("contains", native_contains()),
        ("split", native_split()),
        ("trim", native_trim()),
        ("startsWith", native_starts_with()),
        ("endsWith", native_ends_with()),
        ("replace", native_replace()),
        ("replaceAll", native_replace_all()),
        ("replaceRegex", native_replace_regex()),
        ("replaceAllRegex", native_replace_all_regex()),
        ("slice", native_slice()),
        ("length", native_length()),
        ("toLowerCase", native_to_lower_case()),
        ("toUpperCase", native_to_upper_case()),
    ]
}

fn require_usize(args: &[DriftValue], index: usize, name: &str) -> Result<usize, DriftValue> {
    match args.get(index) {
        Some(DriftValue::Number(n)) if *n >= 0.0 => Ok(*n as usize),
        Some(_) => Err(error_object(&format!(
            "{}: expected non-negative number at position {}",
            name, index
        ))),
        None => Ok(0),
    }
}

fn native_index_of() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.indexOf") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let search = match require_string(&args, 1, "string.indexOf") {
                Ok(s) => s,
                Err(e) => return e,
            };
            match s.find(&search) {
                Some(i) => DriftValue::Number(i as f64),
                None => DriftValue::Number(-1.0),
            }
        })
    })
}

fn native_contains() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.contains") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let search = match require_string(&args, 1, "string.contains") {
                Ok(s) => s,
                Err(e) => return e,
            };
            DriftValue::Bool(s.contains(&search))
        })
    })
}

fn native_split() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.split") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let delim = match require_string(&args, 1, "string.split") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let parts: Vec<DriftValue> =
                s.split(&delim).map(|p| DriftValue::String(Arc::new(p.to_string()))).collect();
            DriftValue::Array(parts)
        })
    })
}

fn native_trim() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.trim") {
                Ok(s) => s,
                Err(e) => return e,
            };
            DriftValue::String(Arc::new(s.trim().to_string()))
        })
    })
}

fn native_starts_with() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.startsWith") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let prefix = match require_string(&args, 1, "string.startsWith") {
                Ok(s) => s,
                Err(e) => return e,
            };
            DriftValue::Bool(s.starts_with(&prefix))
        })
    })
}

fn native_ends_with() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.endsWith") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let suffix = match require_string(&args, 1, "string.endsWith") {
                Ok(s) => s,
                Err(e) => return e,
            };
            DriftValue::Bool(s.ends_with(&suffix))
        })
    })
}

fn native_replace() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.replace") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let from = match require_string(&args, 1, "string.replace") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let to = match require_string(&args, 2, "string.replace") {
                Ok(s) => s,
                Err(e) => return e,
            };
            DriftValue::String(Arc::new(s.replacen(&from, &to, 1)))
        })
    })
}

fn native_replace_all() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.replaceAll") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let from = match require_string(&args, 1, "string.replaceAll") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let to = match require_string(&args, 2, "string.replaceAll") {
                Ok(s) => s,
                Err(e) => return e,
            };
            DriftValue::String(Arc::new(s.replace(&from, &to)))
        })
    })
}

fn native_replace_regex() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.replaceRegex") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let pattern = match args.get(1) {
                Some(DriftValue::Regex { pattern, .. }) => pattern.clone(),
                Some(DriftValue::String(p)) => p.to_string(),
                _ => {
                    return error_object(
                        "string.replaceRegex: second argument must be a regex or string",
                    );
                }
            };
            let replacement = match require_string(&args, 2, "string.replaceRegex") {
                Ok(s) => s,
                Err(e) => return e,
            };
            match Regex::new(&pattern) {
                Ok(re) => DriftValue::String(Arc::new(re.replace(&s, &replacement).to_string())),
                Err(e) => error_object(&format!("string.replaceRegex: invalid regex: {}", e)),
            }
        })
    })
}

fn native_replace_all_regex() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.replaceAllRegex") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let pattern = match args.get(1) {
                Some(DriftValue::Regex { pattern, .. }) => pattern.clone(),
                Some(DriftValue::String(p)) => p.to_string(),
                _ => {
                    return error_object(
                        "string.replaceAllRegex: second argument must be a regex or string",
                    );
                }
            };
            let replacement = match require_string(&args, 2, "string.replaceAllRegex") {
                Ok(s) => s,
                Err(e) => return e,
            };
            match Regex::new(&pattern) {
                Ok(re) => {
                    DriftValue::String(Arc::new(re.replace_all(&s, &replacement).to_string()))
                }
                Err(e) => error_object(&format!("string.replaceAllRegex: invalid regex: {}", e)),
            }
        })
    })
}

fn native_slice() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.slice") {
                Ok(s) => s,
                Err(e) => return e,
            };
            let start = match require_usize(&args, 1, "string.slice") {
                Ok(n) => n,
                Err(e) => return e,
            };
            let end = match args.get(2) {
                Some(DriftValue::Number(n)) if *n >= 0.0 => *n as usize,
                Some(_) => {
                    return error_object(
                        "string.slice: expected non-negative number at position 2",
                    );
                }
                None => s.len(),
            };

            let chars: Vec<char> = s.chars().collect();
            let start = start.min(chars.len());
            let end = end.min(chars.len());
            if start >= end {
                return DriftValue::String(Arc::new(String::new()));
            }
            DriftValue::String(Arc::new(chars[start..end].iter().collect()))
        })
    })
}

fn native_length() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.length") {
                Ok(s) => s,
                Err(e) => return e,
            };
            DriftValue::Number(s.chars().count() as f64)
        })
    })
}

fn native_to_lower_case() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.toLowerCase") {
                Ok(s) => s,
                Err(e) => return e,
            };
            DriftValue::String(Arc::new(s.to_lowercase()))
        })
    })
}

fn native_to_upper_case() -> NativeFn {
    Arc::new(|args| {
        Box::pin(async move {
            let s = match require_string(&args, 0, "string.toUpperCase") {
                Ok(s) => s,
                Err(e) => return e,
            };
            DriftValue::String(Arc::new(s.to_uppercase()))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(f: &NativeFn, args: Vec<DriftValue>) -> DriftValue {
        f(args).await
    }

    fn s(v: &str) -> DriftValue {
        DriftValue::String(Arc::new(v.to_string()))
    }

    // ── indexOf ──────────────────────────────────────────────

    #[tokio::test]
    async fn test_index_of_found() {
        let result = call(&native_index_of(), vec![s("hello"), s("ll")]).await;
        assert!(matches!(result, DriftValue::Number(2.0)));
    }

    #[tokio::test]
    async fn test_index_of_not_found() {
        let result = call(&native_index_of(), vec![s("hello"), s("x")]).await;
        assert!(matches!(result, DriftValue::Number(-1.0)));
    }

    // ── contains ─────────────────────────────────────────────

    #[tokio::test]
    async fn test_contains_true() {
        let result = call(&native_contains(), vec![s("hello"), s("ell")]).await;
        assert!(matches!(result, DriftValue::Bool(true)));
    }

    #[tokio::test]
    async fn test_contains_false() {
        let result = call(&native_contains(), vec![s("hello"), s("x")]).await;
        assert!(matches!(result, DriftValue::Bool(false)));
    }

    // ── split ────────────────────────────────────────────────

    #[tokio::test]
    async fn test_split() {
        let result = call(&native_split(), vec![s("a,b,c"), s(",")]).await;
        match result {
            DriftValue::Array(arr) => assert_eq!(arr.len(), 3),
            _ => panic!("expected array"),
        }
    }

    #[tokio::test]
    async fn test_split_no_delimiter() {
        let result = call(&native_split(), vec![s("hello"), s(",")]).await;
        match result {
            DriftValue::Array(arr) => assert_eq!(arr.len(), 1),
            _ => panic!("expected array"),
        }
    }

    // ── trim ─────────────────────────────────────────────────

    #[tokio::test]
    async fn test_trim() {
        let result = call(&native_trim(), vec![s("  hello  ")]).await;
        match result {
            DriftValue::String(v) => assert_eq!(v.as_ref(), "hello"),
            _ => panic!("expected string"),
        }
    }

    // ── startsWith / endsWith ────────────────────────────────

    #[tokio::test]
    async fn test_starts_with() {
        let result = call(&native_starts_with(), vec![s("hello"), s("he")]).await;
        assert!(matches!(result, DriftValue::Bool(true)));

        let result = call(&native_starts_with(), vec![s("hello"), s("lo")]).await;
        assert!(matches!(result, DriftValue::Bool(false)));
    }

    #[tokio::test]
    async fn test_ends_with() {
        let result = call(&native_ends_with(), vec![s("hello"), s("lo")]).await;
        assert!(matches!(result, DriftValue::Bool(true)));

        let result = call(&native_ends_with(), vec![s("hello"), s("he")]).await;
        assert!(matches!(result, DriftValue::Bool(false)));
    }

    // ── replace / replaceAll ─────────────────────────────────

    #[tokio::test]
    async fn test_replace() {
        let result = call(&native_replace(), vec![s("foo bar foo"), s("foo"), s("baz")]).await;
        match result {
            DriftValue::String(v) => assert_eq!(v.as_ref(), "baz bar foo"),
            _ => panic!("expected string"),
        }
    }

    #[tokio::test]
    async fn test_replace_all() {
        let result = call(&native_replace_all(), vec![s("foo bar foo"), s("foo"), s("baz")]).await;
        match result {
            DriftValue::String(v) => assert_eq!(v.as_ref(), "baz bar baz"),
            _ => panic!("expected string"),
        }
    }

    // ── slice ────────────────────────────────────────────────

    #[tokio::test]
    async fn test_slice() {
        let result = call(
            &native_slice(),
            vec![s("hello"), DriftValue::Number(1.0), DriftValue::Number(4.0)],
        )
        .await;
        match result {
            DriftValue::String(v) => assert_eq!(v.as_ref(), "ell"),
            _ => panic!("expected string"),
        }
    }

    #[tokio::test]
    async fn test_slice_no_end() {
        let result = call(&native_slice(), vec![s("hello"), DriftValue::Number(2.0)]).await;
        match result {
            DriftValue::String(v) => assert_eq!(v.as_ref(), "llo"),
            _ => panic!("expected string"),
        }
    }

    // ── length ───────────────────────────────────────────────

    #[tokio::test]
    async fn test_length() {
        let result = call(&native_length(), vec![s("hello")]).await;
        assert!(matches!(result, DriftValue::Number(5.0)));
    }

    #[tokio::test]
    async fn test_length_unicode() {
        let result = call(&native_length(), vec![s("你好")]).await;
        assert!(matches!(result, DriftValue::Number(2.0)));
    }

    // ── toLowerCase / toUpperCase ────────────────────────────

    #[tokio::test]
    async fn test_to_lower_case() {
        let result = call(&native_to_lower_case(), vec![s("Hello")]).await;
        match result {
            DriftValue::String(v) => assert_eq!(v.as_ref(), "hello"),
            _ => panic!("expected string"),
        }
    }

    #[tokio::test]
    async fn test_to_upper_case() {
        let result = call(&native_to_upper_case(), vec![s("Hello")]).await;
        match result {
            DriftValue::String(v) => assert_eq!(v.as_ref(), "HELLO"),
            _ => panic!("expected string"),
        }
    }

    // ── error cases ──────────────────────────────────────────

    #[tokio::test]
    async fn test_missing_args() {
        let result = call(&native_index_of(), vec![s("hello")]).await;
        match result {
            DriftValue::Object(map) => assert!(map.contains_key("error")),
            _ => panic!("expected error"),
        }
    }

    #[tokio::test]
    async fn test_wrong_type() {
        let result = call(&native_index_of(), vec![DriftValue::Number(1.0), s("x")]).await;
        match result {
            DriftValue::Object(map) => assert!(map.contains_key("error")),
            _ => panic!("expected error"),
        }
    }
}
