//! Drift Script Standard Library Bindings
//!
//! This crate provides B1 standard library bindings for the Drift Script
//! interpreter, including filesystem, shell, HTTP, logging, and console
//! modules. Each binding is registered through a `BindingRegistry` that
//! populates the interpreter environment with native functions.

pub mod console;
pub mod fs;
pub mod http;
pub mod json;
pub mod log;
pub mod object;
pub mod os;
pub mod process;
pub mod shell;
pub mod string;

use std::collections::HashMap;
use std::sync::Arc;

use drift_script::{DriftValue, Interpreter, NativeFn};

pub struct BindingRegistry {
    modules: HashMap<String, HashMap<String, NativeFn>>,
    globals: HashMap<String, DriftValue>,
}

impl BindingRegistry {
    pub fn new() -> Self {
        Self::with_os_bindings(os::all_bindings())
    }

    /// Registry for scripts embedded in a host process (the agent's
    /// `script_exec` tool, workflow `script` steps): identical to `new()`
    /// except `os.exit` returns an error object instead of terminating the
    /// process. Standalone `drift run` keeps `new()`, where exiting with a
    /// code is the expected CLI behavior.
    pub fn embedded() -> Self {
        Self::with_os_bindings(os::embedded_bindings())
    }

    fn with_os_bindings(os_bindings: Vec<(&'static str, NativeFn)>) -> Self {
        let mut registry = Self { modules: HashMap::new(), globals: HashMap::new() };
        registry.register_fs();
        registry.register_shell();
        registry.register_http();
        registry.register_json();
        registry.register_log();
        registry.register_module("os", os_bindings);
        registry.register_process();
        registry.register_object();
        registry.register_string();
        registry.register_console();
        registry
    }

    pub fn register_to(&self, interp: &Interpreter) {
        for (module_name, functions) in &self.modules {
            let mut module_map = HashMap::new();
            for (fn_name, native_fn) in functions {
                module_map
                    .insert(fn_name.clone(), DriftValue::NativeFunction(Arc::clone(native_fn)));
            }
            interp.env().define_const(module_name.clone(), DriftValue::Object(module_map));
        }

        for (name, value) in &self.globals {
            interp.env().define_const(name.clone(), value.clone());
        }
    }

    fn register_module(&mut self, module_name: &str, functions: Vec<(&str, NativeFn)>) {
        let map: HashMap<String, NativeFn> =
            functions.into_iter().map(|(name, func)| (name.to_string(), func)).collect();
        self.modules.insert(module_name.to_string(), map);
    }

    fn register_global(&mut self, name: &str, value: DriftValue) {
        self.globals.insert(name.to_string(), value);
    }

    fn register_fs(&mut self) {
        self.register_module("fs", fs::all_bindings());
    }

    fn register_shell(&mut self) {
        self.register_module("shell", shell::all_bindings());
    }

    fn register_string(&mut self) {
        self.register_module("string", string::all_bindings());
    }

    fn register_http(&mut self) {
        self.register_module("http", http::all_bindings());
    }

    fn register_json(&mut self) {
        self.register_module("json", json::all_bindings());
    }

    fn register_log(&mut self) {
        self.register_module("log", log::all_bindings());
    }

    fn register_process(&mut self) {
        self.register_module("process", process::all_bindings());
    }

    fn register_object(&mut self) {
        self.register_module("Object", object::all_bindings());
    }

    fn register_console(&mut self) {
        let bindings = console::all_bindings();
        let mut console_map = HashMap::new();
        for (name, native_fn) in bindings {
            console_map
                .insert(name.to_string(), DriftValue::NativeFunction(Arc::clone(&native_fn)));
        }
        self.register_global("console", DriftValue::Object(console_map));
    }
}

impl Default for BindingRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn require_string(args: &[DriftValue], index: usize, name: &str) -> Result<String, DriftValue> {
    match args.get(index) {
        Some(DriftValue::String(s)) => Ok(s.to_string()),
        Some(other) => Err(error_object(&format!(
            "{}: expected string argument at position {}, got {}",
            name,
            index,
            other.type_name()
        ))),
        None => Err(error_object(&format!("{}: missing argument at position {}", name, index))),
    }
}

fn error_object(message: &str) -> DriftValue {
    let mut map = HashMap::new();
    map.insert("error".to_string(), DriftValue::String(Arc::new(message.to_string())));
    DriftValue::Object(map)
}
