# Drift Script — Language Specification

> Companion to FEATURES.md. This document specifies grammar, semantics, runtime internals,
> and binding contracts. FEATURES.md gives the "what and why"; this gives the "how."

---

## 1. Lexical Structure

### 1.1 Source Text

- UTF-8 encoded `.drift` files.
- Line terminators: `\n`, `\r\n`, `\r`.
- Comments: `// line comment`, `/* block comment */` (nestable).
- Semicolons: ASI (automatic semicolon insertion) per ECMA-262 §11.9 rules.

### 1.2 Tokens

```
Keyword       ::= 'let' | 'const' | 'async' | 'await' | 'function' | 'export'
                | 'import' | 'from' | 'if' | 'else' | 'for' | 'of' | 'in'
                | 'while' | 'return' | 'throw' | 'try' | 'catch' | 'finally'
                | 'true' | 'false' | 'null' | 'undefined' | 'typeof' | 'new'

Punctuator    ::= '{' | '}' | '(' | ')' | '[' | ']' | '.' | '...' | ';' | ','
                | ':' | '?' | '=>' | '==' | '!=' | '===' | '!==' | '<' | '>'
                | '<=' | '>=' | '&&' | '||' | '!' | '+' | '-' | '*' | '/'
                | '%' | '**' | '=' | '+=' | '-=' | '*=' | '/=' | '**='

StringLiteral ::= '"' [^"]* '"' | "'" [^']* "'" | '`' TemplateChar* '`'
NumberLiteral ::= DecimalLiteral | HexLiteral | BinaryLiteral
Identifier    ::= [a-zA-Z_$][a-zA-Z0-9_$]*
```

### 1.3 Template Literals

```
TemplateLiteral ::= '`' (TemplateChar | '${' Expression '}')* '`'
TemplateChar    ::= [^`$] | '$' [^{] | '\' EscapedChar
```

---

## 2. Grammar (PEG — Full)

```pest
program           = { SOI ~ statement* ~ EOI }

statement         = { variable_decl
                    | function_decl
                    | export_decl
                    | import_decl
                    | if_statement
                    | for_statement
                    | while_statement
                    | return_statement
                    | throw_statement
                    | try_statement
                    | block
                    | expression_stmt }

// --- Declarations ---

variable_decl     = { ("let" | "const") ~ identifier ~ (":" ~ type_annotation)? ~ ("=" ~ expression)? ~ ";" }

function_decl     = { "async"? ~ "function" ~ identifier ~ "(" ~ param_list? ~ ")" ~ block }

export_decl       = { "export" ~ (variable_decl | function_decl) }

import_decl       = { "import" ~ "{" ~ import_spec_list ~ "}" ~ "from" ~ string ~ ";" }
import_spec_list  = { import_spec ~ ("," ~ import_spec)* ~ ","? }
import_spec       = { identifier ~ ("as" ~ identifier)? }

type_annotation   = { "string" | "number" | "boolean" | "object" | "array" | "any" | "void" }

// --- Statements ---

if_statement      = { "if" ~ "(" ~ expression ~ ")" ~ statement ~ ("else" ~ statement)? }
for_statement     = { "for" ~ "(" ~ (for_of | for_in) ~ ")" ~ statement }
for_of            = { ("let" | "const") ~ identifier ~ "of" ~ expression }
for_in            = { ("let" | "const") ~ identifier ~ "in" ~ expression }
while_statement   = { "while" ~ "(" ~ expression ~ ")" ~ statement }
return_statement  = { "return" ~ expression? ~ ";" }
throw_statement   = { "throw" ~ expression ~ ";" }

try_statement     = { "try" ~ block ~ "catch" ~ "(" ~ identifier ~ ")" ~ block ~ ("finally" ~ block)? }

block             = { "{" ~ statement* ~ "}" }
expression_stmt   = { expression ~ ";" }

// --- Expressions (precedence-ordered) ---

expression        = { assignment }
assignment        = { conditional ~ (assignment_op ~ assignment)? }
assignment_op     = { "=" | "+=" | "-=" | "*=" | "/=" | "**=" }
conditional       = { logical_or ~ ("?" ~ expression ~ ":" ~ expression)? }
logical_or        = { logical_and ~ ("||" ~ logical_and)* }
logical_and       = { equality ~ ("&&" ~ equality)* }
equality          = { relational ~ (("==" | "!=" | "===" | "!==") ~ relational)? }
relational        = { additive ~ (("<" | ">" | "<=" | ">=") ~ additive)? }
additive          = { multiplicative ~ (("+" | "-") ~ multiplicative)* }
multiplicative    = { unary ~ (("*" | "/" | "%" | "**") ~ unary)* }
unary             = { ("!" | "-" | "+" | "typeof" | "await")? ~ call }
call              = { primary ~ ("." ~ identifier | "(" ~ argument_list? ~ ")" | "[" ~ expression ~ "]")* }
argument_list     = { expression ~ ("," ~ expression)* ~ ","? }

// --- Primitives ---

primary           = { number
                    | string
                    | "true" | "false" | "null" | "undefined"
                    | identifier
                    | array_literal
                    | object_literal
                    | lambda
                    | "(" ~ expression ~ ")" }

lambda            = { "async"? ~ "(" ~ param_list? ~ ")" ~ "=>" ~ (block | expression) }
param_list        = { param ~ ("," ~ param)* ~ ","? }
param             = { identifier ~ ("=" ~ expression)? }

array_literal     = { "[" ~ (expression ~ ("," ~ expression)* ~ ","?)? ~ "]" }
object_literal    = { "{" ~ (property ~ ("," ~ property)* ~ ","?)? ~ "}" }
property          = { identifier ~ (":" ~ expression)? | spread_property }
spread_property   = { "..." ~ expression }

number            = @{ ASCII_DIGIT+ ~ ("." ~ ASCII_DIGIT+)? ~ exponent? }
string            = @{ "\"" ~ inner_char* ~ "\"" | "'" ~ inner_char* ~ "'" }
identifier        = @{ (ASCII_ALPHA | "_" | "$") ~ (ASCII_ALPHANUMERIC | "_" | "$")* }
```

---

## 3. Abstract Syntax Tree (HIR)

After parsing, the CST is lowered to a typed high-level IR:

```rust
pub enum Stmt {
    VariableDecl { name: String, mutable: bool, type_ann: Option<Type>, init: Option<Expr> },
    FunctionDecl { name: String, async_: bool, params: Vec<Param>, body: Vec<Stmt> },
    ExportDecl { decl: Box<Stmt> },
    ImportDecl { specifiers: Vec<ImportSpec>, source: String },
    If { cond: Expr, then_branch: Box<Stmt>, else_branch: Option<Box<Stmt>> },
    ForOf { var: String, iterable: Expr, body: Box<Stmt> },
    While { cond: Expr, body: Box<Stmt> },
    Return { value: Option<Expr> },
    Throw { value: Expr },
    Try { body: Vec<Stmt>, catch_var: String, catch_body: Vec<Stmt>, finally: Vec<Stmt> },
    Block(Vec<Stmt>),
    Expr(Expr),
}

pub enum Expr {
    Number(f64),
    String(String),
    Bool(bool),
    Null,
    Undefined,
    Ident(String),
    Array(Vec<Expr>),
    Object(Vec<(String, Expr)>, Vec<Expr>),  // properties, spreads
    Lambda { async_: bool, params: Vec<Param>, body: LambdaBody },
    Call { callee: Box<Expr>, args: Vec<Expr> },
    Member { object: Box<Expr>, property: String },
    Index { object: Box<Expr>, index: Box<Expr> },
    Unary { op: UnaryOp, operand: Box<Expr> },
    Binary { op: BinaryOp, left: Box<Expr>, right: Box<Expr> },
    Conditional { cond: Box<Expr>, then: Box<Expr>, else_: Box<Expr> },
    Assign { target: Box<Expr>, op: AssignOp, value: Box<Expr> },
    Await(Box<Expr>),
    Template(Vec<TemplatePart>),       // interleaved strings and exprs
}

pub enum LambdaBody {
    Expr(Box<Expr>),
    Block(Vec<Stmt>),
}

pub enum Type {
    String, Number, Boolean, Object, Array(Box<Type>), Any, Void,
}
```

---

## 4. Runtime Value System

### 4.1 DriftValue

```rust
pub enum DriftValue {
    Null,
    Bool(bool),
    Number(f64),
    String(Arc<String>),        // interned
    Array(Vec<DriftValue>),
    Object(HashMap<String, DriftValue>),
    Function(DriftFunction),
    NativeFunction(NativeFn),
    Promise(PromiseHandle),
}

pub struct DriftFunction {
    pub name: Option<String>,
    pub async_: bool,
    pub params: Vec<Param>,
    pub body: Vec<Stmt>,
    pub closure: Arc<Environment>,
}

pub type NativeFn = Arc<dyn Fn(Vec<DriftValue>) -> Pin<Box<dyn Future<Output = DriftValue> + Send>> + Send + Sync>;
```

### 4.2 Truthiness

- `false`, `null`, `undefined`, `0`, `NaN`, `""` → falsy
- Everything else → truthy

### 4.3 Equality

- `==` / `!=`: type-coercing (null == undefined, string == number via parse)
- `===` / `!==`: strict (type must match, then value comparison)

---

## 5. Environment & Scoping

```rust
pub struct Environment {
    parent: Option<Arc<Environment>>,
    bindings: HashMap<String, Binding>,
}

pub enum Binding {
    Const(DriftValue),
    Let(DriftValue),
    Var(DriftValue),         // hoisted
}
```

- **Module scope**: top-level `let`, `const`, `function`, `export`.
- **Block scope**: `{ }` creates a child environment.
- **Function scope**: each invocation creates a fresh environment with `parent = closure`.
- **No hoisting** (unlike full ES6) — `let`/`const` are block-scoped, not hoisted.

---

## 6. Async Execution Model

### 6.1 Promise State Machine

```rust
pub enum PromiseState {
    Pending(Vec<Box<dyn FnOnce(DriftValue) + Send>>),   // then callbacks
    Resolved(DriftValue),
    Rejected(DriftValue),                                 // error value
}
```

### 6.2 Event Loop Integration

The interpreter runs on Tokio. `await` in Drift Script suspends the current frame and yields
to the Tokio runtime. When the awaited Rust `Future` completes, the interpreter resumes.

```
Drift Script: await fs.read("file.txt");
    │
    ▼
Interpreter: evaluates fs.read("file.txt") → returns Promise
    │
    ▼
Interpreter: suspends current ExecutionFrame, yields to Tokio
    │
    ▼
Tokio: runs file read future
    │
    ▼
Tokio: file read completes → wakes Promise
    │
    ▼
Interpreter: resumes frame with resolved value
```

### 6.3 Promise.all / Promise.race

```rust
// Maps to:
Promise::all(Vec<DriftValue>)   → tokio::join!(...futures...)
Promise::race(Vec<DriftValue>)  → tokio::select!(...futures...)
```

---

## 7. Module System

### 7.1 Resolution

```
import { foo } from "./lib/helpers.drift";
```

1. Resolve `"./lib/helpers.drift"` relative to importing file.
2. Parse the target file.
3. Execute its top-level statements (including `export` declarations).
4. Return only the exported bindings to the importer.

### 7.2 Export Namespace

Each module, after execution, exposes:

```rust
pub struct ModuleExports {
    pub values: HashMap<String, DriftValue>,
    pub functions: HashMap<String, DriftFunction>,
}
```

### 7.3 Caching

Modules are loaded once per path. Subsequent imports return the cached namespace.
Circular imports are detected at parse time (static `import` only, no dynamic `import()`).

---

## 8. Host Bindings

Built-in objects are injected as `NativeFunction` values into the global scope before
execution. Each binding is a Rust `async fn` wrapped in `NativeFn`.

### 8.1 Binding Contract

```rust
pub trait BindingProvider: Send + Sync {
    fn name(&self) -> &str;
    fn inject(&self, env: &mut Environment);
}

// Example:
struct FsBinding { /* ... */ }

impl BindingProvider for FsBinding {
    fn name(&self) -> &str { "fs" }

    fn inject(&self, env: &mut Environment) {
        let mut fs_obj = HashMap::new();
        fs_obj.insert("read".into(), DriftValue::NativeFunction(Arc::new(|args| {
            Box::pin(async move {
                let path = args[0].as_string().unwrap();
                let content = tokio::fs::read_to_string(path).await?;
                DriftValue::String(Arc::new(content))
            })
        })));
        // ... write, glob, grep, etc.
        env.define_const("fs", DriftValue::Object(fs_obj));
    }
}
```

### 8.2 Binding Registry

```rust
pub struct BindingRegistry {
    providers: Vec<Box<dyn BindingProvider>>,
}

impl BindingRegistry {
    pub fn register(&mut self, provider: Box<dyn BindingProvider>) { ... }
    pub fn inject_all(&self, env: &mut Environment) { ... }
}
```

### 8.3 Built-in Bindings

| Binding | Module | Provides |
|---------|--------|----------|
| `fs` | `drift_stdlib::fs` | read, write, append, copy, move, delete, exists, info, glob, grep, readLines |
| `shell` | `drift_stdlib::shell` | exec, spawn |
| `http` | `drift_stdlib::http` | get, post, fetch |
| `log` | `drift_stdlib::log` | info, warn, error, debug |
| `console` | `drift_stdlib::console` | log, error |
| `acp` | `drift_acp::binding` | create, listSessions, closeAll |
| `mcp` | `drift_mcp::binding` | connect, connectUrl, disconnect, disconnectAll, listTools, call |
| `llm` | `drift_llm::binding` | chat, stream, structured, embed, countTokens |
| `workflow` | `drift_workflow::binding` | define, load, run |
| `process` | `drift_stdlib::process` | stdout.write, env (restricted subset) |

---

## 9. Interpreter Loop

```rust
pub struct Interpreter {
    env: Arc<Environment>,
    frames: Vec<ExecutionFrame>,
}

impl Interpreter {
    pub async fn evaluate(&mut self, stmts: &[Stmt]) -> Result<DriftValue, RuntimeError> {
        for stmt in stmts {
            match stmt {
                Stmt::VariableDecl { name, init, .. } => {
                    let value = self.eval_expr(init).await?;
                    self.env.define_let(name, value);
                }
                Stmt::FunctionDecl { name, async_, params, body } => {
                    let func = DriftFunction {
                        name: Some(name.clone()),
                        async_: *async_,
                        params: params.clone(),
                        body: body.clone(),
                        closure: Arc::clone(&self.env),
                    };
                    self.env.define_const(name, DriftValue::Function(func));
                }
                Stmt::ExportDecl { decl } => {
                    self.evaluate(&[*decl.clone()]).await?;
                    // mark binding as exported
                }
                Stmt::Return { value } => {
                    let val = self.eval_expr(value).await?;
                    return Ok(val);  // propagates through frames
                }
                // ... etc
            }
        }
        Ok(DriftValue::Undefined)
    }

    async fn eval_expr(&mut self, expr: &Expr) -> Result<DriftValue, RuntimeError> {
        match expr {
            Expr::Call { callee, args } => {
                let func = self.eval_expr(callee).await?;
                let resolved_args = futures::future::join_all(
                    args.iter().map(|a| self.eval_expr(a))
                ).await;
                self.call_function(func, resolved_args).await
            }
            Expr::Await(inner) => {
                let promise = self.eval_expr(inner).await?;
                self.await_promise(promise).await
            }
            // ... etc
        }
    }
}
```

---

## 10. Error Handling

### 10.1 Runtime Errors

```rust
pub enum RuntimeError {
    Type(String),              // type mismatch
    Reference(String),         // undefined variable
    Range(String),             // out of range
    Syntax(String),            // parse error
    Permission(String),        // sandbox violation
    Host(String),              // error from host binding
    Timeout(u64),              // execution timeout (ms)
    User(DriftValue),          // thrown by script
}
```

### 10.2 Try/Catch Semantics

```
try {
    // RuntimeError captured as catch variable
} catch (e) {
    // e is DriftValue::String with error message
} finally {
    // always executes
}
```

---

## 11. Compiler Pipeline (Phase 5)

When the compiler is enabled:

```
CST → HIR → ControlFlowGraph → SSA → RegisterAlloc → Bytecode
```

### 11.1 Bytecode Format

```rust
pub enum OpCode {
    // Stack ops
    Push(DriftValue),           // push constant
    Pop,                        // discard top
    Dup,                        // duplicate top

    // Variable access
    Load(String),               // push env[name]
    Store(String),              // pop → env[name]
    LoadGlobal(String),         // push globals[name]

    // Control flow
    Jump(i32),                  // relative offset
    JumpIfFalse(i32),           // pop, jump if falsy
    JumpIfTrue(i32),            // pop, jump if truthy
    Call(u16),                  // call with N args from stack
    Return,                     // return top of stack
    Throw,                      // throw top of stack
    TryPush(i32),               // push catch handler offset
    TryPop,                     // pop catch handler

    // Operations
    BinaryOp(BinaryOp),
    UnaryOp(UnaryOp),

    // Async
    Await,                      // suspend if top is Promise
    All(u16),                   // Promise.all with N items
    Race(u16),                  // Promise.race with N items

    // Objects
    NewArray(u16),              // create array from N stack values
    NewObject(u16),             // create object from N*2 stack values (key, value)
    Member,                     // obj[key] → push result
    SetMember,                  // value, obj, key → obj[key] = value
}
```

### 11.2 VM Loop

```rust
impl Vm {
    pub fn run(&mut self, bytecode: &[OpCode]) -> Result<DriftValue, RuntimeError> {
        let mut ip: usize = 0;
        loop {
            match &bytecode[ip] {
                OpCode::Push(val) => self.stack.push(val.clone()),
                OpCode::Load(name) => {
                    let val = self.env.get(name)?;
                    self.stack.push(val);
                }
                OpCode::Call(nargs) => {
                    let args: Vec<_> = (0..*nargs).map(|_| self.stack.pop().unwrap()).rev().collect();
                    let func = self.stack.pop().unwrap();
                    self.call(func, args)?;
                }
                OpCode::JumpIfFalse(offset) => {
                    let cond = self.stack.pop().unwrap();
                    if !cond.is_truthy() {
                        ip = (ip as i32 + offset) as usize;
                        continue;
                    }
                }
                OpCode::Return => return Ok(self.stack.pop().unwrap_or(DriftValue::Undefined)),
                // ... etc
            }
            ip += 1;
        }
    }
}
```

---

## 12. Crate Map

```
crates/
├── drift-script/              # Language core (parser, HIR, interpreter, VM)
│   ├── src/
│   │   ├── lexer.rs           # Tokenizer
│   │   ├── parser.rs          # pest grammar + CST→HIR lowering
│   │   ├── hir.rs             # AST type definitions
│   │   ├── value.rs           # DriftValue + DriftFunction
│   │   ├── environment.rs     # Scope chain
│   │   ├── interpreter.rs     # Tree-walk interpreter
│   │   ├── compiler.rs        # HIR→bytecode (Phase 5)
│   │   ├── vm.rs              # Register VM (Phase 5)
│   │   ├── module.rs          # Module loader + cache
│   │   ├── error.rs           # RuntimeError
│   │   └── lib.rs
│   └── tests/
│       ├── lexer_tests.rs
│       ├── parser_tests.rs
│       ├── interpreter_tests.rs
│       └── snapshot_tests/    # .drift → expected output
│
├── drift-script-stdlib/       # Standard library bindings
│   ├── src/
│   │   ├── fs.rs
│   │   ├── shell.rs
│   │   ├── http.rs
│   │   ├── log.rs
│   │   ├── console.rs
│   │   └── lib.rs
│
├── drift-script-ai/           # AI primitive bindings
│   ├── src/
│   │   ├── acp.rs
│   │   ├── mcp.rs
│   │   ├── llm.rs
│   │   ├── workflow.rs
│   │   └── lib.rs
│
└── drift/                     # CLI integration (drift run)
    └── src/
        └── run.rs             # Script loading + interpreter bootstrap
```
