//! Main server loop: owns all state and processes LSP messages.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analyzer::{Analyzer, Job, Report};
use objc_semantic::source::{file_path, file_uri};
use objc_syntax::parser::ParsedFile;

use anyhow::Result;
use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    Notification as _, PublishDiagnostics,
};
use lsp_types::request::{
    CallHierarchyIncomingCalls, CallHierarchyOutgoingCalls, CallHierarchyPrepare,
    CodeActionRequest, Completion, DocumentSymbolRequest, FoldingRangeRequest, Formatting,
    GotoDeclaration, GotoDefinition, GotoImplementation, HoverRequest, InlayHintRequest,
    PrepareRenameRequest, References, Rename, Request as _, SemanticTokensFullRequest,
    TypeHierarchyPrepare, TypeHierarchySubtypes, TypeHierarchySupertypes, WorkspaceSymbolRequest,
};
use lsp_types::{
    CallHierarchyIncomingCallsParams, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    CodeAction, CodeActionParams, Diagnostic, DidChangeTextDocumentParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    DocumentFormattingParams, FoldingRangeParams, GotoDefinitionParams, HoverParams,
    InitializeParams, InitializeResult, InlayHintParams, Location, PublishDiagnosticsParams,
    ReferenceParams, RenameParams, SemanticTokensParams, ServerInfo, SymbolInformation, SymbolKind,
    TypeHierarchyPrepareParams, TypeHierarchySubtypesParams, TypeHierarchySupertypesParams, Uri,
    WorkspaceSymbolParams,
};

use objc_intelligence::code_actions::{syntax_code_actions, CodeActionContext};
use objc_intelligence::nullability::nullability_diagnostics;
use objc_project::{compile_db::CompileCommandsDb, sdk, xcodeproj::XcodeProject, FlagResolver};
use objc_semantic::ClangIndex;
use objc_store::{IndexStore, SymbolInput};
use objc_syntax::folding::folding_ranges;
use objc_syntax::{
    flat_symbols, inlay_hints::inlay_hints, symbols::document_symbols,
    tokens::semantic_tokens_full, ObjcParser,
};

use crate::capabilities::server_capabilities;

/// Per-document state.
struct Document {
    path: Option<PathBuf>,
    parsed: ParsedFile,
    version: i32,
    diagnostics: Vec<Diagnostic>,
    analysis_ticket: Option<Arc<()>>,
}

/// All server state.
/// Client-supplied options from `initializationOptions`.
#[derive(Debug, serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct InitOptions {
    log_level: Option<String>,
    extra_compiler_flags: Option<Vec<String>>,
    #[serde(default = "bool_true")]
    enable_nullability_checks: bool,
    #[serde(default)]
    enable_static_analyzer: bool,
}

fn bool_true() -> bool { true }

/// All server state.
pub struct Server {
    connection: Connection,
    documents: HashMap<Uri, Document>,
    parser: ObjcParser,
    /// libclang index for type-aware features.
    clang_index: ClangIndex,
    /// Resolves per-file compile flags (from compile_commands.json or xcodeproj).
    flag_resolvers: Vec<Box<dyn FlagResolver>>,
    /// Default SDK / GNUstep include flags (always prepended).
    base_flags: Vec<String>,
    /// Extra flags forwarded from VS Code settings.
    extra_flags: Vec<String>,
    /// Workspace-wide symbol index.
    store: Arc<IndexStore>,
    /// Feature flags from client initializationOptions.
    enable_nullability_checks: bool,
    analyzer: Option<Analyzer>,
    workspace_root: Option<PathBuf>,
}

impl Server {
    fn new(
        connection: Connection,
        workspace_root: Option<PathBuf>,
        opts: InitOptions,
    ) -> Result<Self> {
        let mut flag_resolvers: Vec<Box<dyn FlagResolver>> = Vec::new();
        if let Some(root) = &workspace_root {
            if let Some(db) = CompileCommandsDb::find_and_load(root) {
                flag_resolvers.push(Box::new(db));
            }
            if let Some(project) = XcodeProject::find_and_load(root) {
                flag_resolvers.push(Box::new(project));
            }
        }

        let base_flags = sdk::workspace_include_flags(workspace_root.as_deref());
        tracing::info!("Server::new: base_flags = {:?}", base_flags);

        tracing::info!("Server::new: creating ClangIndex...");
        let clang_index = ClangIndex::new()?;
        tracing::info!("Server::new: ClangIndex created");

        tracing::info!("Server::new: creating IndexStore...");
        let store = Arc::new(IndexStore::in_memory()?);
        tracing::info!("Server::new: IndexStore created");

        tracing::info!("Server::new: creating ObjcParser...");
        let parser = ObjcParser::new()?;
        tracing::info!("Server::new: ObjcParser created");
        tracing::info!("Server::new: Server ready");

        Ok(Self {
            connection,
            documents: HashMap::new(),
            parser,
            clang_index,
            flag_resolvers,
            workspace_root,
            base_flags,
            extra_flags: opts.extra_compiler_flags.unwrap_or_default(),
            store,
            enable_nullability_checks: opts.enable_nullability_checks,
            analyzer: opts.enable_static_analyzer.then(Analyzer::new),
        })
    }
    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// Resolve compilation flags for a file: compile_db flags + base SDK flags + extra flags.
    fn flags_for(&self, path: &Path) -> Vec<String> {
        let mut flags = self.base_flags.clone();
        if let Some(config) = self.flag_resolvers.iter().find_map(|r| r.flags_for(path)) {
            flags.push(format!("-working-directory={}", config.working_dir.display()));
            flags.extend(config.args);
        }
        flags.extend(self.extra_flags.clone());
        // Tell clang the language explicitly for header files — without this,
        // libclang treats .h as plain C and rejects ObjC syntax.
        if path.extension().and_then(|e| e.to_str()) == Some("h") {
            flags.insert(0, "objective-c-header".to_owned());
            flags.insert(0, "-x".to_owned());
        }
        flags
    }

    // -----------------------------------------------------------------------
    // Message dispatch
    // -----------------------------------------------------------------------

    fn handle_request(&mut self, req: Request) -> Result<()> {
        tracing::info!("handle_request: method={:?}", req.method);
        match req.method.as_str() {
            DocumentSymbolRequest::METHOD => self.on_document_symbol(req)?,
            HoverRequest::METHOD => self.on_hover(req)?,
            Completion::METHOD => self.on_completion(req)?,
            GotoDefinition::METHOD => self.on_goto_definition(req)?,
            GotoDeclaration::METHOD => self.on_goto_declaration(req)?,
            SemanticTokensFullRequest::METHOD => self.on_semantic_tokens_full(req)?,
            References::METHOD => self.on_references(req)?,
            GotoImplementation::METHOD => self.on_goto_implementation(req)?,
            InlayHintRequest::METHOD => self.on_inlay_hint(req)?,
            PrepareRenameRequest::METHOD => self.on_prepare_rename(req)?,
            Rename::METHOD => self.on_rename(req)?,
            CodeActionRequest::METHOD => self.on_code_action(req)?,
            WorkspaceSymbolRequest::METHOD => self.on_workspace_symbol(req)?,
            Formatting::METHOD => self.on_formatting(req)?,
            FoldingRangeRequest::METHOD => self.on_folding_range(req)?,
            CallHierarchyPrepare::METHOD => self.on_call_hierarchy_prepare(req)?,
            CallHierarchyIncomingCalls::METHOD => self.on_call_hierarchy_incoming(req)?,
            CallHierarchyOutgoingCalls::METHOD => self.on_call_hierarchy_outgoing(req)?,
            TypeHierarchyPrepare::METHOD => self.on_type_hierarchy_prepare(req)?,
            TypeHierarchySupertypes::METHOD => self.on_type_hierarchy_supertypes(req)?,
            TypeHierarchySubtypes::METHOD => self.on_type_hierarchy_subtypes(req)?,
            _ => {
                // Unknown request: send empty response to avoid client timeout.
                let resp = Response::new_ok(req.id, serde_json::Value::Null);
                self.connection.sender.send(Message::Response(resp))?;
            }
        }
        Ok(())
    }

    fn handle_notification(&mut self, notif: Notification) -> Result<()> {
        match notif.method.as_str() {
            DidOpenTextDocument::METHOD => self.on_did_open(notif)?,
            DidChangeTextDocument::METHOD => self.on_did_change(notif)?,
            DidSaveTextDocument::METHOD => self.on_did_save(notif)?,
            DidCloseTextDocument::METHOD => self.on_did_close(notif)?,
            _ => {}
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Document sync
    // -----------------------------------------------------------------------

    fn on_did_open(&mut self, notif: Notification) -> Result<()> {
        let params: DidOpenTextDocumentParams = serde_json::from_value(notif.params)?;
        let doc = params.text_document;
        self.set_document(doc.uri, doc.version, doc.text)
    }

    fn set_document(&mut self, uri: Uri, version: i32, text: String) -> Result<()> {
        let path = file_path(&uri);
        let parsed = self.parser.parse(text)?;
        if let Some(path) = &path {
            self.index_content(path, &parsed);
        }
        self.documents.insert(
            uri.clone(),
            Document {
                path,
                parsed,
                version,
                diagnostics: Vec::new(),
                analysis_ticket: None,
            },
        );
        self.refresh_document_and_dependents(&uri)
    }

    fn on_did_change(&mut self, notif: Notification) -> Result<()> {
        let params: DidChangeTextDocumentParams = serde_json::from_value(notif.params)?;
        let doc = params.text_document;
        if self
            .documents
            .get(&doc.uri)
            .is_some_and(|current| doc.version > current.version)
        {
            if let Some(change) = params.content_changes.into_iter().last() {
                self.set_document(doc.uri, doc.version, change.text)?;
            }
        }
        Ok(())
    }

    fn on_did_save(&mut self, notif: Notification) -> Result<()> {
        let params: DidSaveTextDocumentParams = serde_json::from_value(notif.params)?;
        let uri = params.text_document.uri;
        let Some(doc) = self.documents.get(&uri) else {
            return Ok(());
        };
        let version = doc.version;
        if let Some(text) = params.text.filter(|t| t != &doc.parsed.source) {
            self.set_document(uri.clone(), version, text)?;
        } else {
            self.refresh_document_and_dependents(&uri)?;
        }
        if let (Some(analyzer), Some(path)) = (&self.analyzer, file_path(&uri)) {
            let flags = self.flags_for(&path);
            let doc = self.documents.get_mut(&uri).unwrap();
            let ticket = doc.analysis_ticket.insert(Arc::new(()));
            analyzer.jobs.send(Job {
                uri,
                path,
                flags,
                text: doc.parsed.source.clone(),
                ticket: Arc::downgrade(ticket),
            })?;
        }
        Ok(())
    }

    fn on_did_close(&mut self, notif: Notification) -> Result<()> {
        let params: DidCloseTextDocumentParams = serde_json::from_value(notif.params)?;
        let uri = params.text_document.uri;
        self.documents.remove(&uri);
        if let Some(path) = file_path(&uri) {
            self.clang_index.dispose_file(&path);
        }
        self.send_diagnostics(&uri, Vec::new(), None)?;
        self.refresh_document_and_dependents(&uri)
    }

    fn buffers(&self) -> Vec<(&Path, &str)> {
        self.documents
            .values()
            .filter_map(|doc| Some((doc.path.as_deref()?, doc.parsed.source.as_str())))
            .collect()
    }

    fn index_content(&self, path: &Path, parsed: &ParsedFile) {
        let path_str = path.to_string_lossy();
        let flat = match flat_symbols(parsed) {
            Ok(f) => f,
            Err(e) => {
                tracing::debug!("index_content: flat_symbols failed: {e}");
                return;
            }
        };
        let inputs: Vec<SymbolInput> = flat
            .into_iter()
            .map(|s| SymbolInput {
                name: s.name,
                kind: s.kind_str,
                selector: s.selector,
                line: s.line,
                col: s.col,
                end_line: s.end_line,
                end_col: s.end_col,
            })
            .collect();
        if let Err(e) = self.store.index_file_symbols(&path_str, 0, &inputs) {
            tracing::warn!("index_content: store error: {e}");
        }
    }

    // -----------------------------------------------------------------------
    // Requests
    // -----------------------------------------------------------------------

    fn on_document_symbol(&mut self, req: Request) -> Result<()> {
        use lsp_types::DocumentSymbolParams;

        let (id, params): (RequestId, DocumentSymbolParams) =
            req.extract(DocumentSymbolRequest::METHOD)?;

        let uri = &params.text_document.uri;
        let result = if let Some(doc) = self.documents.get(uri) {
            match document_symbols(&doc.parsed) {
                Ok(syms) => serde_json::to_value(syms)?,
                Err(e) => {
                    tracing::warn!("documentSymbol error: {e}");
                    serde_json::Value::Array(vec![])
                }
            }
        } else {
            serde_json::Value::Array(vec![])
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_hover(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, HoverParams) = req.extract(HoverRequest::METHOD)?;
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;

        let result = if let Some(path) = file_path(uri) {
            match self.clang_index.hover_at(&path, pos) {
                Ok(Some(hover)) => serde_json::to_value(hover)?,
                Ok(None) => serde_json::Value::Null,
                Err(e) => {
                    tracing::warn!("hover error: {e}");
                    serde_json::Value::Null
                }
            }
        } else {
            serde_json::Value::Null
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_completion(&mut self, req: Request) -> Result<()> {
        use lsp_types::{CompletionParams, CompletionResponse};

        let (id, params): (RequestId, CompletionParams) = req.extract(Completion::METHOD)?;
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;

        let items = if let Some(path) = file_path(uri) {
            // Pass the current (possibly unsaved) buffer content so libclang
            // can complete without reading stale files from disk.
            match self.clang_index.complete_with_buffers(&path, pos, &self.buffers()) {
                Ok(items) => items,
                Err(e) => {
                    tracing::warn!("completion error: {e}");
                    vec![]
                }
            }
        } else {
            vec![]
        };

        let resp = Response::new_ok(
            id,
            serde_json::to_value(CompletionResponse::Array(items))?,
        );
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_goto_definition(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, GotoDefinitionParams) =
            req.extract(GotoDefinition::METHOD)?;
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;

        let result = if let Some(path) = file_path(uri) {
            match self.clang_index.definition_at(&path, pos) {
                Ok(Some(loc)) => serde_json::to_value(loc)?,
                Ok(None) => serde_json::Value::Null,
                Err(e) => {
                    tracing::warn!("goto-definition error: {e}");
                    serde_json::Value::Null
                }
            }
        } else {
            serde_json::Value::Null
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_goto_declaration(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, GotoDefinitionParams) =
            req.extract(GotoDeclaration::METHOD)?;
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;

        let result = if let Some(path) = file_path(uri) {
            match self.clang_index.declaration_at(&path, pos) {
                Ok(Some(loc)) => serde_json::to_value(loc)?,
                Ok(None) => serde_json::Value::Null,
                Err(e) => {
                    tracing::warn!("goto-declaration error: {e}");
                    serde_json::Value::Null
                }
            }
        } else {
            serde_json::Value::Null
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_references(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, ReferenceParams) = req.extract(References::METHOD)?;
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let include_decl = params.context.include_declaration;

        let result = if let Some(path) = file_path(uri) {
            match self.clang_index.references_at(&path, pos, include_decl) {
                Ok(locs) if !locs.is_empty() => serde_json::to_value(locs)?,
                Ok(_) => serde_json::Value::Null,
                Err(e) => {
                    tracing::warn!("find-references error: {e}");
                    serde_json::Value::Null
                }
            }
        } else {
            serde_json::Value::Null
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_semantic_tokens_full(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, SemanticTokensParams) =
            req.extract(SemanticTokensFullRequest::METHOD)?;
        let uri = &params.text_document.uri;

        let result = if let Some(doc) = self.documents.get(uri) {
            match semantic_tokens_full(&doc.parsed) {
                Ok(toks) => serde_json::to_value(toks)?,
                Err(e) => {
                    tracing::warn!("semantic tokens error: {e}");
                    serde_json::Value::Null
                }
            }
        } else {
            serde_json::Value::Null
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_goto_implementation(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, GotoDefinitionParams) =
            req.extract(GotoImplementation::METHOD)?;
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;

        let result = if let Some(path) = file_path(uri) {
            match self.clang_index.implementations_of(&path, pos) {
                Ok(locs) if !locs.is_empty() => serde_json::to_value(locs)?,
                Ok(_) => serde_json::Value::Null,
                Err(e) => {
                    tracing::warn!("goto-implementation error: {e}");
                    serde_json::Value::Null
                }
            }
        } else {
            serde_json::Value::Null
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_inlay_hint(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, InlayHintParams) =
            req.extract(InlayHintRequest::METHOD)?;
        let uri = &params.text_document.uri;
        let range = params.range;

        let result = if let Some(doc) = self.documents.get(uri) {
            match inlay_hints(&doc.parsed, Some(range)) {
                Ok(hints) if !hints.is_empty() => serde_json::to_value(hints)?,
                Ok(_) => serde_json::Value::Array(vec![]),
                Err(e) => {
                    tracing::warn!("inlay hints error: {e}");
                    serde_json::Value::Array(vec![])
                }
            }
        } else {
            serde_json::Value::Array(vec![])
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_prepare_rename(&self, req: Request) -> Result<()> {
        let (id, params): (_, lsp_types::TextDocumentPositionParams) =
            req.extract(PrepareRenameRequest::METHOD)?;
        let result = match file_path(&params.text_document.uri) {
            Some(path) => self.clang_index.prepare_rename_at(&path, params.position)?,
            None => None,
        };
        self.connection
            .sender
            .send(Message::Response(Response::new_ok(id, result)))?;
        Ok(())
    }

    fn rename_candidates(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.workspace_root.iter().flat_map(|root| {
            walkdir::WalkDir::new(root)
                .into_iter()
                .filter_entry(|entry| {
                    let name = entry.file_name().to_string_lossy();
                    entry.depth() == 0
                        || !entry.file_type().is_dir()
                        || !(name.starts_with('.')
                            || matches!(
                                name.as_ref(),
                                "build" | "DerivedData" | "node_modules" | "target"
                            ))
                })
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    let path = entry.path();
                    let ext = path.extension()?.to_str()?;
                    (entry.file_type().is_file()
                        && matches!(ext, "m" | "mm" | "h" | "c" | "cc" | "cpp" | "hpp"))
                    .then(|| entry.into_path())
                })
        })
    }

    fn on_rename(&self, req: Request) -> Result<()> {
        let (id, params): (RequestId, RenameParams) = req.extract(Rename::METHOD)?;
        let uri = &params.text_document_position.text_document.uri;
        let result = match file_path(uri) {
            Some(path) => self.clang_index.rename_in_project(
                &path,
                params.text_document_position.position,
                &params.new_name,
                self.rename_candidates(),
                |p| self.flags_for(p),
                &self.buffers(),
            ),
            None => Ok(None),
        };
        let response = match result {
            Ok(edit) => Response::new_ok(id, edit),
            Err(error) => Response::new_err(
                id,
                lsp_server::ErrorCode::RequestFailed as i32,
                error.to_string(),
            ),
        };
        self.connection.sender.send(Message::Response(response))?;
        Ok(())
    }

    fn on_code_action(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, CodeActionParams) =
            req.extract(CodeActionRequest::METHOD)?;
        let uri = &params.text_document.uri;
        let range = params.range;

        let mut all_actions: Vec<CodeAction> = Vec::new();

        // 1. libclang-based actions (protocol stubs, etc.)
        if let Some(path) = file_path(uri) {
            match self.clang_index.code_actions_at(&path, range, uri) {
                Ok(actions) => all_actions.extend(actions),
                Err(e) => tracing::warn!("code action (semantic) error: {e}"),
            }
        }

        // 2. Tree-sitter–based actions (interface stub, NS_ASSUME_NONNULL).
        if let Some(doc) = self.documents.get(uri) {
            let ext = uri.as_str()
                .rsplit('.')
                .next()
                .unwrap_or("");
            let ctx = CodeActionContext {
                uri,
                source: &doc.parsed.source,
                extension: ext,
            };
            match syntax_code_actions(&ctx) {
                Ok(actions) => all_actions.extend(actions),
                Err(e) => tracing::warn!("code action (syntax) error: {e}"),
            }
        }

        let result = if all_actions.is_empty() {
            serde_json::Value::Array(vec![])
        } else {
            serde_json::to_value(all_actions)?
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }
    fn on_workspace_symbol(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, WorkspaceSymbolParams) =
            req.extract(WorkspaceSymbolRequest::METHOD)?;
        let query = &params.query;

        let records = match self.store.search_symbols(query) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("workspace/symbol error: {e}");
                vec![]
            }
        };

        #[allow(deprecated)]
        let symbols: Vec<SymbolInformation> = records
            .into_iter()
            .filter_map(|rec| {
                let uri = file_uri(Path::new(&rec.file_path))?;
                let range = lsp_types::Range {
                    start: lsp_types::Position { line: rec.line, character: rec.col },
                    end:   lsp_types::Position { line: rec.line, character: rec.col },
                };
                let kind = kind_str_to_symbol_kind(&rec.kind);
                Some(SymbolInformation {
                    name: rec.name,
                    kind,
                    tags: None,
                    deprecated: None,
                    location: Location { uri, range },
                    container_name: None,
                })
            })
            .collect();

        let result = serde_json::to_value(symbols)?;
        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }


    // -----------------------------------------------------------------------
    // Phase 5: Formatting, Folding, Call Hierarchy, Type Hierarchy
    // -----------------------------------------------------------------------

    fn on_formatting(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, DocumentFormattingParams) =
            req.extract(Formatting::METHOD)?;
        let uri = &params.text_document.uri;
        tracing::info!("on_formatting: uri={:?}", uri.as_str());

        let result = if let (Some(path), Some(doc)) = (file_path(uri), self.documents.get(uri)) {
            match objc_semantic::formatting::format_document(&path, &doc.parsed.source) {
                Ok(edits) if !edits.is_empty() => {
                    tracing::info!("on_formatting: returning {} edit(s)", edits.len());
                    serde_json::to_value(edits)?
                }
                Ok(_) => {
                    tracing::info!("on_formatting: no changes needed");
                    serde_json::Value::Null
                }
                Err(e) => {
                    tracing::warn!("formatting error: {e}");
                    serde_json::Value::Null
                }
            }
        } else {
            tracing::warn!("on_formatting: document not found for {:?}", uri.as_str());
            serde_json::Value::Null
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_folding_range(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, FoldingRangeParams) =
            req.extract(FoldingRangeRequest::METHOD)?;
        let uri = &params.text_document.uri;

        let result = if let Some(doc) = self.documents.get(uri) {
            match folding_ranges(&doc.parsed) {
                Ok(ranges) if !ranges.is_empty() => serde_json::to_value(ranges)?,
                Ok(_) => serde_json::Value::Array(vec![]),
                Err(e) => {
                    tracing::warn!("folding range error: {e}");
                    serde_json::Value::Array(vec![])
                }
            }
        } else {
            serde_json::Value::Array(vec![])
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_call_hierarchy_prepare(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, CallHierarchyPrepareParams) =
            req.extract(CallHierarchyPrepare::METHOD)?;
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;

        let result = if let Some(path) = file_path(uri) {
            match self.clang_index.call_hierarchy_prepare(&path, pos) {
                Ok(Some(item)) => serde_json::to_value(vec![item])?,
                Ok(None) => serde_json::Value::Null,
                Err(e) => {
                    tracing::warn!("callHierarchy/prepare error: {e}");
                    serde_json::Value::Null
                }
            }
        } else {
            serde_json::Value::Null
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_call_hierarchy_incoming(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, CallHierarchyIncomingCallsParams) =
            req.extract(CallHierarchyIncomingCalls::METHOD)?;
        let item = &params.item;

        let result = match self.clang_index.call_hierarchy_incoming(&item) {
            Ok(calls) if !calls.is_empty() => serde_json::to_value(calls)?,
            Ok(_) => serde_json::Value::Array(vec![]),
            Err(e) => {
                tracing::warn!("callHierarchy/incomingCalls error: {e}");
                serde_json::Value::Array(vec![])
            }
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_call_hierarchy_outgoing(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, CallHierarchyOutgoingCallsParams) =
            req.extract(CallHierarchyOutgoingCalls::METHOD)?;
        let item = &params.item;

        let result = match self.clang_index.call_hierarchy_outgoing(&item) {
            Ok(calls) if !calls.is_empty() => serde_json::to_value(calls)?,
            Ok(_) => serde_json::Value::Array(vec![]),
            Err(e) => {
                tracing::warn!("callHierarchy/outgoingCalls error: {e}");
                serde_json::Value::Array(vec![])
            }
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_type_hierarchy_prepare(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, TypeHierarchyPrepareParams) =
            req.extract(TypeHierarchyPrepare::METHOD)?;
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;

        let result = if let Some(path) = file_path(uri) {
            match self.clang_index.type_hierarchy_prepare(&path, pos) {
                Ok(Some(item)) => serde_json::to_value(vec![item])?,
                Ok(None) => serde_json::Value::Null,
                Err(e) => {
                    tracing::warn!("typeHierarchy/prepare error: {e}");
                    serde_json::Value::Null
                }
            }
        } else {
            serde_json::Value::Null
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_type_hierarchy_supertypes(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, TypeHierarchySupertypesParams) =
            req.extract(TypeHierarchySupertypes::METHOD)?;
        let item = &params.item;

        let result = match self.clang_index.type_hierarchy_supertypes(&item) {
            Ok(types) if !types.is_empty() => serde_json::to_value(types)?,
            Ok(_) => serde_json::Value::Array(vec![]),
            Err(e) => {
                tracing::warn!("typeHierarchy/supertypes error: {e}");
                serde_json::Value::Array(vec![])
            }
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }

    fn on_type_hierarchy_subtypes(&mut self, req: Request) -> Result<()> {
        let (id, params): (RequestId, TypeHierarchySubtypesParams) =
            req.extract(TypeHierarchySubtypes::METHOD)?;
        let item = &params.item;

        let result = match self.clang_index.type_hierarchy_subtypes(&item) {
            Ok(types) if !types.is_empty() => serde_json::to_value(types)?,
            Ok(_) => serde_json::Value::Array(vec![]),
            Err(e) => {
                tracing::warn!("typeHierarchy/subtypes error: {e}");
                serde_json::Value::Array(vec![])
            }
        };

        let resp = Response::new_ok(id, result);
        self.connection.sender.send(Message::Response(resp))?;
        Ok(())
    }
    // -----------------------------------------------------------------------
    // Diagnostics
    // -----------------------------------------------------------------------

    fn refresh_document_and_dependents(&mut self, uri: &Uri) -> Result<()> {
        let affected = file_path(uri)
            .map(|p| self.clang_index.dependents(&p))
            .unwrap_or_default();
        let mut uris: Vec<_> = self
            .documents
            .iter()
            .filter(|(other, doc)| {
                *other != uri && doc.path.as_ref().is_some_and(|p| affected.contains(p))
            })
            .map(|(uri, _)| uri.clone())
            .collect();
        if self.documents.contains_key(uri) {
            uris.insert(0, uri.clone());
        }
        for uri in uris {
            let doc = &self.documents[&uri];
            let mut diagnostics = Vec::new();
            if let Some(path) = &doc.path {
                let flags = self.flags_for(path);
                match self
                    .clang_index
                    .update_file(path, &flags, &self.buffers())
                    .and_then(|_| self.clang_index.diagnostics_for(path))
                {
                    Ok(found) => diagnostics = found,
                    Err(error) => tracing::warn!("{}: {error:#}", path.display()),
                }
                if self.enable_nullability_checks {
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or_default();
                    diagnostics.extend(nullability_diagnostics(&doc.parsed.source, ext));
                }
            }
            self.send_diagnostics(&uri, diagnostics.clone(), Some(doc.version))?;
            let doc = self.documents.get_mut(&uri).unwrap();
            doc.diagnostics = diagnostics;
            doc.analysis_ticket = None;
        }
        Ok(())
    }

    fn analyzer_report(&self, report: Report) -> Result<()> {
        if report.ticket.strong_count() > 0 {
            if let Some(doc) = self.documents.get(&report.uri) {
                let mut diagnostics = doc.diagnostics.clone();
                diagnostics.extend(report.diagnostics);
                self.send_diagnostics(&report.uri, diagnostics, Some(doc.version))?;
            }
        }
        Ok(())
    }

    fn send_diagnostics(
        &self,
        uri: &Uri,
        diagnostics: Vec<Diagnostic>,
        version: Option<i32>,
    ) -> Result<()> {
        let params = PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics,
            version,
        };
        let notif = Notification::new(PublishDiagnostics::METHOD.to_owned(), params);
        self.connection.sender.send(Message::Notification(notif))?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn kind_str_to_symbol_kind(kind: &str) -> SymbolKind {
    match kind {
        "class"    => SymbolKind::CLASS,
        "method"   => SymbolKind::METHOD,
        "property" => SymbolKind::PROPERTY,
        "protocol" => SymbolKind::INTERFACE,
        "category" => SymbolKind::MODULE,
        _          => SymbolKind::VARIABLE,
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn run(connection: Connection) -> Result<()> {
    // Perform the initialize handshake.
    let init_params: InitializeParams = {
        let (id, params) = connection.initialize_start()?;
        let result = InitializeResult {
            capabilities: server_capabilities(),
            server_info: Some(ServerInfo {
                name: "objc-lsp".to_owned(),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            }),
        };
        connection.initialize_finish(id, serde_json::to_value(result)?)?;
        serde_json::from_value(params)?
    };

    // Derive workspace root from the first workspace folder or root_uri.
    #[allow(deprecated)]
    let workspace_root: Option<PathBuf> = init_params
        .workspace_folders
        .as_deref()
        .and_then(|f| f.first())
        .and_then(|wf| file_path(&wf.uri))
        .or_else(|| init_params.root_uri.as_ref().and_then(file_path));

    tracing::info!(
        client = init_params
            .client_info
            .as_ref()
            .map(|c| c.name.as_str())
            .unwrap_or("unknown"),
        workspace_root = ?workspace_root,
        "initialized"
    );

    // Parse initializationOptions forwarded by the VS Code extension.
    let opts: InitOptions = init_params
        .initialization_options
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    tracing::info!(
        nullability = opts.enable_nullability_checks,
        static_analyzer = opts.enable_static_analyzer,
        extra_flags = ?opts.extra_compiler_flags,
        "initializationOptions applied"
    );

    let mut server = Server::new(connection, workspace_root, opts)?;

    let reports = server.analyzer.as_ref()
        .map(|analyzer| analyzer.reports.clone())
        .unwrap_or_else(crossbeam_channel::never);
    loop {
        let message = crossbeam_channel::select! {
            recv(server.connection.receiver) -> message => message?,
            recv(reports) -> report => {
                server.analyzer_report(report?)?;
                continue;
            }
        };
        match message {
            Message::Request(req) => {
                if server.connection.handle_shutdown(&req)? {
                    break;
                }
                if let Err(e) = server.handle_request(req) {
                    tracing::error!("request error: {e}");
                }
            }
            Message::Notification(notif) => {
                if let Err(e) = server.handle_notification(notif) {
                    tracing::error!("notification error: {e}");
                }
            }
            Message::Response(_) => {}
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn session(root: &Path) -> (Server, Connection, Uri) {
        let (connection, client) = Connection::memory();
        let root = root.canonicalize().unwrap();
        let uri = file_uri(&root.join("Document.m")).unwrap();
        let server = Server::new(connection, Some(root), InitOptions::default()).unwrap();
        (server, client, uri)
    }

    fn published(client: &Connection) -> PublishDiagnosticsParams {
        let Message::Notification(note) =
            client.receiver.try_recv().expect("published diagnostics")
        else {
            panic!("expected a notification");
        };
        assert_eq!(note.method, PublishDiagnostics::METHOD);
        serde_json::from_value(note.params).unwrap()
    }

    #[test]
    fn stale_changes_cannot_replace_the_live_buffer_and_save_text_keeps_its_version() {
        let dir = tempfile::tempdir().unwrap();
        let (mut server, client, uri) = session(dir.path());
        server
            .set_document(uri.clone(), 5, "int f(void) { return unknown; }".into())
            .unwrap();
        assert!(published(&client)
            .diagnostics
            .iter()
            .any(|d| d.message.contains("unknown")));
        for version in [4, 5] {
            server.on_did_change(Notification::new(DidChangeTextDocument::METHOD.into(), json!({
                "textDocument":{"uri":uri,"version":version}, "contentChanges":[{"text":"int earlier;"}]
            }))).unwrap();
        }
        assert!(client.receiver.try_recv().is_err());
        assert_eq!(server.documents[&uri].version, 5);
        assert!(server.documents[&uri].parsed.source.contains("unknown"));

        server
            .on_did_save(Notification::new(
                DidSaveTextDocument::METHOD.into(),
                json!({"textDocument":{"uri":uri},"text":"int saved;"}),
            ))
            .unwrap();
        let saved = published(&client);
        assert_eq!(saved.version, Some(5));
        assert_eq!(server.documents[&uri].parsed.source, "int saved;");
        assert!(saved.diagnostics.is_empty());
    }

    #[test]
    fn reopening_the_same_version_invalidates_an_earlier_analyzer_job() {
        let dir = tempfile::tempdir().unwrap();
        let (mut server, client, uri) = session(dir.path());
        let (jobs, queue) = crossbeam_channel::unbounded();
        server.analyzer = Some(Analyzer {
            jobs,
            reports: crossbeam_channel::never(),
        });
        let save = || {
            Notification::new(
                DidSaveTextDocument::METHOD.into(),
                json!({"textDocument":{"uri":uri}}),
            )
        };
        let report = |job: Job, message: &str| Report {
            uri: job.uri,
            ticket: job.ticket,
            diagnostics: vec![Diagnostic::new_simple(Default::default(), message.into())],
        };
        server
            .set_document(uri.clone(), 1, "int first;".into())
            .unwrap();
        published(&client);
        server.on_did_save(save()).unwrap();
        published(&client);
        let older = queue.try_recv().unwrap();
        server
            .on_did_close(Notification::new(
                DidCloseTextDocument::METHOD.into(),
                json!({"textDocument":{"uri":uri}}),
            ))
            .unwrap();
        assert!(published(&client).diagnostics.is_empty());

        server
            .set_document(uri.clone(), 1, "int f(void) { return missing; }".into())
            .unwrap();
        let reopened = published(&client);
        assert!(reopened
            .diagnostics
            .iter()
            .any(|d| d.message.contains("missing")));
        server.on_did_save(save()).unwrap();
        published(&client);
        server
            .analyzer_report(report(older, "old analysis"))
            .unwrap();
        assert!(client.receiver.try_recv().is_err());
        server
            .analyzer_report(report(queue.try_recv().unwrap(), "new analysis"))
            .unwrap();
        let merged = published(&client);
        assert_eq!(merged.version, Some(1));
        assert_eq!(
            &merged.diagnostics[..reopened.diagnostics.len()],
            reopened.diagnostics
        );
        assert_eq!(merged.diagnostics.last().unwrap().message, "new analysis");
    }
}
