//! Drift Script - An embedded scripting language for the Drift AI Agent Framework
//!
//! This crate provides the parser and High-level Intermediate Representation (HIR)
//! for Drift Script, which is a JavaScript-like language designed for writing
//! AI agent workflows and tool calls.

pub mod chunk;
pub mod compiler;
pub mod environment;
pub mod error;
pub mod hir;
pub mod interpreter;
pub mod module;
pub mod parser;
pub mod promise;
pub mod value;
pub mod vm;

pub use environment::{Binding, BindingProvider, BindingRegistry, Environment};
pub use error::{LowerError, ParseError};
pub use hir::*;
pub use interpreter::{InterpretResult, Interpreter, RuntimeError};
pub use module::{Module, ModuleError, ModuleLoader};
pub use parser::ScriptParser;
pub use promise::{promise_all, promise_race, PromiseHandle};
pub use value::{DriftFunction, DriftValue, NativeFn};
