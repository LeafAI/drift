//! Environment for variable bindings in Drift Script interpreter

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use crate::value::DriftValue;

/// Trait for providers of host bindings that can be injected into an Environment.
pub trait BindingProvider: Send + Sync {
    /// Returns the name of this binding provider.
    fn name(&self) -> &str;

    /// Injects bindings into the given environment.
    fn inject(&self, env: &Arc<Environment>);
}

/// Registry for managing and injecting multiple binding providers.
#[derive(Default)]
pub struct BindingRegistry {
    providers: Vec<Box<dyn BindingProvider>>,
}

impl BindingRegistry {
    /// Creates a new empty BindingRegistry.
    pub fn new() -> Self {
        Self { providers: Vec::new() }
    }

    /// Registers a binding provider.
    pub fn register(&mut self, provider: Box<dyn BindingProvider>) {
        self.providers.push(provider);
    }

    /// Injects all registered providers into the given environment.
    pub fn inject_all(&self, env: &Arc<Environment>) {
        for provider in &self.providers {
            provider.inject(env);
        }
    }

    /// Returns the number of registered providers.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// Returns true if no providers are registered.
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

#[derive(Debug, Clone)]
pub enum Binding {
    Const(DriftValue),
    Let(DriftValue),
    Var(DriftValue),
}

impl Binding {
    pub fn get_value(&self) -> &DriftValue {
        match self {
            Binding::Const(v) | Binding::Let(v) | Binding::Var(v) => v,
        }
    }

    pub fn is_mutable(&self) -> bool {
        matches!(self, Binding::Let(_) | Binding::Var(_))
    }

    pub fn set_value(&mut self, value: DriftValue) -> bool {
        match self {
            Binding::Const(_) => false,
            Binding::Let(v) | Binding::Var(v) => {
                *v = value;
                true
            }
        }
    }

    /// Overwrites the contained value regardless of mutability. Used only for
    /// in-place mutation of a binding's *contents* (e.g. `const a = {}; a.b = 1`),
    /// which JS permits even though rebinding `a` itself is forbidden.
    pub fn set_value_in_place(&mut self, value: DriftValue) {
        match self {
            Binding::Const(v) | Binding::Let(v) | Binding::Var(v) => *v = value,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Environment {
    parent: Option<Arc<Environment>>,
    bindings: Arc<Mutex<HashMap<String, Binding>>>,
    exported: Arc<Mutex<HashMap<String, DriftValue>>>,
}

impl Environment {
    pub fn new() -> Self {
        Self {
            parent: None,
            bindings: Arc::new(Mutex::new(HashMap::new())),
            exported: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn new_with_parent(parent: Arc<Environment>) -> Self {
        Self {
            parent: Some(parent),
            bindings: Arc::new(Mutex::new(HashMap::new())),
            exported: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn child_scope(self: &Arc<Self>) -> Arc<Environment> {
        Arc::new(Environment::new_with_parent(self.clone()))
    }

    pub fn define_const(&self, name: String, value: DriftValue) {
        self.bindings.lock().unwrap().insert(name, Binding::Const(value));
    }

    pub fn define_let(&self, name: String, value: DriftValue) {
        self.bindings.lock().unwrap().insert(name, Binding::Let(value));
    }

    pub fn define_var(&self, name: String, value: DriftValue) {
        self.bindings.lock().unwrap().insert(name, Binding::Var(value));
    }

    pub fn get(&self, name: &str) -> Option<DriftValue> {
        let bindings = self.bindings.lock().unwrap();
        if let Some(binding) = bindings.get(name) {
            return Some(binding.get_value().clone());
        }
        drop(bindings);

        if let Some(parent) = &self.parent { parent.get(name) } else { None }
    }

    pub fn set(&self, name: &str, value: DriftValue) -> bool {
        let mut bindings = self.bindings.lock().unwrap();
        if let Some(binding) = bindings.get_mut(name) {
            return binding.set_value(value);
        }
        drop(bindings);

        if let Some(parent) = &self.parent { parent.set(name, value) } else { false }
    }

    /// Writes `value` back to an existing binding, bypassing the const guard.
    /// Used when mutating the *contents* of a const object/array binding via a
    /// member/index assignment; the binding itself is not being rebound.
    pub fn update_in_place(&self, name: &str, value: DriftValue) -> bool {
        let mut bindings = self.bindings.lock().unwrap();
        if let Some(binding) = bindings.get_mut(name) {
            binding.set_value_in_place(value);
            return true;
        }
        drop(bindings);

        if let Some(parent) = &self.parent {
            parent.update_in_place(name, value)
        } else {
            false
        }
    }

    pub fn has_local(&self, name: &str) -> bool {
        self.bindings.lock().unwrap().contains_key(name)
    }

    pub fn mark_exported(&self, name: String, value: DriftValue) {
        self.exported.lock().unwrap().insert(name, value);
    }

    pub fn get_exported(&self, name: &str) -> Option<DriftValue> {
        self.exported.lock().unwrap().get(name).cloned()
    }

    pub fn get_all_exported(&self) -> HashMap<String, DriftValue> {
        self.exported.lock().unwrap().clone()
    }
}

impl Default for Environment {
    fn default() -> Self {
        Self::new()
    }
}
