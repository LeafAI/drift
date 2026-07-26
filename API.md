# Drift API Reference

Drift is a composable AI agent framework written in pure Rust. This document covers the public API of all library crates.

## Crates Overview

| Crate | Purpose |
|-------|---------|
| `drift-core` | Session management, workflow engine, memory, permissions |
| `drift-script` | Embedded scripting language (parser, HIR, interpreter, bytecode VM) |
| `drift-script-ai` | AI bindings — LLM, ACP, MCP, workflow, extensions for Drift Script |
| `drift-script-stdlib` | Standard library — fs, shell, http, json, log, os, process, string, object, console |
| `drift-script-signing` | Ed25519 script signing and verification |
| `drift-tools` | 18 built-in ACP-compatible tools + MCP client management |
| `drift-provider` | LLM provider abstraction via aisdk.rs (70+ providers) |

---

## drift-core

Core abstractions: session lifecycle, workflow execution, memory, and permissions.

### SessionManager

```rust
impl SessionManager {
    pub fn new() -> Self;
    pub fn with_persistence(base_dir: PathBuf, project_name: String) -> Self;
    pub fn create_session(&self, name: &str) -> Result<SessionId, CoreError>;
    pub fn create_session_with_id(&self, id: SessionId, name: &str) -> Result<SessionId, CoreError>;
    pub fn create_session_with_workflow(&self, name: &str, wf: WorkflowDefinition) -> Result<SessionId, CoreError>;
    pub fn get_session(&self, id: &SessionId) -> Option<Session>;
    pub fn session_exists(&self, id: &SessionId) -> bool;
    pub fn get_all_sessions(&self) -> Vec<SessionId>;
    pub fn add_message(&self, id: &SessionId, msg: Message) -> Result<(), CoreError>;
    pub fn get_messages(&self, id: &SessionId) -> Result<Vec<Message>, CoreError>;
    pub fn record_event(&self, id: &SessionId, event: TrajectoryEvent) -> Result<(), CoreError>;
    pub fn get_events(&self, id: &SessionId) -> Result<Vec<TrajectoryEvent>, CoreError>;
    pub fn delete_session(&self, id: &SessionId) -> Result<(), CoreError>;
    pub fn export_session(&self, id: &SessionId, format: ExportFormat) -> Result<String, CoreError>;
    pub fn import_session(&self, data: &str, format: ExportFormat) -> Result<SessionId, CoreError>;
}
```

### SessionStore

```rust
impl SessionStore {
    pub fn new(base_dir: PathBuf, project: String, session_id: SessionId) -> Self;
    pub fn save_metadata(&self, metadata: &SessionMetadata) -> Result<(), CoreError>;
    pub fn load_metadata(&self) -> Result<SessionMetadata, CoreError>;
    pub fn save_events(&self, events: &[TrajectoryEvent]) -> Result<(), CoreError>;
    pub fn load_events(&self) -> Result<Vec<TrajectoryEvent>, CoreError>;
    pub fn export_trajectory(&self, format: ExportFormat) -> Result<String, CoreError>;
    pub fn import_trajectory(&self, data: &str) -> Result<(), CoreError>;
}
```

### WorkflowEngine

```rust
impl WorkflowEngine {
    pub fn new() -> Self;
    pub fn start_workflow(&self, session_id: SessionId, definition: WorkflowDefinition) -> Result<(), CoreError>;
    pub fn get_workflow(&self, id: &SessionId) -> Option<WorkflowDefinition>;
    pub fn update_workflow(&self, id: SessionId, workflow: WorkflowDefinition) -> Result<(), CoreError>;

    /// Evaluate transitions against step output to determine next step.
    pub fn evaluate_transitions(
        transitions: &[Transition],
        output: &serde_json::Value,
    ) -> Option<String>;

    /// Execute a step with observer callbacks.
    pub fn execute_step_with_observers(
        id: &SessionId,
        step: &Step,
        context: &StepContext,
        executor: impl FnMut(&Step) -> Result<serde_json::Value, CoreError>,
    ) -> Result<serde_json::Value, CoreError>;
}
```

### WorkflowLoader

```rust
impl WorkflowLoader {
    pub fn new() -> Self;
    pub fn with_custom_dir(path: PathBuf) -> Self;
    pub fn load(&self, name: &str) -> Option<WorkflowDefinition>;
    pub fn load_all_with_source(&self) -> Vec<(WorkflowDefinition, WorkflowSource)>;
    pub fn project_loops_dir() -> PathBuf;
    pub fn global_loops_dir() -> PathBuf;
    pub fn custom_loops_dir() -> PathBuf;
}
```

### PermissionSet

```rust
impl PermissionSet {
    pub fn new() -> Self;
    pub fn allow(&mut self, pattern: &str);
    pub fn deny(&mut self, pattern: &str);
    pub fn check(&self, resource: &Permission) -> Result<(), PermissionError>;
    pub fn is_allowed(&self, resource: &Permission) -> bool;
}
```

### MemoryEntry

```rust
impl MemoryEntry {
    pub fn new(content: String) -> Self;     // UUIDv4 id, current timestamp
    pub fn content_hash(&self) -> u64;
}
// Fields: id: String, content: String, timestamp: u64
```

### MemoryManager

```rust
impl MemoryManager {
    pub fn new() -> Self;
    pub fn with_storage(path: PathBuf) -> Self;
    pub fn append(&mut self, entry: MemoryEntry) -> bool;       // false if duplicate
    pub fn append_content(&mut self, content: String) -> bool;   // convenience wrapper
    pub fn get(&self, id: &str) -> Option<&MemoryEntry>;
    pub fn update(&mut self, id: &str, content: String) -> bool;
    pub fn delete(&mut self, id: &str) -> bool;
    pub fn list(&self) -> &[MemoryEntry];
    pub fn get_all(&self) -> &[MemoryEntry];
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn contains(&self, content: &str) -> bool;
    pub fn clear(&mut self);
    pub fn save(&self) -> Result<(), CoreError>;
    pub fn load(&mut self) -> Result<(), CoreError>;
    pub fn as_system_prompt(&self) -> String;
}

impl Default for MemoryManager { fn default() -> Self; }
```

### Types

```rust
pub enum CoreError {
    LoopExecutionError(String), SessionNotFound(String), SessionAlreadyExists(String),
    MemoryError(String), YamlError(String), IoError(std::io::Error),
    LoopNotFound(String), ProtocolError(String), AiSdkError(String),
}

pub enum ExportFormat { Jsonl, Markdown }
pub enum SessionStatus { Active, Paused, Completed, Failed }

pub struct SessionId(pub String);
pub struct WorkflowDefinition { pub name: String, pub description: Option<String>, pub steps: Vec<Step>, ... }
pub struct StepContext { pub iteration_count: u64, pub total_iterations: u64 }
pub struct SessionMetadata { pub id: SessionId, pub name: String, pub created_at: String, pub status: SessionStatus, ... }

pub trait StepObserver {
    fn observe(&self, session_id: &SessionId, step: &Step, context: &StepContext, output: &serde_json::Value);
}
pub struct LoggingObserver; // implements StepObserver
pub fn validate_workflow(def: &WorkflowDefinition) -> Result<(), Vec<ValidationError>>;
```

---

## drift-script

An embedded JavaScript-like scripting language with parser, interpreter, and bytecode VM.

### ScriptParser

```rust
impl ScriptParser {
    pub fn new() -> Self;
    pub fn parse(&self, source: &str) -> Result<Vec<Stmt>, ParseError>;
}
```

### Interpreter

```rust
impl Interpreter {
    pub fn new() -> Self;
    pub fn with_env(env: Arc<Environment>) -> Self;
    pub fn with_trace(self, trace: bool) -> Self;
    pub fn with_trace_json(self, trace_json: bool) -> Self;
    pub async fn evaluate(&self, stmts: &[Stmt]) -> InterpretResult;
    pub fn evaluate_vm(&self, stmts: &[Stmt]) -> VmResult;
    pub fn env(&self) -> Arc<Environment>;
    pub fn register_native_fn(&self, name: &str, func: NativeFn);
    pub fn register_module(&self, name: &str, bindings: HashMap<String, DriftValue>);
    pub fn get_exported(&self, name: &str) -> Option<DriftValue>;
    pub fn get_all_exported(&self) -> HashMap<String, DriftValue>;
}

pub enum InterpretResult { Value(DriftValue), Error(RuntimeError), DelegateToVm(...) }
```

### Compiler

```rust
impl Compiler {
    pub fn compile_module(&mut self, stmts: &[Stmt]) -> Result<Chunk, CompileError>;
    pub fn compile_function(&mut self, name: Option<String>, params: &[Param],
        body: &[Stmt], closure: Arc<Environment>) -> Result<Arc<Chunk>, CompileError>;
}
```

### Vm

```rust
impl Vm {
    pub fn new(interpreter: Arc<Interpreter>, environment: Arc<Environment>) -> Self;
    pub fn run(&mut self, chunk: Arc<Chunk>) -> VmResult;
}

pub enum VmResult { Complete(DriftValue), Suspended(PromiseHandle), Error(RuntimeError) }
```

### Environment

```rust
impl Environment {
    pub fn new() -> Self;
    pub fn with_parent(parent: Arc<Environment>) -> Self;
    pub fn define(&self, name: &str, value: DriftValue);
    pub fn define_const(&self, name: &str, value: DriftValue);
    pub fn get(&self, name: &str) -> Option<DriftValue>;
    pub fn set(&self, name: &str, value: DriftValue) -> bool;
    pub fn get_at_depth(&self, name: &str, depth: usize) -> Option<DriftValue>;
    pub fn assign_at_depth(&self, name: &str, depth: usize, value: DriftValue);
    pub fn begin_scope(&self) -> Arc<Environment>;
    pub fn end_scope(&self) -> Option<Arc<Environment>>;
    pub fn depth(&self) -> usize;
}

pub trait BindingProvider: Send + Sync {
    fn name(&self) -> &str;
    fn inject(&self, env: &Arc<Environment>);
}
pub struct BindingRegistry {
    pub fn new() -> Self;
    pub fn register<T: BindingProvider + Clone + 'static>(&mut self, provider: T);
    pub fn inject_all(&self, env: &Arc<Environment>);
}
```

### ModuleLoader

```rust
impl ModuleLoader {
    pub fn new(base_path: PathBuf) -> Self;
    pub fn load(&self, name: &str, env: Arc<Environment>, interpreter: &Interpreter) -> Result<(), ModuleError>;
    pub fn load_source(&self, source: &str, name: &str, env: Arc<Environment>, interpreter: &Interpreter) -> Result<(), ModuleError>;
}
```

### DriftValue

```rust
pub enum DriftValue {
    Null, Undefined,
    Bool(bool), Number(f64), String(Arc<String>),
    Array(Vec<DriftValue>), Object(HashMap<String, DriftValue>),
    Function(DriftFunction), NativeFunction(NativeFn),
    Promise(PromiseHandle),
    Regex { pattern: String, flags: String },
}

pub type NativeFn = Arc<dyn Fn(Vec<DriftValue>) -> Pin<Box<dyn Future<Output = DriftValue> + Send>> + Send + Sync>;
```

### PromiseHandle

```rust
impl PromiseHandle {
    pub fn new() -> Self;
    pub fn resolve(&self, value: DriftValue);
    pub fn reject(&self, value: DriftValue);
    pub fn then(&self, on_fulfilled: NativeFn, on_rejected: NativeFn) -> Self;
    pub fn state(&self) -> PromiseState;
    pub fn poll(&self) -> Option<DriftValue>;
}

pub fn promise_all(promises: Vec<DriftValue>) -> DriftValue;
pub fn promise_race(promises: Vec<DriftValue>) -> DriftValue;
```

### HIR Types

```rust
pub enum Stmt {
    Expr { expr: Expr, span: Span }, VariableDecl { name: String, init: Option<Expr>, span: Span },
    FunctionDecl { name: String, params: Vec<Param>, body: Vec<Stmt>, span: Span },
    If { cond: Expr, then: Vec<Stmt>, else_: Option<Vec<Stmt>>, span: Span },
    While { cond: Expr, body: Vec<Stmt>, span: Span },
    For { init: Option<Box<Stmt>>, cond: Option<Expr>, update: Option<Expr>, body: Vec<Stmt>, span: Span },
    Return { value: Option<Expr>, span: Span }, Block(Vec<Stmt>),
    ImportDecl { from: String, specs: Vec<ImportSpec>, span: Span },
    ExportDecl { decl: Box<Stmt>, span: Span }, Throw { value: Expr, span: Span },
    Try { body: Vec<Stmt>, catch_param: Option<String>, catch_body: Vec<Stmt>, finally: Vec<Stmt>, span: Span },
}

pub enum Expr {
    Number(f64), String(String), Bool(bool), Null, Undefined, Ident(String),
    Array(Vec<ArrayElement>), Object(Vec<ObjectProperty>),
    Lambda { async_: bool, params: Vec<Param>, body: LambdaBody },
    Call { callee: Box<Expr>, args: Vec<Expr> },
    Member { object: Box<Expr>, property: String },
    Index { object: Box<Expr>, index: Box<Expr> },
    Unary { op: UnaryOp, operand: Box<Expr> },
    Binary { op: BinaryOp, left: Box<Expr>, right: Box<Expr> },
    Conditional { cond: Box<Expr>, then: Box<Expr>, else_: Box<Expr> },
    Assign { target: Box<Expr>, op: AssignOp, value: Box<Expr> },
    Await(Box<Expr>), Template(Vec<TemplatePart>),
    Regex { pattern: String, flags: String },
}

pub enum ArrayElement { Expr(Expr), Spread(Expr) }
pub enum ObjectProperty { KeyValue(String, Expr), Spread(Expr) }
pub enum LambdaBody { Expr(Box<Expr>), Block(Vec<Stmt>) }
pub enum BinaryOp { Eq, NotEq, StrictEq, StrictNotEq, Lt, Gt, Lte, Gte, Add, Sub, Mul, Div, Rem, Pow, And, Or }
pub enum UnaryOp { Not, Negate, Plus, Typeof }
pub enum AssignOp { Assign, AddAssign, SubAssign }
pub struct Span { pub start: u32, pub end: u32 }
```

### Bytecode (VM)

```rust
pub enum OpCode {
    PushConst, Pop, Dup,
    LoadLocal, StoreLocal, LoadUpvalue, StoreUpvalue, CloseUpvalue,
    LoadGlobal, StoreGlobal,
    Jump, JumpIfFalse, JumpIfTrue,
    Call, Return,
    Throw, TryPush, TryPop,
    BinaryOp, UnaryOp,
    NewArray, NewObject, MergeObject, MergeArray,
    NewRegex, GetMember, SetMember, GetIndex, SetIndex,
    NewFunction, NewLambda,
    Await, ModuleInit,
}

pub struct Instruction(u32); // byte 0 = opcode, bytes 1-2 = u16 operand, byte 3 = sub-opcode
pub struct Chunk { pub code: Vec<Instruction>, pub constants: Vec<DriftValue>, ... }
```

---

## drift-script-ai

AI bindings for Drift Script: LLM chat, ACP sessions, MCP tools, workflow execution, and extensions.

### DriftScriptAi

```rust
impl DriftScriptAi {
    pub fn builder() -> DriftScriptAiBuilder;
    pub fn inject_all(&self, env: &Environment);
}
```

### DriftScriptAiBuilder

```rust
impl DriftScriptAiBuilder {
    pub fn new() -> Self;
    pub fn with_acp(self, session_manager: Arc<SessionManager>) -> Self;
    pub fn with_mcp(self, manager: Arc<McpClientManager>) -> Self;
    pub fn with_mcp_binding(self, binding: McpBinding) -> Self;
    pub fn with_llm(self, provider: Arc<Mutex<Box<dyn TextGenerator>>>) -> Self;
    pub fn with_llm_and_middleware(self, provider: Arc<Mutex<Box<dyn TextGenerator>>>,
        middleware_hooks: Arc<Mutex<Vec<MiddlewareHook>>>) -> Self;
    pub fn with_workflow(self) -> Self;
    pub fn with_extensions(self) -> Self;
    pub fn with_tool_registry(self, registry: Arc<ToolRegistry>) -> Self;
    pub fn with_memory(self) -> Self;                                 // auto-resolves paths
    pub fn with_memory_binding(self, binding: MemoryBinding) -> Self; // explicit managers
    pub fn build(self) -> DriftScriptAi;
}
```

### Script API Summary

**`llm`** (global object):

| Method | Signature | Description |
|--------|-----------|-------------|
| `llm.chat` | `(messages, options?)` | Send messages to LLM, returns response text |
| `llm.stream` | `(messages, options?)` | Stream LLM response |
| `llm.structured` | `(messages, schema)` | Get structured JSON output |
| `llm.embed` | `(texts)` | Generate embeddings |
| `llm.countTokens` | `(text)` | Count tokens in text |
| `llm.conversation` | `()` | Create a stateful conversation |
| `llm.tools` | `()` | List all registered tool names |

**`tools`** (global object):

| Method | Signature | Description |
|--------|-----------|-------------|
| `tools.call` | `(name, args?)` | Call a built-in or custom tool. Returns `{ success, result }` or `{ success, error }` |
| `tools.list` | `(detailed?)` | List available tools. Returns `["name1", "name2"]` or detailed `[{ name, description, inputSchema }]` |

**`Object`** (global module):

| Method | Signature | Description |
|--------|-----------|-------------|
| `Object.keys` | `(obj)` | Returns array of key strings |
| `Object.values` | `(obj)` | Returns array of values |
| `Object.entries` | `(obj)` | Returns array of `{ key, value }` objects |

**`mcp`** (global object):

| Method | Signature | Description |
|--------|-----------|-------------|
| `mcp.connect` | `(name, config)` | Connect to an MCP server |
| `mcp.disconnect` | `(name)` | Disconnect from an MCP server |
| `mcp.disconnectAll` | `()` | Disconnect all servers |
| `mcp.tools` | `()` | List available MCP tools |
| `mcp.call` | `(toolName, args)` | Call an MCP tool. Returns `{ success, result }` on success, `{ success, error }` on failure |
| `mcp.listServers` | `()` | List connected servers |

**`acp`** (global object):

| Method | Signature | Description |
|--------|-----------|-------------|
| `acp.create` | `(name, providerConfig)` | Create an ACP session |
| `acp.listSessions` | `()` | List active sessions |
| `acp.closeAll` | `()` | Close all sessions |
| `acp.send` | `(sessionId, prompt)` | Send a prompt to a session |
| `acp.receive` | `(sessionId)` | Receive response from session |

**`workflow`** (global object):

| Method | Signature | Description |
|--------|-----------|-------------|
| `workflow.define` | `(name, definition)` | Define a workflow |
| `workflow.load` | `(name)` | Load a workflow by name |
| `workflow.run` | `(name, inputs?)` | Execute a workflow |
| `workflow.list` | `()` | List available workflows |
| `workflow.get` | `(name)` | Get workflow details |

**`memory`** (global object):

| Scope | Methods | Description |
|-------|---------|-------------|
| `memory.user` | `add(content)`, `list()`, `get(id)`, `update(id, content)`, `delete(id)` | Cross-project user memory (`~/.drift/memories.yaml`) |
| `memory.project` | `add(content)`, `list()`, `get(id)`, `update(id, content)`, `delete(id)` | Per-project memory (`~/.drift/projects/<sanitized>/memories.yaml`) |

Memories are auto-injected as system context before each LLM call (deduplicated across user + project scopes).

**`extensions`** (global object):

| Method | Signature | Description |
|--------|-----------|-------------|
| `extensions.tool.register` | `(name, handler, options?)` | Register a custom tool |
| `extensions.provider.register` | `(name, provider)` | Register a custom provider |
| `extensions.llm.use` | `(hook)` | Register LLM middleware hook |

### ConversationMessage

```rust
pub struct ConversationMessage {
    pub id: String,          // UUIDv4
    pub role: String,        // "system", "user", "assistant", "tool"
    pub content: String,
    pub compactable: bool,   // true by default
    pub timestamp: u64,      // unix epoch seconds
}

impl ConversationMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self;
    pub fn with_compactable(role: impl Into<String>, content: impl Into<String>, compactable: bool) -> Self;
}
```

### Conversation

```rust
impl Conversation {
    pub fn new(provider: Arc<Mutex<Box<dyn TextGenerator>>>) -> Self;
    pub fn with_registry(provider: ..., tool_registry: Option<Arc<Mutex<ToolRegistry>>>) -> Self;
    pub fn with_max_iterations(provider: ..., max: u32) -> Self;

    // Message management
    pub async fn append(&self, role: impl Into<String>, content: impl Into<String>);
    pub async fn append_with_opts(&self, role, content, compactable: bool);
    pub async fn history(&self) -> Vec<ConversationMessage>;    // alias: messages()
    pub async fn clear(&self);

    // Compaction control
    pub async fn mark_uncompactable(&self, id: &str) -> bool;
    pub async fn mark_compactable(&self, id: &str) -> bool;
    pub async fn compact(&self, keep_recent: usize, keep_system: bool) -> usize;
    pub async fn context_usage(&self) -> (usize, usize);        // (message_count, estimated_tokens)
    pub async fn set_context_limit(&self, limit: usize);

    // Send messages (handles tool-call loop, auto-compaction, memory injection)
    pub async fn send(&self, messages: DriftValue, tools: Option<DriftValue>) -> DriftValue;
}

```

**Script API:**

| Method | Signature | Description |
|--------|-----------|-------------|
| `.send` | `(messages, tools?)` | Send messages, run tool-call loop, auto-compact. Returns `{ text, finished, tool_calls, iterations, compacted }` |
| `.append` | `(role, content, opts?)` | Append a message to history. Returns `{ success }` |
| `.messages` | `()` | Get messages with full fields (id, role, content, compactable, timestamp) |
| `.history` | `()` | Get simple messages (role, content) |
| `.clear` | `()` | Clear conversation history. Returns `{ success }` |
| `.markUncompactable` | `(id)` | Protect a message from being compacted. Returns `{ success }` |
| `.markCompactable` | `(id)` | Allow compaction on a previously protected message. Returns `{ success }` |
| `.compact` | `(opts?)` | Compact history (keepRecent, keepSystem). Returns `{ compacted }` |
| `.contextUsage` | `()` | Get context usage. Returns `{ messageCount, estimatedTokens }` |
| `.setContextLimit` | `(n)` | Set auto-compaction threshold. Returns `{ success }` |

### MiddlewareHook
    pub pre_request: Option<PreRequestFn>,
    pub post_response: Option<PostResponseFn>,
}
```

### Public Helpers

```rust
pub fn build_messages(input: &DriftValue) -> Result<Vec<Message>, String>;
pub fn tool_calls_to_drift(calls: &[ToolCall]) -> DriftValue;
pub fn json_to_drift_value(value: &serde_json::Value) -> DriftValue;
pub fn drift_value_to_json(value: &DriftValue) -> serde_json::Value;
pub fn extract_string(args: &[DriftValue], index: usize, name: &str) -> Result<String, DriftValue>;
pub fn extract_string_array(args: &[DriftValue], index: usize, name: &str) -> Result<Vec<String>, DriftValue>;
pub fn make_error(msg: &str) -> DriftValue;
```

---

## drift-script-stdlib

Standard library providing filesystem, shell, HTTP, JSON, logging, OS, string, and console bindings.

```rust
impl BindingRegistry {
    pub fn new() -> Self;
    pub fn register_to(&self, interpreter: &Interpreter);
}
```

### Script API

**`console`** (global):
- `console.log(msg)` — print to stdout
- `console.error(msg)` — print to stderr

**`fs`** module:
- `fs.read(path)` — returns `{path, content}`
- `fs.write(path, content)` — returns `{path, bytesWritten}`
- `fs.append(path, content)` — returns `{path, bytesWritten}`
- `fs.copy(src, dst)` — returns `{from, to, bytesCopied}`
- `fs.move(src, dst)` — returns `{from, to, moved}`
- `fs.delete(path)` — returns `{path, deleted}`
- `fs.exists(path)` — returns boolean
- `fs.info(path)` — returns `{path, size, isFile, isDirectory, isSymlink, modified?}`
- `fs.glob(pattern, baseDir?)` — returns `{pattern, matches, count}`
- `fs.grep(path, pattern)` — returns `{path, pattern, files, totalFiles}`
- `fs.readLines(path)` — returns `{path, lines, count}`
- `fs.join(...parts)` — returns joined path string

**`shell`** module:
- `shell.exec(command, cwd?)` — returns `{stdout, stderr, code}`
- `shell.spawn(command, cwd?)` — returns `{pid, running}`

**`http`** module:
- `http.get(url)` — returns `{status, headers, body}`
- `http.post(url, body, contentType?)` — returns `{status, headers, body}`
- `http.fetch(url, method?, body?)` — returns `{status, headers, body}` (supports GET/POST/PUT/DELETE/PATCH/HEAD)

**`json`** module:
- `json.parse(str)` — returns parsed value
- `json.stringify(value, pretty?)` — returns string

**`log`** module:
- `log.info(msg)`, `log.warn(msg)`, `log.error(msg)`, `log.debug(msg)`

**`os`** module:
- `os.sleep(ms)` — returns `{slept}`
- `os.exit(code?)` — exits the process immediately (default code 0)

**`process`** module:
- `process.cwd()` — returns `{cwd: "/path/to/current"}`
- `process.chdir(path)` — changes working directory, returns `{cwd: "/new/path"}`
- `process.args` — string array of script arguments
- `process.env` — object of environment variables

**`object`** module:
- `Object.keys(obj)` → array of key strings
- `Object.values(obj)` → array of values
- `Object.entries(obj)` → array of `{ key, value }` objects

**`string`** module:
- `string.indexOf(str, search)` → number
- `string.contains(str, search)` → boolean
- `string.split(str, delim)` → array
- `string.trim(str)` → string
- `string.startsWith(str, prefix)` → boolean
- `string.endsWith(str, suffix)` → boolean
- `string.replace(str, from, to)` → string
- `string.replaceAll(str, from, to)` → string
- `string.replaceRegex(str, /pattern/flags, replacement)` → string — regex replace (first match)
- `string.replaceAllRegex(str, /pattern/flags, replacement)` → string — regex replace (all matches)
- `string.slice(str, start, end?)` → string
- `string.length(str)` → number
- `string.toLowerCase(str)` → string
- `string.toUpperCase(str)` → string

---

## drift-tools

Built-in ACP-compatible tools and MCP client infrastructure.

### Tool Trait

```rust
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn version(&self) -> &str { "0.1.0" }
    fn parameters_schema(&self) -> schemars::Schema;
    fn required_permissions(&self, input: &serde_json::Value) -> Vec<Permission>;
    fn execute(&self, input: &serde_json::Value) -> Result<serde_json::Value, Box<dyn Error + Send + Sync>>;
}
```

### ToolRegistry

```rust
impl ToolRegistry {
    pub fn new() -> Self;
    pub fn register<T: Tool + Send + Sync + 'static>(&mut self, name: &str, tool: T);
    pub fn get(&self, name: &str) -> Option<&(dyn Tool + Send + Sync)>;
    pub fn list(&self) -> Vec<String>;
    pub fn set_permissions(&mut self, permissions: PermissionSet);
    pub fn check_tool_permissions(&self, name: &str, input: &serde_json::Value) -> Result<(), PermissionError>;
}
```

### Built-in Tools

| Tool Name | Required Input | Returns |
|-----------|---------------|---------|
| `file_read` | path, start_line, end_line | path, content, total_lines, start_line, end_line |
| `file_write` | path, content | path, bytes_written |
| `file_append` | path, content | path, bytes_appended |
| `file_delete` | path | path, deleted |
| `file_copy` | source, destination | source, destination, bytes_copied |
| `file_move` | source, destination | source, destination, moved |
| `file_exists` | path | path, exists, is_file, is_dir |
| `file_info` | path | size, modified, is_directory, is_file |
| `file_glob` | pattern, working_dir? | pattern, working_dir, matches, count |
| `file_grep` | path, pattern | files, total_files, total_matches |
| `file_search` | path, pattern | path, pattern, matches, count |
| `file_edit` | path, start_line, end_line, content | edited, start_line, end_line, actual_end_line |
| `directory_create` | path | created, already_exists, is_directory |
| `directory_list` | path | files, directories |
| `shell_exec` | command, cwd? | stdout, stderr, exit_code |
| `script_exec` | source | executed |
| `web_fetch` | url | url, status, body |
| `web_download` | url, destination | url, destination, status, bytes_downloaded |

### McpClientManager

```rust
impl McpClientManager {
    pub fn new() -> Self;
    pub fn server_count(&self) -> usize;
    pub fn list_servers(&self) -> Vec<String>;
    pub fn get_server_status(&self, name: &str) -> Option<String>;
    pub fn get_server_info(&self, name: &str) -> Option<String>;
    pub fn add_server_stdio(&mut self, name: &str, command: &str, args: Vec<String>) -> Result<(), McpError>;
    pub fn add_server_http(&mut self, name: &str, url: &str, auth_header: Option<String>) -> Result<(), McpError>;
    pub fn remove_server(&mut self, name: &str) -> Result<(), McpError>;
    pub fn shutdown(&mut self);
    pub fn list_tools(&self) -> Vec<String>; // format: "server__tool"
    pub fn list_server_tools(&self, server_name: &str) -> Vec<String>;
    pub async fn execute_tool(&self, tool_name: &str, arguments: serde_json::Value) -> Result<serde_json::Value, McpError>;
}
pub trait McpClientProvider: Send + Sync { /* same execute_tool signature */ }
```

### McpServersConfig

```rust
impl McpServersConfig {
    pub fn load() -> Result<Self, McpConfigError>;
    pub fn load_from(base: &Path) -> Result<Self, McpConfigError>;
    pub fn load_from_path(path: &Path) -> Result<Self, McpConfigError>;
    pub fn load_all() -> Result<Vec<McpServerWithSource>, McpConfigError>;
    pub fn save(&self) -> Result<(), McpConfigError>;
    pub fn save_to(base: &Path) -> Result<(), McpConfigError>;
    pub fn save_to_path(path: &Path) -> Result<(), McpConfigError>;
    pub fn save_global(&self) -> Result<(), McpConfigError>;
    pub fn global_config_path() -> PathBuf;
}
```

---

## drift-provider

LLM provider abstraction built on aisdk.rs, supporting 70+ model providers.

### DriftProvider

```rust
impl DriftProvider {
    pub fn new(config: DriftProviderConfig) -> DriftProviderResult<Self>;
}
```

### DriftProviderConfig

```rust
impl DriftProviderConfig {
    pub fn new(provider_type: &str, model: &str) -> Self;
    pub fn with_api_key(self, key: &str) -> Self;
    pub fn with_base_url(self, url: &str) -> Self;
    pub fn with_max_tokens(self, tokens: u32) -> Self;
    pub fn with_temperature(self, temp: f64) -> Self;
    pub fn with_stream_include_usage(self, enabled: bool) -> Self;
    pub fn with_context_window(self, context_window: u32) -> Self;
}
```

`with_stream_include_usage(true)` makes streaming requests to OpenAI
chat-completions providers inject `stream_options: { include_usage: true }`, so
the terminal SSE chunk carries token usage. Default `false` (opt-in): some
OpenAI-compatible endpoints reject the field. In `~/.drift/config.yaml`, set it
per provider via `stream_include_usage: true`.

`with_context_window(n)` sets the model's total context-window size in tokens.
drift reports it to ACP clients as the usage denominator (`UsageUpdate.size`),
so they can display a "tokens used / context window" budget. Unset by default —
clients then receive `0` and show no budget. In `~/.drift/config.yaml`, set it
per provider via `context_window: 128000`.

#### `compaction` (global default + per-provider override)

Compaction keeps a conversation within the model's context window: a
**proactive** pre-emptive check before every turn, and a **reactive**
failure-triggered recovery after a turn is rejected as too long. Both are
**on by default**. Settings are a **global default** (top-level `compaction:`)
merged with an optional **per-provider override** (that provider's own
`compaction:` block); any key left unset in the provider override inherits the
global value; an entirely absent `compaction:` block anywhere reproduces the
table's defaults below. Resolved via `DriftConfig::resolve_compaction`.

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `enabled` | bool | `true` | Reactive master switch. `false` surfaces the raw context-length error instead of recovering. |
| `keep_recent_messages` | int | `8` | Most-recent messages kept verbatim (halved each reactive retry round, floored at 2; also the window proactive compaction keeps). |
| `max_rounds` | int | `2` | Max reactive compaction+retry rounds before surfacing the original error. |
| `auto_compact` | bool | `true` | Proactive master switch. `false` disables the pre-emptive threshold check (reactive recovery, if `enabled`, still applies). |
| `auto_compact_threshold` | float | `0.92` | Fraction of `context_window` occupied (by the prior turn's reported usage) at or above which drift proactively compacts before the next provider call. |
| `auto_compact_warn_threshold` | float | `0.80` | Fraction of `context_window` at or above which drift emits an advisory (non-mutating) notice, below the compact threshold. |
| `summary_style` | `structured` \| `prose` | `structured` | Compaction summary shape. `structured` asks for a fixed outline (primary intent, key technical concepts, files/code, errors/fixes, pending tasks, current work/next step); `prose` is free-form. |

Reactive compaction replaces older messages with a single detectable summary
(`[drift:compaction-summary v1] …`) and retries the turn.

```yaml
# global default, applies to every provider unless overridden below
compaction:
  auto_compact_threshold: 0.9

providers:
  minimax:
    type: anthropic-compatible
    compaction:
      enabled: true
      keep_recent_messages: 8
      max_rounds: 2
      auto_compact: true
      auto_compact_threshold: 0.85   # overrides the global 0.9 for this provider only
      auto_compact_warn_threshold: 0.8
      summary_style: structured
```

### ProviderRegistry

```rust
impl ProviderRegistry {
    pub fn new() -> Self;
    pub fn register(&mut self, name: &str, provider: DriftProvider);
    pub fn get(&self, name: &str) -> Option<&DriftProvider>;
    pub fn list(&self) -> Vec<String>;
    pub fn remove(&mut self, name: &str) -> bool;
}
```

### TextGenerator Trait

```rust
pub trait TextGenerator: Send + Sync {
    fn generate_text(&self, messages: &[Message], tools: Option<&[ToolDefinition]>)
        -> Result<GenerateResponse, DriftProviderError>;
    fn generate_text_with_tools(&self, messages: &[Message], tools: &[ToolDefinition])
        -> Result<GenerateResponse, DriftProviderError>;
}
```

### Types

```rust
pub struct GenerateResponse { pub text: String, pub tool_calls: Vec<ToolCall>, pub is_finished: bool }
pub struct ToolCall { pub name: String, pub arguments: serde_json::Value, pub id: Option<String> }
pub struct ToolResult { pub name: String, pub content: serde_json::Value, pub is_error: bool, pub id: Option<String> }

pub enum DriftProviderError { InitializationError, UnsupportedProviderType, ProviderNotFound, ... }
```

### Helper Functions

```rust
pub fn create_aisdk_tool(name: &str, description: &str, input_schema: serde_json::Value,
    execute_fn: impl Fn(...) -> ... + Send + Sync + 'static) -> aisdk::core::tools::Tool;

pub fn drift_tool_to_aisdk_tool(tool: &(dyn Tool + Send + Sync)) -> aisdk::core::tools::Tool;
pub fn create_tool_list_from_registry(registry: &ToolRegistry) -> aisdk::core::tools::ToolList;
pub fn create_filtered_tool_list_from_registry(registry: &ToolRegistry, filter: &[String]) -> aisdk::core::tools::ToolList;
```

### RateLimiter

```rust
impl RateLimiter {
    pub fn new(max_requests: u32, window_secs: u64) -> Self;
    pub fn acquire(&self) -> Result<(), RateLimitError>;
    pub fn available_tokens(&self) -> u32;
}
```

### Retry

```rust
pub struct RetryConfig { /* max_retries, base_delay_ms, max_delay_ms */ }
impl RetryConfig {
    pub fn new(max_retries: u32, base_delay_ms: u64, max_delay_ms: u64) -> Self;
    pub fn calculate_delay(&self, attempt: u32) -> u64;
}
pub async fn with_retry<T, F, E>(config: &RetryConfig, f: F) -> Result<T, E>
where F: Fn() -> Future<Output = Result<T, E>>;
```

---

## drift-script-signing

Ed25519 script signing and verification.

### Key Generation

```rust
pub fn generate_keypair() -> Result<(PathBuf, PathBuf), KeyError>;
pub fn generate_keypair_at(private_path: &Path, public_path: &Path) -> Result<(PathBuf, PathBuf), KeyError>;
pub fn default_keys_dir() -> PathBuf;
pub fn default_private_key_path() -> PathBuf;
pub fn default_public_key_path() -> PathBuf;
pub fn default_trusted_dir() -> PathBuf;
pub fn load_signing_key() -> Result<SigningKey, KeyError>;
pub fn load_signing_key_from(path: &Path) -> Result<SigningKey, KeyError>;
pub fn load_verifying_key() -> Result<VerifyingKey, KeyError>;
pub fn load_verifying_key_from(path: &Path) -> Result<VerifyingKey, KeyError>;
pub fn load_trusted_keys() -> Result<Vec<VerifyingKey>, KeyError>;
pub fn load_trusted_keys_from(dir: &Path) -> Result<Vec<VerifyingKey>, KeyError>;
```

### Signing

```rust
pub fn extract_signable_content(script: &str) -> String;
pub fn sign_content(content: &str, signing_key: &SigningKey) -> String;
pub fn sign_script(path: &Path) -> Result<(), SignError>;
pub fn sign_script_with_key(path: &Path, signing_key: &SigningKey) -> Result<(), SignError>;
```

### Verification

```rust
pub fn verify_script(path: &Path) -> Result<(), VerifyError>;
pub fn verify_script_any(path: &Path) -> Result<(), VerifyError>;
pub fn verify_script_with_key(path: &Path, key: &VerifyingKey) -> Result<(), VerifyError>;
pub fn verify_script_with_trusted_dir(path: &Path) -> Result<(), VerifyError>;
pub fn verify_script_with_trusted_keys(path: &Path, keys: &[VerifyingKey]) -> Result<(), VerifyError>;
pub fn verify_script_with_trusted_keys_from(path: &Path) -> Result<(), VerifyError>;
pub fn verify_content_with_key(content: &str, signature: &str, key: &VerifyingKey) -> Result<(), VerifyError>;
pub fn verify_content_with_trusted_keys(content: &str, signature: &str, keys: &[VerifyingKey]) -> Result<(), VerifyError>;
```

---

## CLI Commands (drift binary)

```
drift serve                        Run ACP server via stdio (default)
drift run <script>                 Execute a Drift script
  --check                          Parse only (validate syntax)
  --list                           List available scripts
  --trace                          Print trace log
  --trace-json                     Print full JSON trace
  --allow-untrusted                Skip signature verification
  --provider, --model              Override LLM provider/model
drift mcp add|remove|list|show|enable|disable|tools    Manage MCP servers
drift loops --list                 List workflow loops
drift loops --run <name>           Run a workflow loop
drift session export <id>          Export session trajectory
drift keygen                       Generate Ed25519 keypair
drift sign <script>                Sign a Drift script
```
