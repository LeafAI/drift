use std::collections::HashMap;
use std::sync::Arc;

use drift_script::{ScriptParser, Stmt};
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

use crate::diagnostics::parse_error_to_diagnostics;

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

    fn get_keyword_completion_items() -> Vec<CompletionItem> {
        let keywords = vec![
            ("let", "Declares a block-scoped variable, optionally initializing it to a value.", CompletionItemKind::KEYWORD),
            ("const", "Declares a block-scoped constant, initializing it to a value.", CompletionItemKind::KEYWORD),
            ("function", "Declares a function with the specified parameters.", CompletionItemKind::KEYWORD),
            ("async", "Declares an asynchronous function.", CompletionItemKind::KEYWORD),
            ("await", "Waits for a Promise to resolve.", CompletionItemKind::KEYWORD),
            ("if", "Executes a statement if a condition is truthy.", CompletionItemKind::KEYWORD),
            ("else", "Executes a statement if the preceding condition is falsy.", CompletionItemKind::KEYWORD),
            ("for", "Creates a loop that iterates over a sequence.", CompletionItemKind::KEYWORD),
            ("while", "Creates a loop that executes while a condition is truthy.", CompletionItemKind::KEYWORD),
            ("return", "Exits a function and returns a value.", CompletionItemKind::KEYWORD),
            ("throw", "Throws a user-defined exception.", CompletionItemKind::KEYWORD),
            ("try", "Begins a try...catch block for error handling.", CompletionItemKind::KEYWORD),
            ("catch", "Handles exceptions thrown in the try block.", CompletionItemKind::KEYWORD),
            ("finally", "Executes after try/catch, regardless of outcome.", CompletionItemKind::KEYWORD),
            ("export", "Exports a binding from the module.", CompletionItemKind::KEYWORD),
            ("import", "Imports bindings from another module.", CompletionItemKind::KEYWORD),
            ("true", "Boolean literal representing truth.", CompletionItemKind::VALUE),
            ("false", "Boolean literal representing falsity.", CompletionItemKind::VALUE),
            ("null", "Literal representing the intentional absence of any object value.", CompletionItemKind::VALUE),
            ("undefined", "Primitive value automatically assigned to variables that have just been declared.", CompletionItemKind::VALUE),
            ("typeof", "Operator returning the type of its operand.", CompletionItemKind::KEYWORD),
        ];

        keywords
            .into_iter()
            .map(|(label, documentation, kind)| CompletionItem {
                label: label.to_string(),
                kind: Some(kind),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: documentation.to_string(),
                })),
                ..Default::default()
            })
            .collect()
    }

    fn get_hover_for_identifier(ident: &str) -> Option<Hover> {
        let hover_info = HashMap::from([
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

        hover_info.get(ident).map(|desc| Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: desc.to_string(),
            }),
            range: None,
        })
    }

    fn collect_document_symbols(stmts: &[Stmt]) -> Vec<DocumentSymbol> {
        let mut symbols = Vec::new();

        for stmt in stmts {
            match stmt {
                Stmt::VariableDecl { name, .. } => {
                    #[allow(deprecated)]
                    symbols.push(DocumentSymbol {
                        name: name.clone(),
                        detail: Some("variable".to_string()),
                        kind: SymbolKind::VARIABLE,
                        tags: None,
                        deprecated: None,
                        range: Range::default(),
                        selection_range: Range::default(),
                        children: None,
                    });
                }
                Stmt::FunctionDecl { name, params, .. } => {
                    let param_names: Vec<String> = params.iter().map(|p| p.name.clone()).collect();
                    #[allow(deprecated)]
                    symbols.push(DocumentSymbol {
                        name: name.clone(),
                        detail: Some(format!("function({})", param_names.join(", "))),
                        kind: SymbolKind::FUNCTION,
                        tags: None,
                        deprecated: None,
                        range: Range::default(),
                        selection_range: Range::default(),
                        children: None,
                    });
                }
                Stmt::ExportDecl { decl } => {
                    let mut inner = Self::collect_document_symbols(&[*decl.clone()]);
                    for sym in &mut inner {
                        sym.name = format!("export {}", sym.name);
                    }
                    symbols.extend(inner);
                }
                Stmt::Block(body) => {
                    symbols.extend(Self::collect_document_symbols(body));
                }
                _ => {}
            }
        }

        symbols
    }

    fn find_import_source(stmts: &[Stmt], _target_line: u32, source: &str) -> Option<String> {
        for stmt in stmts {
            if let Stmt::ImportDecl { source: src, .. } = stmt {
                if source.contains(src) {
                    return Some(src.clone());
                }
            }
        }
        None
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
                    trigger_characters: None,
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

    async fn completion(&self, _: CompletionParams) -> Result<Option<CompletionResponse>> {
        let items = Self::get_keyword_completion_items();
        Ok(Some(CompletionResponse::Array(items)))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        if let Some(text) = self.documents.read().unwrap().get(&uri) {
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

        if let Some(text) = self.documents.read().unwrap().get(&uri) {
            if let Ok(stmts) = self.parser.parse(text) {
                if let Some(source) = Self::find_import_source(&stmts, position.line, text) {
                    if let Some(base_path) = uri.to_file_path().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())) {
                        let target_path = base_path.join(&source);
                        if target_path.exists() {
                            if let Ok(target_uri) = Url::from_file_path(target_path) {
                                return Ok(Some(GotoDefinitionResponse::Scalar(Location {
                                    uri: target_uri,
                                    range: Range::default(),
                                })));
                            }
                        }
                    }
                }
            }
        }

        Ok(None)
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = params.text_document.uri;

        if let Some(text) = self.documents.read().unwrap().get(&uri) {
            if let Ok(stmts) = self.parser.parse(text) {
                let symbols = Self::collect_document_symbols(&stmts);
                return Ok(Some(DocumentSymbolResponse::Nested(symbols)));
            }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_completion_items_count() {
        let items = Backend::get_keyword_completion_items();
        assert_eq!(items.len(), 21);
    }

    #[test]
    fn test_completion_has_let() {
        let items = Backend::get_keyword_completion_items();
        let has_let = items.iter().any(|item| item.label == "let");
        assert!(has_let);
    }

    #[test]
    fn test_completion_has_function() {
        let items = Backend::get_keyword_completion_items();
        let has_function = items.iter().any(|item| item.label == "function");
        assert!(has_function);
    }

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
    fn test_collect_document_symbols() {
        let parser = ScriptParser::new();
        let source = "const x = 42; function foo(a, b) { return a + b; }";
        let stmts = parser.parse(source).unwrap();
        let symbols = Backend::collect_document_symbols(&stmts);
        
        assert_eq!(symbols.len(), 2);
        assert_eq!(symbols[0].name, "x");
        assert_eq!(symbols[0].kind, SymbolKind::VARIABLE);
        assert_eq!(symbols[1].name, "foo");
        assert_eq!(symbols[1].kind, SymbolKind::FUNCTION);
    }

    #[test]
    fn test_collect_document_symbols_with_export() {
        let parser = ScriptParser::new();
        let source = "export const x = 42;";
        let stmts = parser.parse(source).unwrap();
        let symbols = Backend::collect_document_symbols(&stmts);
        
        assert_eq!(symbols.len(), 1);
        assert!(symbols[0].name.contains("export"));
    }
}
