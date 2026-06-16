//! JavaScript parser and AST lowering to HIR for Drift Script

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_parser::Parser;
use oxc_span::SourceType;

use crate::error::{LowerError, ParseError};
use crate::hir::*;

pub struct ScriptParser;

/// Maximum allowed nesting depth of grouping tokens (`(`, `[`, `{`) in source.
///
/// oxc's recursive-descent parser (and our own recursive HIR lowering) consume
/// stack per nesting level, and a Rust stack overflow `abort()`s the whole host
/// process — an *uncatchable* crash, not a recoverable `ParseError`. Empirically
/// oxc 0.26 overflows an 8 MB stack between ~1000 and ~2000 levels of grouping
/// nesting (proportionally lower on the 2 MB stacks used by spawned threads),
/// and lowering then recurses to the same depth. 128 mirrors serde_json's
/// default recursion limit: far beyond any realistic hand- or machine-written
/// program, yet a large safety margin below the overflow threshold on every
/// stack size. Flat constructs (e.g. `1+1+1+…`) are parsed iteratively and are
/// unaffected — only true nesting is bounded.
const MAX_NESTING_DEPTH: usize = 128;

impl ScriptParser {
    pub fn new() -> Self {
        Self
    }

    pub fn parse(&self, source: &str) -> Result<Vec<Stmt>, ParseError> {
        check_nesting_depth(source)?;
        let allocator = Allocator::default();
        let source_type = SourceType::default().with_module(true).with_typescript(true);
        let parser = Parser::new(&allocator, source, source_type);
        let result = parser.parse();

        if !result.errors.is_empty() {
            let errors: Vec<String> = result.errors.iter().map(|e| e.to_string()).collect();
            return Err(ParseError::SyntaxError(errors.join(", ")));
        }

        let program = result.program;
        let stmts = lower_program(&program)?;
        Ok(stmts)
    }
}

impl Default for ScriptParser {
    fn default() -> Self {
        Self::new()
    }
}

/// Rejects source whose grouping-token nesting exceeds [`MAX_NESTING_DEPTH`]
/// *before* it reaches oxc, converting a would-be stack-overflow `abort()` into
/// a catchable [`ParseError`]. The scan skips string, template, and comment
/// content so brackets inside literals never inflate the count (avoiding false
/// rejections). It only needs to *cap* genuine nesting — under-counting inside
/// exotic template interpolation is harmless because oxc handles normal-depth
/// input fine. Structural tokens are all ASCII, and UTF-8 continuation/lead
/// bytes never collide with ASCII, so a byte scan is correct.
fn check_nesting_depth(source: &str) -> Result<(), ParseError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut depth: usize = 0;

    while i < len {
        match bytes[i] {
            b'/' if i + 1 < len && bytes[i + 1] == b'/' => {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            quote @ (b'"' | b'\'' | b'`') => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                if depth > MAX_NESTING_DEPTH {
                    return Err(ParseError::SyntaxError(format!(
                        "nesting depth exceeds maximum of {} (deeply nested input can overflow the parser stack)",
                        MAX_NESTING_DEPTH
                    )));
                }
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }

    Ok(())
}

fn lower_program(program: &Program) -> Result<Vec<Stmt>, LowerError> {
    let mut stmts = Vec::new();
    for directive in &program.directives {
        stmts.push(Stmt::Expr {
            expr: Expr::String(directive.expression.value.to_string()),
            span: directive.span.into(),
        });
    }
    for stmt in &program.body {
        stmts.extend(lower_statement(stmt)?);
    }
    Ok(stmts)
}

fn lower_statement(stmt: &Statement) -> Result<Vec<Stmt>, LowerError> {
    match stmt {
        Statement::VariableDeclaration(decl) => lower_variable_declaration(decl),
        Statement::FunctionDeclaration(decl) => {
            let stmt = lower_function_declaration(decl)?;
            Ok(vec![stmt])
        }
        Statement::IfStatement(stmt) => {
            let stmt = lower_if_statement(stmt)?;
            Ok(vec![stmt])
        }
        Statement::ForOfStatement(stmt) => {
            let stmt = lower_for_of_statement(stmt)?;
            Ok(vec![stmt])
        }
        Statement::ForInStatement(_) => Err(LowerError::ForInNotSupported),
        Statement::ForStatement(_) => Err(LowerError::UnsupportedSyntax(
            "for loops not supported, use for-of instead".to_string(),
        )),
        Statement::WhileStatement(stmt) => {
            let stmt = lower_while_statement(stmt)?;
            Ok(vec![stmt])
        }
        Statement::DoWhileStatement(stmt) => {
            let while_stmt = lower_do_while_statement(stmt)?;
            Ok(vec![while_stmt])
        }
        Statement::ReturnStatement(stmt) => {
            let stmt = lower_return_statement(stmt)?;
            Ok(vec![stmt])
        }
        Statement::ThrowStatement(stmt) => {
            let stmt = lower_throw_statement(stmt)?;
            Ok(vec![stmt])
        }
        Statement::TryStatement(stmt) => {
            let stmt = lower_try_statement(stmt)?;
            Ok(vec![stmt])
        }
        Statement::BlockStatement(block) => {
            let stmts = lower_block_statement(block)?;
            Ok(vec![Stmt::Block { body: stmts, span: block.span.into() }])
        }
        Statement::ExpressionStatement(stmt) => {
            let expr = lower_expression(&stmt.expression)?;
            Ok(vec![Stmt::Expr { expr, span: stmt.span.into() }])
        }
        Statement::ImportDeclaration(decl) => {
            let stmt = lower_import_declaration(decl)?;
            Ok(vec![stmt])
        }
        Statement::ExportNamedDeclaration(decl) => lower_export_named_declaration(decl),
        Statement::ExportDefaultDeclaration(decl) => {
            let stmt = lower_export_default_declaration(decl)?;
            Ok(vec![stmt])
        }
        Statement::ExportAllDeclaration(_) => {
            Err(LowerError::UnsupportedSyntax("export *".to_string()))
        }
        Statement::ClassDeclaration(_) => Err(LowerError::ClassNotSupported),
        Statement::WithStatement(_) => Err(LowerError::WithNotSupported),
        Statement::DebuggerStatement(_) => Err(LowerError::DebuggerNotSupported),
        Statement::BreakStatement(_) | Statement::ContinueStatement(_) => {
            Err(LowerError::UnsupportedSyntax("break/continue".to_string()))
        }
        Statement::SwitchStatement(_) => {
            Err(LowerError::UnsupportedSyntax("switch statements".to_string()))
        }
        Statement::LabeledStatement(_) => {
            Err(LowerError::UnsupportedSyntax("labeled statements".to_string()))
        }
        Statement::EmptyStatement(_) => Ok(Vec::new()),
        _ => Err(LowerError::UnsupportedSyntax("unsupported statement type".to_string())),
    }
}

fn lower_variable_declaration(decl: &VariableDeclaration) -> Result<Vec<Stmt>, LowerError> {
    let mut stmts = Vec::new();
    let mutable = decl.kind != VariableDeclarationKind::Const;

    for declarator in &decl.declarations {
        let ident = declarator.id.get_binding_identifier().ok_or_else(|| {
            LowerError::InvalidPattern("complex patterns not supported".to_string())
        })?;
        let name = ident.name.to_string();

        let init = if let Some(init_expr) = &declarator.init {
            Some(lower_expression(init_expr)?)
        } else {
            None
        };

        stmts.push(Stmt::VariableDecl {
            name,
            mutable,
            type_ann: None,
            init,
            span: declarator.span.into(),
        });
    }

    Ok(stmts)
}

fn lower_function_declaration(decl: &Function) -> Result<Stmt, LowerError> {
    let name = decl.id.as_ref().ok_or(LowerError::MissingFunctionName)?.name.to_string();

    let async_ = decl.r#async;
    let params = lower_formal_params(&decl.params)?;
    let body = lower_function_body(decl.body.as_deref())?;

    Ok(Stmt::FunctionDecl { name, async_, params, body, span: decl.span.into() })
}

fn lower_function_body(body: Option<&FunctionBody>) -> Result<Vec<Stmt>, LowerError> {
    let body =
        body.ok_or_else(|| LowerError::UnsupportedSyntax("function without body".to_string()))?;

    let mut stmts = Vec::new();
    for stmt in &body.statements {
        stmts.extend(lower_statement(stmt)?);
    }
    Ok(stmts)
}

fn lower_formal_params(params: &FormalParameters) -> Result<Vec<Param>, LowerError> {
    let mut result = Vec::new();

    for param in &params.items {
        let (name, default) = match &param.pattern.kind {
            BindingPatternKind::BindingIdentifier(ident) => (ident.name.to_string(), None),
            BindingPatternKind::AssignmentPattern(assign) => {
                let ident = assign.left.get_binding_identifier().ok_or_else(|| {
                    LowerError::InvalidPattern(
                        "complex default parameter patterns not supported".to_string(),
                    )
                })?;
                let default_expr = lower_expression(&assign.right)?;
                (ident.name.to_string(), Some(default_expr))
            }
            _ => {
                return Err(LowerError::InvalidPattern(
                    "complex parameter patterns not supported".to_string(),
                ));
            }
        };

        result.push(Param { name, default });
    }

    Ok(result)
}

fn lower_if_statement(stmt: &IfStatement) -> Result<Stmt, LowerError> {
    let cond = lower_expression(&stmt.test)?;
    let then_branch = lower_statement_as_block(&stmt.consequent)?;
    let else_branch = if let Some(else_stmt) = &stmt.alternate {
        Some(lower_statement_as_block(else_stmt)?)
    } else {
        None
    };

    Ok(Stmt::If { cond, then_branch, else_branch, span: stmt.span.into() })
}

fn lower_statement_as_block(stmt: &Statement) -> Result<Vec<Stmt>, LowerError> {
    if let Statement::BlockStatement(block) = stmt {
        lower_block_statement(block)
    } else {
        lower_statement(stmt)
    }
}

fn lower_block_statement(block: &BlockStatement) -> Result<Vec<Stmt>, LowerError> {
    let mut stmts = Vec::new();
    for stmt in &block.body {
        stmts.extend(lower_statement(stmt)?);
    }
    Ok(stmts)
}

fn lower_for_of_statement(stmt: &ForOfStatement) -> Result<Stmt, LowerError> {
    let var_stmt = match &stmt.left {
        ForStatementLeft::VariableDeclaration(decl) => {
            let stmts = lower_variable_declaration(decl)?;
            if stmts.len() != 1 {
                return Err(LowerError::InvalidPattern(
                    "for-of must have exactly one variable".to_string(),
                ));
            }
            stmts.into_iter().next().unwrap()
        }
        _ => return Err(LowerError::InvalidPattern("for-of must declare a variable".to_string())),
    };

    let iterable = lower_expression(&stmt.right)?;
    let body = lower_statement_as_block(&stmt.body)?;

    Ok(Stmt::ForOf { var: Box::new(var_stmt), iterable, body, span: stmt.span.into() })
}

fn lower_while_statement(stmt: &WhileStatement) -> Result<Stmt, LowerError> {
    let cond = lower_expression(&stmt.test)?;
    let body = lower_statement_as_block(&stmt.body)?;

    Ok(Stmt::While { cond, body, span: stmt.span.into() })
}

fn lower_do_while_statement(stmt: &DoWhileStatement) -> Result<Stmt, LowerError> {
    let cond = lower_expression(&stmt.test)?;
    let body = lower_statement_as_block(&stmt.body)?;

    Ok(Stmt::While { cond, body, span: stmt.span.into() })
}

fn lower_return_statement(stmt: &ReturnStatement) -> Result<Stmt, LowerError> {
    let value = stmt.argument.as_ref().map(|e| lower_expression(e)).transpose()?;

    Ok(Stmt::Return { value, span: stmt.span.into() })
}

fn lower_throw_statement(stmt: &ThrowStatement) -> Result<Stmt, LowerError> {
    let value = lower_expression(&stmt.argument)?;
    Ok(Stmt::Throw { value, span: stmt.span.into() })
}

fn lower_try_statement(stmt: &TryStatement) -> Result<Stmt, LowerError> {
    let body = lower_block_statement(&stmt.block)?;

    let (catch_var, catch_body) = if let Some(clause) = &stmt.handler {
        let catch_var = clause
            .param
            .as_ref()
            .and_then(|p| p.pattern.get_binding_identifier())
            .map(|ident| ident.name.to_string());
        let catch_body = lower_block_statement(&clause.body)?;
        (catch_var, Some(catch_body))
    } else {
        (None, None)
    };

    let finally = stmt.finalizer.as_ref().map(|b| lower_block_statement(b)).transpose()?;

    Ok(Stmt::Try { body, catch_var, catch_body, finally, span: stmt.span.into() })
}

fn lower_import_declaration(decl: &ImportDeclaration) -> Result<Stmt, LowerError> {
    let source = decl.source.value.to_string();
    let mut specifiers = Vec::new();

    if let Some(import_specifiers) = &decl.specifiers {
        for spec in import_specifiers {
            match spec {
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    specifiers.push(ImportSpec::Default(s.local.name.to_string()));
                }
                ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    let name = s.imported.name().to_string();
                    let alias =
                        if s.local.name != name { Some(s.local.name.to_string()) } else { None };
                    specifiers.push(ImportSpec::Named { name, alias });
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                    specifiers.push(ImportSpec::Namespace(s.local.name.to_string()));
                }
            }
        }
    }

    Ok(Stmt::ImportDecl { specifiers, source, span: decl.span.into() })
}

fn lower_export_named_declaration(decl: &ExportNamedDeclaration) -> Result<Vec<Stmt>, LowerError> {
    if let Some(source) = &decl.source {
        let source_str = source.value.to_string();
        let mut specifiers = Vec::new();
        for spec in &decl.specifiers {
            let name = spec.local.name().to_string();
            let alias = {
                let exported = spec.exported.name().to_string();
                if exported != name { Some(exported) } else { None }
            };
            specifiers.push(ImportSpec::Named { name, alias });
        }
        Ok(vec![Stmt::ReExportDecl { specifiers, source: source_str, span: decl.span.into() }])
    } else if let Some(declaration) = &decl.declaration {
        let stmts = lower_declaration(declaration)?;
        if stmts.len() == 1 {
            Ok(vec![Stmt::ExportDecl {
                decl: Box::new(stmts.into_iter().next().unwrap()),
                span: decl.span.into(),
            }])
        } else {
            Err(LowerError::InvalidExportDeclaration(
                "cannot export multiple declarations".to_string(),
            ))
        }
    } else {
        Err(LowerError::InvalidExportDeclaration(
            "export specifiers without source not supported".to_string(),
        ))
    }
}

fn lower_declaration(decl: &Declaration) -> Result<Vec<Stmt>, LowerError> {
    match decl {
        Declaration::VariableDeclaration(d) => lower_variable_declaration(d),
        Declaration::FunctionDeclaration(d) => {
            let stmt = lower_function_declaration(d)?;
            Ok(vec![stmt])
        }
        Declaration::ClassDeclaration(_) => Err(LowerError::ClassNotSupported),
        _ => Err(LowerError::UnsupportedSyntax("unsupported declaration type".to_string())),
    }
}

fn lower_export_default_declaration(decl: &ExportDefaultDeclaration) -> Result<Stmt, LowerError> {
    match &decl.declaration {
        ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
            let mut func_stmt = lower_function_declaration(func)?;
            if let Stmt::FunctionDecl { ref mut name, .. } = func_stmt
                && name.is_empty()
            {
                *name = "default".to_string();
            }
            Ok(Stmt::ExportDecl { decl: Box::new(func_stmt), span: decl.span.into() })
        }
        _ => {
            if let Some(expr) = decl.declaration.as_expression() {
                let expr = lower_expression(expr)?;
                Ok(Stmt::ExportDecl {
                    decl: Box::new(Stmt::Expr { expr, span: decl.span.into() }),
                    span: decl.span.into(),
                })
            } else {
                Err(LowerError::InvalidExportDeclaration("unsupported default export".to_string()))
            }
        }
    }
}

fn lower_expression(expr: &Expression) -> Result<Expr, LowerError> {
    match expr {
        Expression::NumericLiteral(lit) => Ok(Expr::Number(lit.value)),
        Expression::StringLiteral(lit) => Ok(Expr::String(lit.value.to_string())),
        Expression::BooleanLiteral(lit) => Ok(Expr::Bool(lit.value)),
        Expression::NullLiteral(_) => Ok(Expr::Null),
        Expression::Identifier(ident) => Ok(Expr::Ident(ident.name.to_string())),
        Expression::ArrayExpression(expr) => lower_array_expression(expr),
        Expression::ObjectExpression(expr) => lower_object_expression(expr),
        Expression::ArrowFunctionExpression(expr) => lower_arrow_function(expr),
        Expression::FunctionExpression(expr) => lower_function_expression(expr),
        Expression::CallExpression(expr) => lower_call_expression(expr),
        Expression::UnaryExpression(expr) => lower_unary_expression(expr),
        Expression::BinaryExpression(expr) => lower_binary_expression(expr),
        Expression::LogicalExpression(expr) => lower_logical_expression(expr),
        Expression::ConditionalExpression(expr) => lower_conditional_expression(expr),
        Expression::AssignmentExpression(expr) => lower_assignment_expression(expr),
        Expression::AwaitExpression(expr) => lower_await_expression(expr),
        Expression::TemplateLiteral(expr) => lower_template_literal(expr),
        Expression::RegExpLiteral(lit) => Ok(Expr::Regex {
            pattern: lit.regex.pattern.to_string(),
            flags: lit.regex.flags.to_string(),
        }),
        Expression::SequenceExpression(expr) => {
            if expr.expressions.is_empty() {
                Err(LowerError::UnexpectedExpression("empty sequence expression".to_string()))
            } else {
                lower_expression(expr.expressions.last().unwrap())
            }
        }
        Expression::ParenthesizedExpression(expr) => lower_expression(&expr.expression),
        Expression::ThisExpression(_) => Ok(Expr::Ident("this".to_string())),
        Expression::ChainExpression(_) => {
            Err(LowerError::UnsupportedSyntax("optional chaining not supported".to_string()))
        }
        Expression::NewExpression(_) => {
            Err(LowerError::UnsupportedSyntax("new not supported".to_string()))
        }
        Expression::ClassExpression(_) => Err(LowerError::ClassNotSupported),
        Expression::UpdateExpression(_) => {
            Err(LowerError::UnsupportedSyntax("update expressions not supported".to_string()))
        }
        Expression::YieldExpression(_) => {
            Err(LowerError::UnsupportedSyntax("yield not supported".to_string()))
        }
        Expression::MetaProperty(_) => {
            Err(LowerError::UnsupportedSyntax("meta properties not supported".to_string()))
        }
        Expression::JSXElement(_) | Expression::JSXFragment(_) => {
            Err(LowerError::UnsupportedSyntax("JSX not supported".to_string()))
        }
        _ => {
            if let Some(member_expr) = expr.as_member_expression() {
                return lower_member_expression(member_expr);
            }
            Err(LowerError::UnexpectedExpression("unsupported expression".to_string()))
        }
    }
}

fn lower_array_expression(expr: &ArrayExpression) -> Result<Expr, LowerError> {
    let mut elements = Vec::new();
    for elem in &expr.elements {
        match elem {
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(spread) => {
                let value = lower_expression(&spread.argument)?;
                elements.push(crate::hir::ArrayElement::Spread(value));
            }
            _ => {
                if let Some(e) = elem.as_expression() {
                    elements.push(crate::hir::ArrayElement::Expr(lower_expression(e)?));
                } else {
                    return Err(LowerError::UnsupportedSyntax(
                        "elision in array literal not supported".to_string(),
                    ));
                }
            }
        }
    }
    Ok(Expr::Array(elements))
}

fn lower_object_expression(expr: &ObjectExpression) -> Result<Expr, LowerError> {
    let mut properties = Vec::new();
    for prop in &expr.properties {
        match prop {
            ObjectPropertyKind::ObjectProperty(p) => {
                let key = if let Some(name) = p.key.static_name() {
                    name.to_string()
                } else {
                    return Err(LowerError::UnsupportedSyntax(
                        "computed property keys not supported".to_string(),
                    ));
                };
                let value = lower_expression(&p.value)?;
                properties.push(crate::hir::ObjectProperty::KeyValue(key, value));
            }
            ObjectPropertyKind::SpreadProperty(p) => {
                let value = lower_expression(&p.argument)?;
                properties.push(crate::hir::ObjectProperty::Spread(value));
            }
        }
    }
    Ok(Expr::Object(properties))
}

fn lower_arrow_function(expr: &ArrowFunctionExpression) -> Result<Expr, LowerError> {
    let async_ = expr.r#async;
    let params = lower_formal_params(&expr.params)?;
    let body = if expr.expression {
        let body_expr = expr.body.statements.first().and_then(|s| match s {
            Statement::ExpressionStatement(e) => Some(&e.expression),
            _ => None,
        });
        if let Some(e) = body_expr {
            LambdaBody::Expr(Box::new(lower_expression(e)?))
        } else {
            LambdaBody::Block(lower_function_body(Some(&expr.body))?)
        }
    } else {
        LambdaBody::Block(lower_function_body(Some(&expr.body))?)
    };

    Ok(Expr::Lambda { async_, params, body })
}

fn lower_function_expression(expr: &Function) -> Result<Expr, LowerError> {
    let async_ = expr.r#async;
    let params = lower_formal_params(&expr.params)?;
    let body = lower_function_body(expr.body.as_deref())?;

    Ok(Expr::Lambda { async_, params, body: LambdaBody::Block(body) })
}

fn lower_call_expression(expr: &CallExpression) -> Result<Expr, LowerError> {
    let callee = lower_expression(&expr.callee)?;
    let mut args = Vec::new();

    for arg in &expr.arguments {
        if let Some(e) = arg.as_expression() {
            args.push(lower_expression(e)?);
        } else {
            return Err(LowerError::UnsupportedSyntax(
                "spread in function call not supported".to_string(),
            ));
        }
    }

    Ok(Expr::Call { callee: Box::new(callee), args })
}

fn lower_member_expression(expr: &MemberExpression) -> Result<Expr, LowerError> {
    match expr {
        MemberExpression::ComputedMemberExpression(computed) => {
            let object = lower_expression(&computed.object)?;
            let index = lower_expression(&computed.expression)?;
            Ok(Expr::Index { object: Box::new(object), index: Box::new(index) })
        }
        MemberExpression::StaticMemberExpression(static_expr) => {
            let object = lower_expression(&static_expr.object)?;
            let property = static_expr.property.name.to_string();
            Ok(Expr::Member { object: Box::new(object), property })
        }
        MemberExpression::PrivateFieldExpression(_) => {
            Err(LowerError::UnsupportedSyntax("private field access not supported".to_string()))
        }
    }
}

fn lower_unary_expression(expr: &UnaryExpression) -> Result<Expr, LowerError> {
    let op = match expr.operator {
        UnaryOperator::LogicalNot => UnaryOp::Not,
        UnaryOperator::UnaryNegation => UnaryOp::Negate,
        UnaryOperator::UnaryPlus => UnaryOp::Plus,
        UnaryOperator::Typeof => UnaryOp::Typeof,
        _ => {
            return Err(LowerError::UnsupportedSyntax(format!(
                "unary operator {:?}",
                expr.operator
            )));
        }
    };

    let operand = lower_expression(&expr.argument)?;

    Ok(Expr::Unary { op, operand: Box::new(operand) })
}

fn lower_binary_expression(expr: &BinaryExpression) -> Result<Expr, LowerError> {
    let op = match expr.operator {
        BinaryOperator::Equality => BinaryOp::Eq,
        BinaryOperator::Inequality => BinaryOp::NotEq,
        BinaryOperator::StrictEquality => BinaryOp::StrictEq,
        BinaryOperator::StrictInequality => BinaryOp::StrictNotEq,
        BinaryOperator::LessThan => BinaryOp::Lt,
        BinaryOperator::GreaterThan => BinaryOp::Gt,
        BinaryOperator::LessEqualThan => BinaryOp::Lte,
        BinaryOperator::GreaterEqualThan => BinaryOp::Gte,
        BinaryOperator::Addition => BinaryOp::Add,
        BinaryOperator::Subtraction => BinaryOp::Sub,
        BinaryOperator::Multiplication => BinaryOp::Mul,
        BinaryOperator::Division => BinaryOp::Div,
        BinaryOperator::Remainder => BinaryOp::Rem,
        BinaryOperator::Exponential => BinaryOp::Pow,
        _ => {
            return Err(LowerError::UnsupportedSyntax(format!(
                "binary operator {:?}",
                expr.operator
            )));
        }
    };

    let left = lower_expression(&expr.left)?;
    let right = lower_expression(&expr.right)?;

    Ok(Expr::Binary { op, left: Box::new(left), right: Box::new(right) })
}

fn lower_logical_expression(expr: &LogicalExpression) -> Result<Expr, LowerError> {
    let op = match expr.operator {
        LogicalOperator::And => BinaryOp::And,
        LogicalOperator::Or => BinaryOp::Or,
        LogicalOperator::Coalesce => {
            return Err(LowerError::UnsupportedSyntax(
                "nullish coalescing not supported".to_string(),
            ));
        }
    };

    let left = lower_expression(&expr.left)?;
    let right = lower_expression(&expr.right)?;

    Ok(Expr::Binary { op, left: Box::new(left), right: Box::new(right) })
}

fn lower_conditional_expression(expr: &ConditionalExpression) -> Result<Expr, LowerError> {
    let cond = lower_expression(&expr.test)?;
    let then = lower_expression(&expr.consequent)?;
    let else_ = lower_expression(&expr.alternate)?;

    Ok(Expr::Conditional { cond: Box::new(cond), then: Box::new(then), else_: Box::new(else_) })
}

fn lower_assignment_expression(expr: &AssignmentExpression) -> Result<Expr, LowerError> {
    let op = match expr.operator {
        AssignmentOperator::Assign => AssignOp::Eq,
        AssignmentOperator::Addition => AssignOp::AddEq,
        AssignmentOperator::Subtraction => AssignOp::SubEq,
        AssignmentOperator::Multiplication => AssignOp::MulEq,
        AssignmentOperator::Division => AssignOp::DivEq,
        AssignmentOperator::Exponential => AssignOp::PowEq,
        _ => {
            return Err(LowerError::UnsupportedSyntax(format!(
                "assignment operator {:?}",
                expr.operator
            )));
        }
    };

    let target = lower_assignment_target(&expr.left)?;
    let value = lower_expression(&expr.right)?;

    Ok(Expr::Assign { target: Box::new(target), op, value: Box::new(value) })
}

fn lower_assignment_target(target: &AssignmentTarget) -> Result<Expr, LowerError> {
    // Member targets must be checked first: oxc's `get_identifier()` returns the
    // *property* name for a static member target (e.g. `c` for `a.b.c`), which
    // would mis-lower `a.b.c = x` into a write to a variable named `c`. The
    // member-expression variants live directly on `AssignmentTarget`, so reach
    // them via `as_member_expression()` (not `get_expression()`, which only
    // covers TS wrapper expressions and returns None here).
    if let Some(member_expr) = target.as_member_expression() {
        return lower_member_expression(member_expr);
    }
    if let Some(ident) = target.get_identifier() {
        return Ok(Expr::Ident(ident.to_string()));
    }
    Err(LowerError::UnsupportedSyntax("complex assignment targets not supported".to_string()))
}

fn lower_await_expression(expr: &AwaitExpression) -> Result<Expr, LowerError> {
    let inner = lower_expression(&expr.argument)?;
    Ok(Expr::Await(Box::new(inner)))
}

fn lower_template_literal(expr: &TemplateLiteral) -> Result<Expr, LowerError> {
    let mut parts = Vec::new();

    for (i, quasi) in expr.quasis.iter().enumerate() {
        if !quasi.value.raw.is_empty() {
            parts.push(TemplatePart::String(quasi.value.raw.to_string()));
        }
        if i < expr.expressions.len() {
            let e = lower_expression(&expr.expressions[i])?;
            parts.push(TemplatePart::Expr(e));
        }
    }

    Ok(Expr::Template(parts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> Vec<Stmt> {
        ScriptParser::new().parse(source).expect("parse failed")
    }

    #[test]
    fn test_parse_variable_declaration() {
        let stmts = parse("const x = 42;");
        assert!(matches!(
            stmts[0],
            Stmt::VariableDecl {
                ref name,
                mutable: false,
                ..
            } if name == "x"
        ));
    }

    #[test]
    fn test_parse_let_declaration() {
        let stmts = parse("let x = 42;");
        assert!(matches!(
            stmts[0],
            Stmt::VariableDecl {
                ref name,
                mutable: true,
                ..
            } if name == "x"
        ));
    }

    #[test]
    fn test_parse_function_declaration() {
        let stmts = parse("function foo(a, b) { return a + b; }");
        assert!(matches!(
            stmts[0],
            Stmt::FunctionDecl {
                ref name,
                async_: false,
                ..
            } if name == "foo"
        ));
    }

    #[test]
    fn test_parse_async_function() {
        let stmts = parse("async function foo() { await bar(); }");
        assert!(matches!(
            stmts[0],
            Stmt::FunctionDecl {
                ref name,
                async_: true,
                ..
            } if name == "foo"
        ));
    }

    #[test]
    fn test_parse_if_statement() {
        let stmts = parse("if (x) { foo(); } else { bar(); }");
        assert!(matches!(stmts[0], Stmt::If { .. }));
    }

    #[test]
    fn test_parse_while_statement() {
        let stmts = parse("while (x) { foo(); }");
        assert!(matches!(stmts[0], Stmt::While { .. }));
    }

    #[test]
    fn test_parse_for_of_statement() {
        let stmts = parse("for (const x of arr) { foo(x); }");
        assert!(matches!(stmts[0], Stmt::ForOf { .. }));
    }

    #[test]
    fn test_parse_import_declaration() {
        let stmts = parse("import { foo } from 'bar';");
        assert!(matches!(stmts[0], Stmt::ImportDecl { .. }));
    }

    #[test]
    fn test_parse_export_declaration() {
        let stmts = parse("export const foo = 42;");
        assert!(matches!(stmts[0], Stmt::ExportDecl { .. }));
    }

    #[test]
    fn test_parse_lambda() {
        let stmts = parse("const f = (x) => x + 1;");
        assert!(matches!(stmts[0], Stmt::VariableDecl { .. }));
    }

    #[test]
    fn test_parse_await() {
        let stmts = parse("async function f() { const x = await foo(); }");
        assert!(matches!(stmts[0], Stmt::FunctionDecl { async_: true, .. }));
    }

    #[test]
    fn test_parse_template_literal() {
        let stmts = parse("const x = `Hello ${name}!`;");
        if let Stmt::VariableDecl { init: Some(Expr::Template(parts)), .. } = &stmts[0] {
            assert_eq!(parts.len(), 3);
        } else {
            panic!("expected template literal");
        }
    }

    #[test]
    fn test_parse_object_literal() {
        let stmts = parse("const obj = { a: 1, b: 2 };");
        if let Stmt::VariableDecl { init: Some(Expr::Object(props)), .. } = &stmts[0] {
            assert_eq!(props.len(), 2);
        } else {
            panic!("expected object literal");
        }
    }

    #[test]
    fn test_parse_array_literal() {
        let stmts = parse("const arr = [1, 2, 3];");
        if let Stmt::VariableDecl { init: Some(Expr::Array(elems)), .. } = &stmts[0] {
            assert_eq!(elems.len(), 3);
        } else {
            panic!("expected array literal");
        }
    }

    #[test]
    fn test_parse_binary_operation() {
        let stmts = parse("const x = a + b * c;");
        if let Stmt::VariableDecl { init: Some(Expr::Binary { .. }), .. } = &stmts[0] {
        } else {
            panic!("expected binary operation");
        }
    }

    #[test]
    fn test_parse_assignment() {
        let stmts = parse("x += 1;");
        assert!(matches!(stmts[0], Stmt::Expr { expr: Expr::Assign { .. }, .. }));
    }

    #[test]
    fn test_parse_try_catch() {
        let stmts = parse("try { foo(); } catch (e) { bar(e); }");
        assert!(matches!(stmts[0], Stmt::Try { .. }));
    }

    #[test]
    fn test_parse_computed_member_access() {
        // process.args[0] — static member access chained with computed index
        let stmts = parse("process.args[0];");
        assert!(matches!(stmts[0], Stmt::Expr { .. }));
    }

    #[test]
    fn test_parse_computed_member_access_with_var() {
        // arr[i] — computed index with variable
        let stmts = parse("arr[i];");
        assert!(matches!(stmts[0], Stmt::Expr { .. }));
    }

    #[test]
    fn test_deeply_nested_input_returns_error_not_abort() {
        // ~5000 levels of grouping nesting would overflow oxc's recursive
        // parser and abort() the host. The pre-parse guard must turn this into
        // a catchable ParseError instead.
        let src = format!("{}1{}", "(".repeat(5000), ")".repeat(5000));
        let result = ScriptParser::new().parse(&src);
        match result {
            Err(ParseError::SyntaxError(msg)) => assert!(msg.contains("nesting depth")),
            other => panic!("expected nesting-depth SyntaxError, got {:?}", other),
        }
    }

    #[test]
    fn test_deeply_nested_array_literal_returns_error() {
        let src = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
        assert!(matches!(
            ScriptParser::new().parse(&src),
            Err(ParseError::SyntaxError(msg)) if msg.contains("nesting depth")
        ));
    }

    #[test]
    fn test_modestly_nested_input_still_parses() {
        // Well under the limit — must parse normally, proving the guard does
        // not reject legitimate nested code.
        let src = format!("{}1{}", "(".repeat(50), ")".repeat(50));
        assert!(ScriptParser::new().parse(&src).is_ok());
    }

    #[test]
    fn test_brackets_inside_string_literal_do_not_trip_guard() {
        // A string full of opening brackets must NOT count toward nesting
        // depth, or the guard would falsely reject valid programs.
        let src = format!("const s = \"{}\";", "(".repeat(5000));
        assert!(ScriptParser::new().parse(&src).is_ok());
    }
}
