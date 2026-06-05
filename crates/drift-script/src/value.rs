//! Value types for Drift Script interpreter

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::environment::Environment;
use crate::hir::{Param, Stmt};
use crate::promise::PromiseHandle;

pub type NativeFn = Arc<
    dyn Fn(Vec<DriftValue>) -> Pin<Box<dyn Future<Output = DriftValue> + Send>> + Send + Sync,
>;

#[derive(Clone)]
pub enum DriftValue {
    Null,
    Undefined,
    Bool(bool),
    Number(f64),
    String(Arc<String>),
    Array(Vec<DriftValue>),
    Object(HashMap<String, DriftValue>),
    Function(DriftFunction),
    NativeFunction(NativeFn),
    Promise(PromiseHandle),
    Regex { pattern: String, flags: String },
}

#[derive(Clone)]
pub struct DriftFunction {
    pub name: Option<String>,
    pub async_: bool,
    pub params: Vec<Param>,
    pub body: Vec<Stmt>,
    pub closure: Arc<Environment>,
    pub compiled_chunk: Option<Arc<crate::chunk::Chunk>>,
    pub compiled_upvalues: Vec<Arc<std::sync::Mutex<crate::chunk::Upvalue>>>,
}

impl DriftValue {
    pub fn is_truthy(&self) -> bool {
        match self {
            DriftValue::Null | DriftValue::Undefined => false,
            DriftValue::Bool(b) => *b,
            DriftValue::Number(n) => !n.is_nan() && *n != 0.0,
            DriftValue::String(s) => !s.is_empty(),
            DriftValue::Object(obj) => {
                // Error objects { success: false, ... } are falsy
                !matches!(obj.get("success"), Some(DriftValue::Bool(false)))
            }
            DriftValue::Array(_)
            | DriftValue::Function(_)
            | DriftValue::NativeFunction(_)
            | DriftValue::Promise(_)
            | DriftValue::Regex { .. } => true,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            DriftValue::Null => "null",
            DriftValue::Undefined => "undefined",
            DriftValue::Bool(_) => "boolean",
            DriftValue::Number(_) => "number",
            DriftValue::String(_) => "string",
            DriftValue::Array(_) => "array",
            DriftValue::Object(_) => "object",
            DriftValue::Function(_) => "function",
            DriftValue::NativeFunction(_) => "function",
            DriftValue::Promise(_) => "promise",
            DriftValue::Regex { .. } => "regex",
        }
    }

    pub fn to_number(&self) -> Option<f64> {
        match self {
            DriftValue::Number(n) => Some(*n),
            DriftValue::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            DriftValue::Null => Some(0.0),
            DriftValue::Undefined => Some(f64::NAN),
            DriftValue::String(s) => s.parse::<f64>().ok(),
            _ => None,
        }
    }

    pub fn to_string_value(&self) -> String {
        match self {
            DriftValue::Null => "null".to_string(),
            DriftValue::Undefined => "undefined".to_string(),
            DriftValue::Bool(b) => b.to_string(),
            DriftValue::Number(n) => {
                if n.fract() == 0.0 && !n.is_infinite() && !n.is_nan() {
                    (*n as i64).to_string()
                } else {
                    n.to_string()
                }
            }
            DriftValue::String(s) => s.to_string(),
            DriftValue::Array(arr) => {
                let items: Vec<String> = arr.iter().map(|v| v.to_string_value()).collect();
                format!("[{}]", items.join(", "))
            }
            DriftValue::Object(_) => "[object Object]".to_string(),
            DriftValue::Function(f) => {
                format!("[Function: {}]", f.name.as_deref().unwrap_or("anonymous"))
            }
            DriftValue::NativeFunction(_) => "[Function: native]".to_string(),
            DriftValue::Promise(_) => "[object Promise]".to_string(),
            DriftValue::Regex { pattern, flags } => format!("/{}/{}", pattern, flags),
        }
    }
}

impl fmt::Debug for DriftValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DriftValue::Null => write!(f, "null"),
            DriftValue::Undefined => write!(f, "undefined"),
            DriftValue::Bool(b) => write!(f, "{:?}", b),
            DriftValue::Number(n) => write!(f, "{:?}", n),
            DriftValue::String(s) => write!(f, "{:?}", s),
            DriftValue::Array(arr) => write!(f, "{:?}", arr),
            DriftValue::Object(obj) => write!(f, "{:?}", obj),
            DriftValue::Function(func) => write!(
                f,
                "Function({})",
                func.name.as_deref().unwrap_or("anonymous")
            ),
            DriftValue::NativeFunction(_) => write!(f, "NativeFunction"),
            DriftValue::Promise(_) => write!(f, "Promise"),
            DriftValue::Regex { pattern, flags } => write!(f, "/{}/{}", pattern, flags),
        }
    }
}

impl fmt::Display for DriftValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_string_value())
    }
}

impl PartialEq for DriftValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (DriftValue::Null, DriftValue::Null) => true,
            (DriftValue::Undefined, DriftValue::Undefined) => true,
            (DriftValue::Null, DriftValue::Undefined) => true,
            (DriftValue::Undefined, DriftValue::Null) => true,
            (DriftValue::Bool(a), DriftValue::Bool(b)) => a == b,
            (DriftValue::Number(a), DriftValue::Number(b)) => a == b,
            (DriftValue::String(a), DriftValue::String(b)) => a == b,
            (DriftValue::String(a), DriftValue::Number(b)) => {
                if let Ok(n) = a.parse::<f64>() {
                    n == *b
                } else {
                    false
                }
            }
            (DriftValue::Number(a), DriftValue::String(b)) => {
                if let Ok(n) = b.parse::<f64>() {
                    *a == n
                } else {
                    false
                }
            }
            (DriftValue::Array(a), DriftValue::Array(b)) => a == b,
            (DriftValue::Object(a), DriftValue::Object(b)) => a == b,
            _ => false,
        }
    }
}

impl fmt::Debug for DriftFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriftFunction")
            .field("name", &self.name)
            .field("async_", &self.async_)
            .field("params", &self.params)
            .field("body", &self.body)
            .finish()
    }
}
