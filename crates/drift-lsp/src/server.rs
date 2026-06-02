use std::collections::HashMap;
use std::sync::Arc;

use drift_script::{ScriptParser, Stmt};
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

use crate::diagnostics::parse_error_to_diagnostics;

// ── Global binding model ──────────────────────────────────────────────

struct BindingMember {
    name: &'static str,
    detail: &'static str,
    documentation: &'static str,
    kind: CompletionItemKind,
}

struct GlobalBinding {
    name: &'static str,
    detail: &'static str,
    documentation: &'static str,
    members: &'static [BindingMember],
}

fn global_bindings() -> &'static [GlobalBinding] {
    &[
        GlobalBinding {
            name: "process",
            detail: "object",
            documentation: "Runtime process information. Provides access to command-line arguments and environment variables.",
            members: &[
                BindingMember {
                    name: "args",
                    detail: "string[]",
                    documentation: "Array of command-line arguments passed to the script. `args[0]` is the first user argument after `--`.",
                    kind: CompletionItemKind::PROPERTY,
                },
                BindingMember {
                    name: "env",
                    detail: "object",
                    documentation: "Environment variables passed to the script via `--env KEY=VALUE`. Access with `process.env.KEY`.",
                    kind: CompletionItemKind::PROPERTY,
                },
            ],
        },
        GlobalBinding {
            name: "console",
            detail: "object",
            documentation: "Console output utilities for printing to stdout and stderr.",
            members: &[
                BindingMember {
                    name: "log",
                    detail: "fn(...args: any[]) -> void",
                    documentation: "Prints arguments to stdout, separated by spaces and followed by a newline.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "error",
                    detail: "fn(...args: any[]) -> void",
                    documentation: "Prints arguments to stderr, separated by spaces and followed by a newline.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "warn",
                    detail: "fn(...args: any[]) -> void",
                    documentation: "Prints a warning message to stderr.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "info",
                    detail: "fn(...args: any[]) -> void",
                    documentation: "Prints an informational message to stdout.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "acp",
            detail: "object",
            documentation: "ACP (Agent Client Protocol) bindings for session management and bidirectional messaging.",
            members: &[
                BindingMember {
                    name: "create",
                    detail: "fn(name: string) -> object",
                    documentation: "Creates a new ACP session. Returns `{ id, name, created_at, success }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "listSessions",
                    detail: "fn() -> object[]",
                    documentation: "Lists all active ACP sessions.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "closeAll",
                    detail: "fn() -> object",
                    documentation: "Closes all active ACP sessions. Returns `{ closed, total, success }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "send",
                    detail: "fn(text: string) -> object",
                    documentation: "Sends a message to the ACP client. Returns `{ success, error? }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "receive",
                    detail: "fn() -> object",
                    documentation: "Returns the current user prompt text as `{ text }`. Non-blocking — reads the inbox set before execution.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "llm",
            detail: "object",
            documentation: "LLM (Large Language Model) bindings for chat completion and text generation.",
            members: &[
                BindingMember {
                    name: "chat",
                    detail: "fn(prompt: string) -> object",
                    documentation: "Sends a chat prompt to the LLM and returns the response. Returns `{ text, tool_calls? }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "chatWithTools",
                    detail: "fn(prompt: string, tools: object[]) -> object",
                    documentation: "Sends a chat prompt with available tools to the LLM. Returns `{ text, tool_calls? }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "mcp",
            detail: "object",
            documentation: "MCP (Model Context Protocol) bindings for connecting to external tool servers.",
            members: &[
                BindingMember {
                    name: "connect",
                    detail: "fn(name: string, command: string, args: string[]) -> object",
                    documentation: "Connects to an MCP server via stdio. Returns `{ success, server }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "disconnect",
                    detail: "fn(name: string) -> object",
                    documentation: "Disconnects from the named MCP server. Returns `{ success, server }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "disconnectAll",
                    detail: "fn() -> object",
                    documentation: "Disconnects from all MCP servers. Returns `{ success, disconnected, total }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "listServers",
                    detail: "fn() -> string[]",
                    documentation: "Lists all connected MCP server names.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "listTools",
                    detail: "fn() -> string[]",
                    documentation: "Lists all available tools from all connected MCP servers.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "call",
                    detail: "fn(toolName: string, args?: object) -> object",
                    documentation: "Calls a tool on a connected MCP server. `toolName` format: `server::tool`. Returns the tool's result.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "workflow",
            detail: "object",
            documentation: "Workflow engine bindings for defining and executing step-based workflows.",
            members: &[
                BindingMember {
                    name: "define",
                    detail: "fn(name: string, steps: object[]) -> object",
                    documentation: "Defines a new workflow with the given name and step definitions. Returns `{ success }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "fs",
            detail: "object",
            documentation: "File system bindings — read, write, list, and manipulate files.",
            members: &[
                BindingMember {
                    name: "read",
                    detail: "fn(path: string) -> object",
                    documentation: "Reads and returns `{ path, content }` of the file at `path`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "write",
                    detail: "fn(path: string, content: string) -> object",
                    documentation: "Writes `content` to the file at `path`, creating parent dirs. Returns `{ path, bytesWritten }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "append",
                    detail: "fn(path: string, content: string) -> object",
                    documentation: "Appends `content` to the file at `path`, creating it if it doesn't exist. Returns `{ path, bytesWritten }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "copy",
                    detail: "fn(src: string, dst: string) -> object",
                    documentation: "Copies a file from `src` to `dst`. Returns `{ from, to, bytesCopied }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "move",
                    detail: "fn(src: string, dst: string) -> object",
                    documentation: "Moves/renames a file from `src` to `dst`. Returns `{ from, to, moved }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "delete",
                    detail: "fn(path: string) -> object",
                    documentation: "Deletes the file or directory at `path`. Returns `{ path, deleted }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "exists",
                    detail: "fn(path: string) -> boolean",
                    documentation: "Returns `true` if a file or directory exists at `path`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "info",
                    detail: "fn(path: string) -> object",
                    documentation: "Returns file metadata: `{ path, size, isFile, isDirectory, isSymlink, modified? }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "glob",
                    detail: "fn(pattern: string, baseDir?: string) -> object",
                    documentation: "Glob-matches files. Returns `{ pattern, matches, count }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "grep",
                    detail: "fn(path: string, pattern: string) -> object",
                    documentation: "Searches files for a regex pattern. Returns `{ path, pattern, files, totalFiles }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "readLines",
                    detail: "fn(path: string) -> object",
                    documentation: "Reads a file line by line. Returns `{ path, lines, count }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "join",
                    detail: "fn(...parts: string[]) -> string",
                    documentation: "Joins path segments into a full path. Handles platform-specific separators.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "shell",
            detail: "object",
            documentation: "Shell execution bindings — run system commands.",
            members: &[
                BindingMember {
                    name: "exec",
                    detail: "fn(command: string) -> object",
                    documentation: "Executes a shell command. Returns `{ stdout, stderr, exit_code }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "execIn",
                    detail: "fn(cwd: string, command: string) -> object",
                    documentation: "Executes a shell command in the given working directory. Returns `{ stdout, stderr, exit_code }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "http",
            detail: "object",
            documentation: "HTTP client bindings — make HTTP requests.",
            members: &[
                BindingMember {
                    name: "get",
                    detail: "fn(url: string) -> object",
                    documentation: "Performs an HTTP GET request. Returns `{ status, body }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "post",
                    detail: "fn(url: string, body: string) -> object",
                    documentation: "Performs an HTTP POST request. Returns `{ status, body }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "log",
            detail: "object",
            documentation: "Structured logging bindings — leveled log output.",
            members: &[
                BindingMember {
                    name: "info",
                    detail: "fn(msg: string) -> void",
                    documentation: "Logs an informational message.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "error",
                    detail: "fn(msg: string) -> void",
                    documentation: "Logs an error message.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "warn",
                    detail: "fn(msg: string) -> void",
                    documentation: "Logs a warning message.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "debug",
                    detail: "fn(msg: string) -> void",
                    documentation: "Logs a debug message.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "os",
            detail: "object",
            documentation: "Operating system utilities — sleep, timing, and process control.",
            members: &[
                BindingMember {
                    name: "sleep",
                    detail: "fn(ms: number) -> object",
                    documentation: "Pauses execution for the given number of milliseconds. Returns `{ slept }`.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "string",
            detail: "object",
            documentation: "String utilities — indexOf, contains, split, trim, replace, slice, and more.",
            members: &[
                BindingMember {
                    name: "indexOf",
                    detail: "fn(str: string, search: string) -> number",
                    documentation: "Returns the index of the first occurrence of `search` in `str`, or -1.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "contains",
                    detail: "fn(str: string, search: string) -> bool",
                    documentation: "Returns true if `str` contains `search`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "split",
                    detail: "fn(str: string, delim: string) -> array",
                    documentation: "Splits `str` by `delim` and returns an array of substrings.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "trim",
                    detail: "fn(str: string) -> string",
                    documentation: "Removes leading and trailing whitespace from `str`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "startsWith",
                    detail: "fn(str: string, prefix: string) -> bool",
                    documentation: "Returns true if `str` starts with `prefix`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "endsWith",
                    detail: "fn(str: string, suffix: string) -> bool",
                    documentation: "Returns true if `str` ends with `suffix`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "replace",
                    detail: "fn(str: string, from: string, to: string) -> string",
                    documentation: "Replaces the first occurrence of `from` with `to`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "replaceAll",
                    detail: "fn(str: string, from: string, to: string) -> string",
                    documentation: "Replaces all occurrences of `from` with `to`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "slice",
                    detail: "fn(str: string, start: number, end?: number) -> string",
                    documentation: "Returns a substring from `start` to `end` (exclusive).",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "length",
                    detail: "fn(str: string) -> number",
                    documentation: "Returns the character count of `str`.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "toLowerCase",
                    detail: "fn(str: string) -> string",
                    documentation: "Returns `str` converted to lowercase.",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "toUpperCase",
                    detail: "fn(str: string) -> string",
                    documentation: "Returns `str` converted to uppercase.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
        GlobalBinding {
            name: "json",
            detail: "object",
            documentation: "JSON serialization and deserialization — parse and stringify.",
            members: &[
                BindingMember {
                    name: "parse",
                    detail: "fn(json: string) -> any",
                    documentation: "Parses a JSON string into a Drift value (object, array, string, number, bool, or null).",
                    kind: CompletionItemKind::FUNCTION,
                },
                BindingMember {
                    name: "stringify",
                    detail: "fn(value: any, pretty?: bool | number) -> string",
                    documentation: "Converts a Drift value to a JSON string. Pass a truthy second argument for pretty-printing.",
                    kind: CompletionItemKind::FUNCTION,
                },
            ],
        },
    ]
}

// ── Backend ───────────────────────────────────────────────────────────

pub struct Backend {
    client: Client,
    documents: Arc<std::sync::RwLock<HashMap<Url, String>>>,
    parser: ScriptParser,
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            documents: Arc::new(std::sync::RwLock::new(HashMap::new())),
            parser: ScriptParser::new(),
        }
    }

    fn make_completion_item(label: &str, detail: &str, doc: &str, kind: CompletionItemKind) -> CompletionItem {
        let mut item = CompletionItem {
            label: label.to_string(),
            kind: Some(kind),
            detail: Some(detail.to_string()),
            documentation: Some(Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: doc.to_string(),
            })),
            ..Default::default()
        };
        // Functions get snippet-style parens after selection
        if matches!(kind, CompletionItemKind::FUNCTION) {
            item.insert_text = Some(format!("{label}($0)"));
            item.insert_text_format = Some(InsertTextFormat::SNIPPET);
        }
        item
    }

    fn get_completion_items() -> Vec<CompletionItem> {
        let mut items: Vec<CompletionItem> = Vec::new();

        // Language keywords
        let keywords = vec![
            ("let", "keyword", "Declares a block-scoped variable, optionally initializing it to a value."),
            ("const", "keyword", "Declares a block-scoped constant, initializing it to a value."),
            ("function", "keyword", "Declares a function with the specified parameters."),
            ("async", "keyword", "Declares an asynchronous function."),
            ("await", "keyword", "Waits for a Promise to resolve."),
            ("if", "keyword", "Executes a statement if a condition is truthy."),
            ("else", "keyword", "Executes a statement if the preceding condition is falsy."),
            ("for", "keyword", "Creates a loop that iterates over a sequence."),
            ("while", "keyword", "Creates a loop that executes while a condition is truthy."),
            ("return", "keyword", "Exits a function and returns a value."),
            ("throw", "keyword", "Throws a user-defined exception."),
            ("try", "keyword", "Begins a try...catch block for error handling."),
            ("catch", "keyword", "Handles exceptions thrown in the try block."),
            ("finally", "keyword", "Executes after try/catch, regardless of outcome."),
            ("export", "keyword", "Exports a binding from the module."),
            ("import", "keyword", "Imports bindings from another module."),
            ("true", "boolean", "Boolean literal representing truth."),
            ("false", "boolean", "Boolean literal representing falsity."),
            ("null", "null", "Literal representing the intentional absence of any object value."),
            ("undefined", "undefined", "Primitive value automatically assigned to variables that have just been declared."),
            ("typeof", "keyword", "Operator returning the type of its operand."),
        ];
        for (label, detail, doc) in keywords {
            items.push(Self::make_completion_item(label, detail, doc, CompletionItemKind::KEYWORD));
        }

        // Global bindings
        for binding in global_bindings() {
            items.push(Self::make_completion_item(
                binding.name, binding.detail, binding.documentation, CompletionItemKind::MODULE,
            ));
        }

        items
    }

    fn get_member_completions(parent: &str) -> Option<Vec<CompletionItem>> {
        global_bindings()
            .iter()
            .find(|b| b.name == parent)
            .map(|binding| {
                binding
                    .members
                    .iter()
                    .map(|m| Self::make_completion_item(m.name, m.detail, m.documentation, m.kind))
                    .collect()
            })
    }

    fn find_global(name: &str) -> Option<&'static GlobalBinding> {
        global_bindings().iter().find(|b| b.name == name)
    }

    fn find_member_doc(parent: &str, member: &str) -> Option<String> {
        global_bindings()
            .iter()
            .find(|b| b.name == parent)?
            .members
            .iter()
            .find(|m| m.name == member)
            .map(|m| format!("**`{}.{}`** — {}\n\n{}", parent, member, m.detail, m.documentation))
    }

    fn get_hover_for_identifier(ident: &str) -> Option<Hover> {
        // Check keywords first
        let keyword_hover: HashMap<&str, &str> = HashMap::from([
            ("let", "`let` declares a block-scoped variable that can be reassigned."),
            ("const", "`const` declares a block-scoped constant that cannot be reassigned."),
            ("function", "`function` declares a function with parameters and a body."),
            ("async", "`async` marks a function as asynchronous, enabling `await` usage."),
            ("await", "`await` pauses execution until a Promise resolves or rejects."),
            ("if", "`if` executes code conditionally based on a boolean expression."),
            ("else", "`else` provides an alternative execution path for an `if` statement."),
            ("for", "`for` creates a loop to iterate over iterable objects."),
            ("while", "`while` creates a loop that executes as long as a condition is true."),
            ("return", "`return` exits a function and optionally returns a value."),
            ("throw", "`throw` raises an exception that can be caught by try/catch."),
            ("try", "`try` wraps code that might throw an exception."),
            ("catch", "`catch` handles exceptions thrown in the preceding try block."),
            ("finally", "`finally` executes cleanup code after try/catch completes."),
            ("export", "`export` makes bindings available for import by other modules."),
            ("import", "`import` brings bindings exported by other modules into scope."),
            ("true", "`true` is the boolean literal for truth."),
            ("false", "`false` is the boolean literal for falsity."),
            ("null", "`null` represents the intentional absence of any object value."),
            ("undefined", "`undefined` indicates a variable has not been assigned a value."),
            ("typeof", "`typeof` returns a string indicating the type of its operand."),
        ]);

        if let Some(desc) = keyword_hover.get(ident) {
            return Some(Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: desc.to_string(),
                }),
                range: None,
            });
        }

        // Check global bindings
        if let Some(binding) = Self::find_global(ident) {
            let value = format!(
                "**`{}`** — {}\n\n{}",
                binding.name, binding.detail, binding.documentation
            );
            return Some(Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value,
                }),
                range: None,
            });
        }

        None
    }

    fn byte_offset_to_position(source: &str, offset: u32) -> Position {
        let offset = (offset as usize).min(source.len());
        let prefix = &source[..offset];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32;
        let last_newline = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let character = (offset - last_newline) as u32;
        Position::new(line, character)
    }

    fn span_to_range(source: &str, span: drift_script::Span) -> Range {
        Range::new(
            Self::byte_offset_to_position(source, span.start),
            Self::byte_offset_to_position(source, span.end),
        )
    }

    fn collect_document_symbols(stmts: &[Stmt], source: &str) -> Vec<DocumentSymbol> {
        let mut symbols = Vec::new();

        for stmt in stmts {
            match stmt {
                Stmt::VariableDecl { name, span, .. } => {
                    let range = Self::span_to_range(source, *span);
                    #[allow(deprecated)]
                    symbols.push(DocumentSymbol {
                        name: name.clone(),
                        detail: Some("variable".to_string()),
                        kind: SymbolKind::VARIABLE,
                        tags: None,
                        deprecated: None,
                        range,
                        selection_range: range,
                        children: None,
                    });
                }
                Stmt::FunctionDecl {
                    name, params, span, ..
                } => {
                    let range = Self::span_to_range(source, *span);
                    let param_names: Vec<String> =
                        params.iter().map(|p| p.name.clone()).collect();
                    #[allow(deprecated)]
                    symbols.push(DocumentSymbol {
                        name: name.clone(),
                        detail: Some(format!("function({})", param_names.join(", "))),
                        kind: SymbolKind::FUNCTION,
                        tags: None,
                        deprecated: None,
                        range,
                        selection_range: range,
                        children: None,
                    });
                }
                Stmt::ExportDecl { decl, span } => {
                    let range = Self::span_to_range(source, *span);
                    let mut inner =
                        Self::collect_document_symbols(&[*decl.clone()], source);
                    for sym in &mut inner {
                        sym.name = format!("export {}", sym.name);
                        sym.range = range;
                        sym.selection_range = range;
                    }
                    symbols.extend(inner);
                }
                Stmt::Block { body, .. } => {
                    symbols.extend(Self::collect_document_symbols(body, source));
                }
                _ => {}
            }
        }

        symbols
    }

    fn find_import_source(stmts: &[Stmt], _target_line: u32, source: &str) -> Option<String> {
        for stmt in stmts {
            if let Stmt::ImportDecl { source: src, .. } = stmt
                && source.contains(src) {
                    return Some(src.clone());
            }
        }
        None
    }

    /// Extracts the identifier at the given position, along with the
    /// preceding text on the same line (for detecting member access).
    fn get_identifier_at_position(&self, text: &str, position: Position) -> Option<String> {
        let lines: Vec<&str> = text.lines().collect();
        let line = lines.get(position.line as usize)?;
        let col = position.character as usize;

        let mut start = col;
        while start > 0 && line.chars().nth(start - 1).map(|c| c.is_alphanumeric() || c == '_' || c == '$').unwrap_or(false) {
            start -= 1;
        }

        let mut end = col;
        while end < line.len() && line.chars().nth(end).map(|c| c.is_alphanumeric() || c == '_' || c == '$').unwrap_or(false) {
            end += 1;
        }

        if start < end {
            Some(line[start..end].to_string())
        } else {
            None
        }
    }

    /// Returns the text before the cursor on the current line, useful for
    /// detecting whether the cursor is after a `.` and what the parent is.
    fn get_text_before_cursor(text: &str, position: &Position) -> String {
        let lines: Vec<&str> = text.lines().collect();
        let line = lines.get(position.line as usize).map(|l| *l).unwrap_or("");
        let col = (position.character as usize).min(line.len());
        line[..col].to_string()
    }

    /// If the cursor is right after `parent.`, returns the parent identifier.
    /// E.g. for `process.arg|c` → returns Some("process").
    fn get_member_access_parent(text: &str, position: &Position) -> Option<String> {
        let prefix = Self::get_text_before_cursor(text, position);

        // Check if the text immediately before cursor ends with a dot
        // and the identifier before that dot is a known global.
        if !prefix.ends_with('.') {
            // Also check: cursor is on a member name like process.arg|s
            // Find the last dot before cursor
            if let Some(dot_pos) = prefix.rfind('.') {
                let parent_start = prefix[..dot_pos].rfind(|c: char| !c.is_alphanumeric() && c != '_' && c != '$').map(|i| i + 1).unwrap_or(0);
                let parent = &prefix[parent_start..dot_pos];
                if Self::find_global(parent).is_some() {
                    return Some(parent.to_string());
                }
            }
            return None;
        }

        // Cursor is right after a dot: text looks like "process."
        let before_dot = &prefix[..prefix.len() - 1];
        let parent_start = before_dot.rfind(|c: char| !c.is_alphanumeric() && c != '_' && c != '$').map(|i| i + 1).unwrap_or(0);
        let parent = &before_dot[parent_start..];

        if Self::find_global(parent).is_some() {
            Some(parent.to_string())
        } else {
            None
        }
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, _: InitializeParams) -> Result<InitializeResult> {
        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
                completion_provider: Some(CompletionOptions {
                    resolve_provider: Some(false),
                    trigger_characters: Some(vec![".".to_string()]),
                    work_done_progress_options: Default::default(),
                    all_commit_characters: None,
                    completion_item: None,
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: "drift-lsp".to_string(),
                version: Some("0.1.0".to_string()),
            }),
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "Drift LSP server initialized")
            .await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        let text = params.text_document.text;

        self.documents
            .write()
            .unwrap()
            .insert(uri.clone(), text.clone());

        self.update_diagnostics(uri, text).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        let text = params.content_changes.into_iter().next().map(|c| c.text).unwrap_or_default();

        self.documents
            .write()
            .unwrap()
            .insert(uri.clone(), text.clone());

        self.update_diagnostics(uri, text).await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.documents
            .write()
            .unwrap()
            .remove(&params.text_document.uri);
        self.client
            .publish_diagnostics(params.text_document.uri, Vec::new(), None)
            .await;
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri;

        if let Some(text) = self.documents.read().unwrap().get(&uri) {
            let position = params.text_document_position.position;

            // If cursor is after a dot (member access), offer member completions
            if let Some(parent) = Self::get_member_access_parent(text, &position) {
                if let Some(members) = Self::get_member_completions(&parent) {
                    return Ok(Some(CompletionResponse::Array(members)));
                }
            }
        }

        // Otherwise return full keyword + global completions
        Ok(Some(CompletionResponse::Array(Self::get_completion_items())))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        if let Some(text) = self.documents.read().unwrap().get(&uri) {
            // Try member hover first: "process.args" → hover on "args"
            if let Some(parent) = Self::get_member_access_parent(text, &position) {
                if let Some(ident) = self.get_identifier_at_position(text, position) {
                    if let Some(doc) = Self::find_member_doc(&parent, &ident) {
                        return Ok(Some(Hover {
                            contents: HoverContents::Markup(MarkupContent {
                                kind: MarkupKind::Markdown,
                                value: doc,
                            }),
                            range: None,
                        }));
                    }
                }
            }

            // Fall back to simple identifier hover
            if let Some(ident) = self.get_identifier_at_position(text, position) {
                return Ok(Self::get_hover_for_identifier(&ident));
            }
        }

        Ok(None)
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        if let Some(text) = self.documents.read().unwrap().get(&uri)
            && let Ok(stmts) = self.parser.parse(text)
            && let Some(source) = Self::find_import_source(&stmts, position.line, text)
            && let Some(base_path) = uri.to_file_path().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())) {
                let target_path = base_path.join(&source);
                if target_path.exists()
                    && let Ok(target_uri) = Url::from_file_path(target_path) {
                        return Ok(Some(GotoDefinitionResponse::Scalar(Location {
                            uri: target_uri,
                            range: Range::default(),
                        })));
                }
        }

        Ok(None)
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = params.text_document.uri;

        if let Some(text) = self.documents.read().unwrap().get(&uri)
            && let Ok(stmts) = self.parser.parse(text) {
                let symbols = Self::collect_document_symbols(&stmts, text);
                return Ok(Some(DocumentSymbolResponse::Nested(symbols)));
        }

        Ok(Some(DocumentSymbolResponse::Nested(Vec::new())))
    }
}

impl Backend {
    async fn update_diagnostics(&self, uri: Url, text: String) {
        let diagnostics = match self.parser.parse(&text) {
            Ok(_) => Vec::new(),
            Err(e) => parse_error_to_diagnostics(&e, &text),
        };

        self.client.publish_diagnostics(uri, diagnostics, None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Completion tests ─────────────────────────────────────────

    #[test]
    fn test_completion_includes_keywords_and_globals() {
        let items = Backend::get_completion_items();
        // 21 keywords + 13 global bindings
        assert_eq!(items.len(), 34);
    }

    #[test]
    fn test_completion_has_let() {
        let items = Backend::get_completion_items();
        assert!(items.iter().any(|item| item.label == "let"));
    }

    #[test]
    fn test_completion_has_function() {
        let items = Backend::get_completion_items();
        assert!(items.iter().any(|item| item.label == "function"));
    }

    #[test]
    fn test_completion_has_process_global() {
        let items = Backend::get_completion_items();
        let process = items.iter().find(|item| item.label == "process").unwrap();
        assert_eq!(process.kind, Some(CompletionItemKind::MODULE));
        assert!(process.detail.as_deref() == Some("object"));
    }

    #[test]
    fn test_completion_has_acp_global() {
        let items = Backend::get_completion_items();
        assert!(items.iter().any(|item| item.label == "acp"));
    }

    #[test]
    fn test_completion_has_console_global() {
        let items = Backend::get_completion_items();
        assert!(items.iter().any(|item| item.label == "console"));
    }

    #[test]
    fn test_member_completions_for_process() {
        let members = Backend::get_member_completions("process").unwrap();
        assert_eq!(members.len(), 2);
        let names: Vec<&str> = members.iter().map(|m| m.label.as_str()).collect();
        assert!(names.contains(&"args"));
        assert!(names.contains(&"env"));
    }

    #[test]
    fn test_member_completions_for_acp() {
        let members = Backend::get_member_completions("acp").unwrap();
        let names: Vec<&str> = members.iter().map(|m| m.label.as_str()).collect();
        assert!(names.contains(&"send"));
        assert!(names.contains(&"receive"));
        assert!(names.contains(&"create"));
    }

    #[test]
    fn test_member_completions_for_unknown() {
        assert!(Backend::get_member_completions("nonexistent").is_none());
    }

    #[test]
    fn test_function_completion_has_snippet() {
        let members = Backend::get_member_completions("console").unwrap();
        let log = members.iter().find(|m| m.label == "log").unwrap();
        assert_eq!(log.insert_text.as_deref(), Some("log($0)"));
        assert_eq!(log.insert_text_format, Some(InsertTextFormat::SNIPPET));
    }

    #[test]
    fn test_member_completions_for_all_globals() {
        for binding in global_bindings() {
            let members = Backend::get_member_completions(binding.name)
                .unwrap_or_else(|| panic!("{} should have member completions", binding.name));
            assert!(!members.is_empty(), "{} should have at least one member", binding.name);
        }
    }

    // ── Hover tests ──────────────────────────────────────────────

    #[test]
    fn test_hover_for_let() {
        let hover = Backend::get_hover_for_identifier("let");
        assert!(hover.is_some());
    }

    #[test]
    fn test_hover_for_unknown() {
        let hover = Backend::get_hover_for_identifier("unknown_keyword");
        assert!(hover.is_none());
    }

    #[test]
    fn test_hover_for_process_global() {
        let hover = Backend::get_hover_for_identifier("process").unwrap();
        if let HoverContents::Markup(content) = &hover.contents {
            assert!(content.value.contains("Runtime process information"));
        } else {
            panic!("Expected Markup content");
        }
    }

    #[test]
    fn test_hover_for_all_globals() {
        for binding in global_bindings() {
            let hover = Backend::get_hover_for_identifier(binding.name)
                .unwrap_or_else(|| panic!("{} should have hover", binding.name));
            if let HoverContents::Markup(content) = &hover.contents {
                assert!(!content.value.is_empty(), "{} hover should not be empty", binding.name);
            } else {
                panic!("{} hover should be Markup", binding.name);
            }
        }
    }

    #[test]
    fn test_find_member_doc() {
        let doc = Backend::find_member_doc("process", "args").unwrap();
        assert!(doc.contains("`process.args`"));
        assert!(doc.contains("string[]"));
    }

    // ── Member access detection ──────────────────────────────────

    #[test]
    fn test_get_member_access_parent_after_dot() {
        let text = "process.args";
        let position = Position { line: 0, character: 8 }; // cursor at "process."
        let result = Backend::get_member_access_parent(text, &position);
        assert_eq!(result, Some("process".to_string()));
    }

    #[test]
    fn test_get_member_access_parent_mid_member() {
        let text = "process.args";
        let position = Position { line: 0, character: 10 }; // cursor at "process.ar|gs"
        let result = Backend::get_member_access_parent(text, &position);
        assert_eq!(result, Some("process".to_string()));
    }

    #[test]
    fn test_get_member_access_parent_no_dot() {
        let text = "process";
        let position = Position { line: 0, character: 4 };
        let result = Backend::get_member_access_parent(text, &position);
        assert_eq!(result, None);
    }

    #[test]
    fn test_get_member_access_parent_unknown_global() {
        let text = "foo.bar";
        let position = Position { line: 0, character: 5 };
        let result = Backend::get_member_access_parent(text, &position);
        assert_eq!(result, None);
    }

    #[test]
    fn test_get_member_access_parent_subscript() {
        // process.args[0] — hovering on "args"
        let text = "process.args[0]";
        let position = Position { line: 0, character: 10 }; // cursor on "args"
        let result = Backend::get_member_access_parent(text, &position);
        assert_eq!(result, Some("process".to_string()));
    }

    // ── Document symbols ─────────────────────────────────────────

    #[test]
    fn test_collect_document_symbols() {
        let parser = ScriptParser::new();
        let source = "const x = 42; function foo(a, b) { return a + b; }";
        let stmts = parser.parse(source).unwrap();
        let symbols = Backend::collect_document_symbols(&stmts, source);

        assert_eq!(symbols.len(), 2);
        assert_eq!(symbols[0].name, "x");
        assert_eq!(symbols[0].kind, SymbolKind::VARIABLE);
        assert_ne!(symbols[0].range, Range::default());
        assert_eq!(symbols[1].name, "foo");
        assert_eq!(symbols[1].kind, SymbolKind::FUNCTION);
        assert_ne!(symbols[1].range, Range::default());
    }

    #[test]
    fn test_collect_document_symbols_with_export() {
        let parser = ScriptParser::new();
        let source = "export const x = 42;";
        let stmts = parser.parse(source).unwrap();
        let symbols = Backend::collect_document_symbols(&stmts, source);

        assert_eq!(symbols.len(), 1);
        assert!(symbols[0].name.contains("export"));
        assert_ne!(symbols[0].range, Range::default());
    }
}
