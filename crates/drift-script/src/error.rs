//! Error types for Drift Script parsing and lowering

use thiserror::Error;

#[derive(Error, Debug)]
pub enum ParseError {
    #[error("Syntax error: {0}")]
    SyntaxError(String),

    #[error("Lowering error: {0}")]
    LoweringError(#[from] LowerError),
}

#[derive(Error, Debug)]
pub enum LowerError {
    #[error("Unsupported syntax: {0}")]
    UnsupportedSyntax(String),

    #[error("Unexpected expression: {0}")]
    UnexpectedExpression(String),

    #[error("Unexpected statement: {0}")]
    UnexpectedStatement(String),

    #[error("Invalid pattern: {0}")]
    InvalidPattern(String),

    #[error("Invalid import specifier: {0}")]
    InvalidImportSpecifier(String),

    #[error("Invalid export declaration: {0}")]
    InvalidExportDeclaration(String),

    #[error("Missing function name")]
    MissingFunctionName,

    #[error("Missing variable name")]
    MissingVariableName,

    #[error("Invalid class declaration: classes are not supported")]
    ClassNotSupported,

    #[error("Invalid for-in loop: for-in loops are not supported")]
    ForInNotSupported,

    #[error("Invalid with statement: with statements are not supported")]
    WithNotSupported,

    #[error("Invalid debugger statement: debugger statements are not supported")]
    DebuggerNotSupported,

    #[error("Invalid label: {0}")]
    InvalidLabel(String),

    #[error(
        "Expression nesting depth exceeds maximum of {0} (deeply nested or long chained expressions can overflow the interpreter stack)"
    )]
    NestingTooDeep(usize),
}
