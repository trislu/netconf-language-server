//! Server state + the `LanguageServer` implementation (thin dispatch).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

use moka::future::Cache;
use ropey::Rope;
use tokio::sync::{Mutex, OnceCell, RwLock};

use tower_lsp_server::{
    Client, LanguageServer,
    jsonrpc::{self, Error},
    ls_types::{
        CompletionParams, CompletionResponse, ConfigurationItem, Diagnostic, DiagnosticOptions,
        DiagnosticServerCapabilities, DiagnosticSeverity, DidChangeConfigurationParams,
        DidChangeTextDocumentParams, DidChangeWatchedFilesParams, DidCloseTextDocumentParams,
        DidOpenTextDocumentParams, DocumentDiagnosticParams, DocumentDiagnosticReportResult,
        DocumentFormattingParams, ExecuteCommandOptions, ExecuteCommandParams, FoldingRange,
        FoldingRangeParams, FoldingRangeProviderCapability, GotoDefinitionParams,
        GotoDefinitionResponse, Hover, HoverContents, HoverParams, HoverProviderCapability,
        InitializeParams, InitializeResult, InitializedParams, LSPAny, Location, LocationLink,
        MarkupContent, MarkupKind, NumberOrString, OneOf, Position, PrepareRenameResponse, Range,
        ReferenceParams, RenameParams, SemanticTokensParams, SemanticTokensResult,
        ServerCapabilities, ServerInfo, TextDocumentPositionParams, TextDocumentSyncCapability,
        TextDocumentSyncKind, TextEdit, Uri, WorkspaceEdit,
    },
};
use yrepo::{CatalogIndex, Library, ReferenceIndex, Statement, StatementKind, SummaryIndex};

use crate::{
    client::{self, Diagnostics, Window, Workspace},
    completion,
    config::Config,
    convert, diagnostic,
    document::Document,
    fold, format, goto, hover, info, inst, references, schema_idx, semantic_token, vendor_ext,
    warning, workspace,
};

#[derive(Clone)]
struct Snapshot {
    generation: u64,
    lib: Option<std::sync::Arc<Library>>,
    diags: Vec<yrepo::Diagnostic>,
}

/// Arguments of the `netconf/insertTemplate` command.
#[derive(serde::Deserialize)]
struct InsertTemplateArgs {
    uri: String,
    kind: String,
    position: Position,
}

pub(crate) struct Server {
    root_uri: OnceLock<Uri>,
    /// Open-closure yrepo repository: open buffers (full parse) plus the
    /// on-disk modules they can see (text-light parse) — see
    /// `docs/serving-large-trees.md`. Kept small by [`Server::sync_open_closure`].
    repo: RwLock<yrepo::Repository>,
    /// Lazily grown header catalog: entries are added only when an open
    /// closure needs a name (see [`Server::sync_open_closure`]). Empty until a
    /// workspace root exists, and never a whole-tree scan at startup.
    catalog: RwLock<Option<CatalogIndex>>,
    /// Parse-free basename index of the on-disk workspace (`NameIndex`), built
    /// once by `ensure_startup_index` — the only startup indexing work.
    names: RwLock<Option<Arc<crate::closure::NameIndex>>>,
    /// Names an open closure could not resolve from filenames (bounded
    /// fallback ran out); logged and kept for diagnostics/logging only.
    missed: RwLock<HashSet<String>>,
    /// Whole-tree reference index (`ReferenceIndex`), built lazily by
    /// `ensure_refidx` on the first whole-tree references request. Records
    /// definition/reference occurrences from every on-disk `.yang` file so a
    /// library symbol's usages in importing modules can be found without
    /// materializing those modules into the open-closure repository.
    refidx: RwLock<Option<Arc<ReferenceIndex>>>,
    /// Tier-1 parse-level module-summary index (`SummaryIndex`), built lazily
    /// by [`Server::ensure_summary_index`] the first time an instance document
    /// needs schema facts (classification, root completion) while no compiled
    /// library exists. Same lifecycle as `refidx`: rebuilt lazily after
    /// [`Server::invalidate_refidx`].
    summary: RwLock<Option<Arc<SummaryIndex>>>,
    /// Workspace-wide identity graph for `identityref` value completion, built
    /// lazily from [`Server::ensure_summary_index`] and invalidated with it.
    id_graph: RwLock<Option<Arc<crate::idgraph::IdentityGraph>>>,
    /// Tier-2 modules per open instance document: the module names whose
    /// closures [`Server::ensure_instance_modules`] materialized for an XML/JSON
    /// doc. [`Server::sync_open_closure`] seeds from these names, so the
    /// compiled snapshot can serve that document without a whole-tree compile.
    /// A document normally references several modules (a NETCONF envelope plus
    /// every data module it configures), so this is a set per doc; the
    /// document's entry is dropped again on `did_close`.
    instance_modules: RwLock<HashMap<String, BTreeSet<String>>>,
    /// Urls of the currently open YANG buffers (the roots of the closure).
    open_yang: RwLock<HashSet<String>>,
    docs: Cache<String, std::sync::Arc<Document>>,
    /// Live server configuration. A tokio `RwLock` (not a `OnceLock`) on
    /// purpose: the client pushes updates via `didChangeConfiguration`, so the
    /// stored value must be **replaceable** after the startup fetch — and it
    /// is read from async handlers, so it must not be a std blocking lock.
    config: RwLock<Config>,
    /// Validated `netconf.vendorExtensions` declarations (D32–D34), rebuilt
    /// whenever the configuration changes. Empty until a client sends one.
    vendor_ext: RwLock<vendor_ext::Registry>,
    /// Script URIs that carry published compile diagnostics, so a later
    /// configuration change can clear the ones that no longer apply.
    script_diag: tokio::sync::Mutex<Vec<Uri>>,
    /// Whether the client advertised dynamic `didChangeWatchedFiles`
    /// registration (VS Code does; a bare test client may not).
    watch_scripts: std::sync::atomic::AtomicBool,
    generation: AtomicU64,
    snap: RwLock<Option<Snapshot>>,
    scan: OnceCell<()>,
    /// Build guard for the whole-tree reference index (see [`Server::ensure_refidx`]).
    refidx_build: Mutex<()>,
    /// Build guard for the Tier-1 summary index (see
    /// [`Server::ensure_summary_index`]).
    summary_build: Mutex<()>,
}

impl Server {
    pub fn new(c: Client) -> Self {
        client::init(c);
        Self {
            root_uri: OnceLock::new(),
            repo: RwLock::new(yrepo::Repository::new()),
            catalog: RwLock::new(None),
            names: RwLock::new(None),
            missed: RwLock::new(HashSet::new()),
            refidx: RwLock::new(None),
            summary: RwLock::new(None),
            id_graph: RwLock::new(None),
            instance_modules: RwLock::new(HashMap::new()),
            open_yang: RwLock::new(HashSet::new()),
            docs: Cache::new(u32::MAX as u64), // unbounded; the client controls open buffers
            config: RwLock::new(Config::default()),
            vendor_ext: RwLock::new(vendor_ext::Registry::default()),
            script_diag: tokio::sync::Mutex::new(Vec::new()),
            watch_scripts: std::sync::atomic::AtomicBool::new(false),
            generation: AtomicU64::new(0),
            snap: RwLock::new(None),
            scan: OnceCell::new(),
            refidx_build: Mutex::new(()),
            summary_build: Mutex::new(()),
        }
    }

    fn bump(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    async fn config(&self) -> Config {
        self.config.read().await.clone()
    }

    /// Store a fresh configuration (startup fetch or live `didChangeConfiguration`).
    ///
    /// Vendor-extension declarations are validated here. Their problems have no
    /// document to attach to, so they are reported once as a `window/showMessage`
    /// warning (D32/§4.3).
    async fn set_config(&self, config: Config) {
        let root = self
            .root_uri
            .get()
            .and_then(|uri| workspace::url_to_path(&uri.to_string()));
        let (registry, problems) =
            vendor_ext::Registry::from_settings(&config.vendor_extensions, root.as_deref());
        self.publish_script_diagnostics(&registry).await;
        *self.vendor_ext.write().await = registry;
        *self.config.write().await = config;
        if !problems.is_empty() {
            let mut text = String::from("netconf.vendorExtensions:");
            for problem in &problems {
                text.push_str("\n- ");
                text.push_str(problem);
            }
            Window::show(warning!(text)).await;
        }
    }

    /// Publish the script compile problems on each script's own URI (a `.tl`
    /// document is not a YANG document, so the pull path never asks for it),
    /// and clear the diagnostics of scripts that no longer fail or are gone.
    async fn publish_script_diagnostics(&self, registry: &vendor_ext::Registry) {
        let current: Vec<(Uri, Vec<Diagnostic>)> = registry
            .script_problems
            .iter()
            .filter_map(|(path, problems)| {
                let url = workspace::path_to_url(path)?;
                let uri: Uri = url.parse().ok()?;
                let diagnostics = problems
                    .iter()
                    .map(|problem| Diagnostic {
                        range: Range {
                            start: Position {
                                line: problem.line.unwrap_or(1).saturating_sub(1),
                                character: 0,
                            },
                            end: Position {
                                line: problem.line.unwrap_or(1).saturating_sub(1),
                                character: 0,
                            },
                        },
                        severity: Some(DiagnosticSeverity::ERROR),
                        source: Some("teal".to_string()),
                        message: problem.message.clone(),
                        ..Default::default()
                    })
                    .collect();
                Some((uri, diagnostics))
            })
            .collect();
        let mut published = self.script_diag.lock().await;
        for stale in published
            .iter()
            .filter(|old| !current.iter().any(|(uri, _)| uri == *old))
        {
            client::publish_diagnostics(stale.clone(), Vec::new()).await;
        }
        for (uri, diagnostics) in &current {
            client::publish_diagnostics(uri.clone(), diagnostics.clone()).await;
        }
        *published = current.into_iter().map(|(uri, _)| uri).collect();
    }

    async fn open_doc(&self, uri: &str) -> jsonrpc::Result<std::sync::Arc<Document>> {
        self.docs.get(uri).await.ok_or_else(Error::internal_error)
    }

    /// Rope for a document: the open buffer if present, otherwise the file on
    /// disk (used to map byte ranges of cross-file targets).
    async fn rope_for(&self, url: &str) -> Option<Rope> {
        if let Some(doc) = self.docs.get(url).await {
            return Some(doc.rope.clone());
        }
        let path = workspace::url_to_path(url)?;
        let text = std::fs::read_to_string(path).ok()?;
        Some(Rope::from_str(&text))
    }

    /// Store an open buffer's text (both YANG and instance documents live in
    /// the doc cache; only YANG is ever fed to the `yrepo` repository).
    async fn put_doc(&self, uri: &str, text: &str, version: i32) {
        self.docs
            .insert(
                uri.to_owned(),
                std::sync::Arc::new(Document::new(text, version)),
            )
            .await;
    }

    /// Feed a YANG open buffer into the repository (full parse) and pull in
    /// the on-disk modules it depends on, then invalidate the snapshot.
    async fn upsert_yang(&self, uri: &str, text: &str) {
        self.open_yang.write().await.insert(uri.to_owned());
        {
            let mut repo = self.repo.write().await;
            // Open buffers always keep full views (text-light OFF).
            repo.set_text_light(false);
            repo.upsert(uri, text);
        }
        self.bump();
        self.sync_open_closure().await;
    }

    /// Drop a closed YANG buffer from the repository; the on-disk document is
    /// re-materialized (text-light) by `sync_open_closure` when another open
    /// buffer still needs it.
    async fn revert_yang(&self, uri: &str) {
        self.open_yang.write().await.remove(uri);
        self.repo.write().await.remove(uri);
        self.bump();
        self.sync_open_closure().await;
    }

    /// Classify an open XML/JSON buffer against the compiled YANG library as a
    /// NETCONF instance document (M0 content-sniffing). Parsed on demand; a
    /// real parse cache lands with M1 when features consume the instance tree.
    ///
    /// With no compiled library (no YANG open) the parse-level summary index
    /// (Tier 1) supplies the module summaries, so a valid NETCONF document is
    /// still recognized instead of reported `NotNetconf`. The summary index is
    /// preferred even when a library exists: it knows every module on disk,
    /// while the compiled library may only cover the open closure.
    async fn classify(&self, uri: &str) -> Option<inst::DocKind> {
        let text = self.rope_for(uri).await?.to_string();
        self.ensure_startup_index().await;
        let modules = match self.ensure_summary_index().await {
            Some(index) => schema_idx::module_summaries_from_summary(&index),
            // No workspace root to scan: the compiled subset is all there is.
            None => match self.snapshot().await.lib {
                Some(lib) => schema_idx::module_summaries(&lib),
                None => Vec::new(),
            },
        };
        match workspace::doc_lang(uri) {
            workspace::DocLang::Xml => Some(inst::classify_xml(
                &crate::xml::parse_root(&text)?,
                &modules,
            )),
            workspace::DocLang::Json => Some(inst::classify_json(
                &crate::json::parse_root(&text)?,
                &modules,
            )),
            _ => None,
        }
    }

    /// Log the intent of a freshly opened XML/JSON buffer — the observable M0
    /// outcome of content-sniffing (recognized vs dormant).
    async fn recognize(&self, uri: &str) {
        let Some(kind) = self.classify(uri).await else {
            return;
        };
        if kind == inst::DocKind::NotNetconf {
            return;
        }
        Window::log(info!(format!("netconf doc {uri}: {kind:?}"))).await;
    }

    /// The XML instance context for a doc: text rope, parsed element tree, and
    /// the compiled library.
    ///
    /// Every module the document references is seeded into
    /// [`Server::instance_modules`] (Tier 2, unioned across open instance docs)
    /// before the snapshot, whether or not a library already exists, so the
    /// compiled snapshot covers this document. That is more than the root's
    /// namespace: a NETCONF message is a mix of modules (the envelope, each data
    /// root's module, every augmenting module that contributes a node), and only
    /// the document's own root namespace was seeded before — leaving nested
    /// completion/hover/goto blind to the data modules the user actually typed.
    /// A document with no resolvable namespace stays dormant (no unfounded
    /// diagnostics).
    async fn xml_ctx(
        &self,
        uri: &str,
    ) -> Option<(Rope, crate::xml::XmlDoc, std::sync::Arc<Library>)> {
        let rope = self.rope_for(uri).await?;
        let text = rope.to_string();
        let xdoc = crate::xml::parse(&text)?;
        let namespaces = distinct_instance_namespaces(&xdoc);
        let _ = self.ensure_instance_namespaces(uri, &namespaces).await;
        let lib = self.snapshot().await.lib?;
        Some((rope, xdoc, lib))
    }

    /// M1 goto: map the element under the caret to its YANG `defining` node.
    async fn xml_goto_definition(
        &self,
        uri: &str,
        pos: Position,
    ) -> jsonrpc::Result<Option<GotoDefinitionResponse>> {
        let Some((rope, xdoc, lib)) = self.xml_ctx(uri).await else {
            return Ok(None);
        };
        let Some(byte) = convert::position_to_byte(&rope, pos) else {
            return Ok(None);
        };
        let Some(elem) = xdoc.element_at(byte) else {
            return Ok(None);
        };
        let map = crate::inst_map::map_doc(&xdoc, &lib);
        let Some(res) = map.resolved(elem) else {
            return Ok(None);
        };
        let Some(loc) = crate::inst_map::defining_of(&lib, res) else {
            return Ok(None);
        };
        let Some(target_rope) = self.rope_for(&loc.url).await else {
            return Ok(None);
        };
        let Some(target_uri) = loc.url.parse::<Uri>().ok() else {
            return Ok(None);
        };
        let origin_range = xdoc.nodes[elem].name_range.clone();
        let link = LocationLink {
            origin_selection_range: Some(convert::range_to_lsp(&rope, origin_range)),
            target_uri,
            target_range: convert::range_to_lsp(&target_rope, loc.range.clone()),
            target_selection_range: convert::range_to_lsp(&target_rope, loc.range),
        };
        Ok(Some(GotoDefinitionResponse::Link(vec![link])))
    }

    /// M1 hover: schema snippet + kind/type for the element under the caret.
    async fn xml_hover(&self, uri: &str, pos: Position) -> jsonrpc::Result<Option<Hover>> {
        let Some((rope, xdoc, lib)) = self.xml_ctx(uri).await else {
            return Ok(None);
        };
        let Some(byte) = convert::position_to_byte(&rope, pos) else {
            return Ok(None);
        };
        let Some(elem) = xdoc.element_at(byte) else {
            return Ok(None);
        };
        let map = crate::inst_map::map_doc(&xdoc, &lib);
        let Some(res) = map.resolved(elem) else {
            return Ok(None);
        };
        let Some(loc) = crate::inst_map::defining_of(&lib, res) else {
            return Ok(None);
        };
        let Some(target_rope) = self.rope_for(&loc.url).await else {
            return Ok(None);
        };
        let Some(snippet) = target_rope.get_byte_slice(loc.range.clone()) else {
            return Ok(None);
        };
        let Some(rec) = lib.module(&res.module) else {
            return Ok(None);
        };
        let Some(node) = rec.node(res.id) else {
            return Ok(None);
        };
        let mut md = format!(
            "{}\n\n`{}` **`{}`** (module `{}`)",
            crate::hover::code_fence(&snippet.to_string()),
            node.kind().as_str(),
            node.name(),
            res.module
        );
        if let Some(t) = node.type_name() {
            md.push_str(&format!("\n- type: `{t}`"));
        }
        if !node.keys().is_empty() {
            md.push_str(&format!("\n- keys: {}", node.keys().join(", ")));
        }
        if node.is_mandatory() {
            md.push_str("\n- mandatory");
        }
        Ok(Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: md,
            }),
            range: None,
        }))
    }

    /// M1/M5 diagnostics: unknown element / wrong namespace / depth over the
    /// whole doc, plus leaf value validation (D31).
    async fn xml_diagnostics(&self, uri: &str, version: i32) -> DocumentDiagnosticReportResult {
        let Some((rope, xdoc, lib)) = self.xml_ctx(uri).await else {
            return diagnostic::report(version.to_string(), Vec::new());
        };
        let text = rope.to_string();
        let mut diags = crate::inst_map::map_doc(&xdoc, &lib).diags;
        diags.extend(crate::inst_map::value_diags(&xdoc, &text, &lib));
        let items: Vec<Diagnostic> = diags
            .iter()
            .map(|d| Diagnostic {
                range: convert::range_to_lsp(&rope, d.range.clone()),
                severity: Some(DiagnosticSeverity::ERROR),
                code: Some(NumberOrString::String(d.code.to_owned())),
                source: Some("netconf".to_owned()),
                message: d.message.clone(),
                ..Default::default()
            })
            .collect();
        diagnostic::report(version.to_string(), items)
    }

    /// The JSON (RFC 7951) instance context: text rope, parsed member tree,
    /// and the compiled library.
    ///
    /// Every module named by a `module:name` member qualifier is seeded into
    /// [`Server::instance_modules`] before the snapshot, whether or not a
    /// library already exists, so a document that spans several modules (the
    /// common RFC 7951 case) compiles all of them. Seeding only the first
    /// root qualifier left nested completion/hover/goto blind to the other
    /// modules; a member written bare keeps its parent's module, which is
    /// seeded by the enclosing qualifier.
    ///
    /// A second pass seeds the modules named by `identityref` **values**
    /// (`module:name`): unlike an XML value's namespace, such a module appears
    /// nowhere in the document's member qualifiers, so it would otherwise stay
    /// uncompiled and its value check would be skipped.
    async fn json_ctx(
        &self,
        uri: &str,
    ) -> Option<(Rope, crate::json::JsonDoc, std::sync::Arc<Library>)> {
        let rope = self.rope_for(uri).await?;
        let text = rope.to_string();
        let jdoc = crate::json::parse(&text)?;
        let modules = distinct_member_modules(&jdoc);
        let mut lib = self.ensure_instance_modules(uri, &modules).await;
        if let Some(current) = lib.as_ref() {
            let extra = crate::jmap::identityref_value_modules(&jdoc, &text, current);
            if !extra.is_empty()
                && let Some(next) = self.ensure_known_instance_modules(uri, &extra).await
            {
                lib = Some(next);
            }
        }
        let lib = lib?;
        Some((rope, jdoc, lib))
    }

    /// M3 goto: map the JSON member under the caret to its YANG `defining`.
    async fn json_goto_definition(
        &self,
        uri: &str,
        pos: Position,
    ) -> jsonrpc::Result<Option<GotoDefinitionResponse>> {
        let Some((rope, jdoc, lib)) = self.json_ctx(uri).await else {
            return Ok(None);
        };
        let Some(byte) = convert::position_to_byte(&rope, pos) else {
            return Ok(None);
        };
        let Some(member) = jdoc.member_at(byte) else {
            return Ok(None);
        };
        let map = crate::jmap::map(&jdoc, &lib);
        let Some(res) = map.resolved(member) else {
            return Ok(None);
        };
        let Some(loc) = crate::inst_map::defining_of(&lib, res) else {
            return Ok(None);
        };
        let Some(target_rope) = self.rope_for(&loc.url).await else {
            return Ok(None);
        };
        let Some(target_uri) = loc.url.parse::<Uri>().ok() else {
            return Ok(None);
        };
        let origin_range = jdoc.members[member].key_range.clone();
        let link = LocationLink {
            origin_selection_range: Some(convert::range_to_lsp(&rope, origin_range)),
            target_uri,
            target_range: convert::range_to_lsp(&target_rope, loc.range.clone()),
            target_selection_range: convert::range_to_lsp(&target_rope, loc.range),
        };
        Ok(Some(GotoDefinitionResponse::Link(vec![link])))
    }

    /// M3 hover: schema snippet + kind/type for the member under the caret.
    async fn json_hover(&self, uri: &str, pos: Position) -> jsonrpc::Result<Option<Hover>> {
        let Some((rope, jdoc, lib)) = self.json_ctx(uri).await else {
            return Ok(None);
        };
        let Some(byte) = convert::position_to_byte(&rope, pos) else {
            return Ok(None);
        };
        let Some(member) = jdoc.member_at(byte) else {
            return Ok(None);
        };
        let map = crate::jmap::map(&jdoc, &lib);
        let Some(res) = map.resolved(member) else {
            return Ok(None);
        };
        let Some(loc) = crate::inst_map::defining_of(&lib, res) else {
            return Ok(None);
        };
        let Some(target_rope) = self.rope_for(&loc.url).await else {
            return Ok(None);
        };
        let Some(snippet) = target_rope.get_byte_slice(loc.range.clone()) else {
            return Ok(None);
        };
        let Some(rec) = lib.module(&res.module) else {
            return Ok(None);
        };
        let Some(node) = rec.node(res.id) else {
            return Ok(None);
        };
        let mut md = format!(
            "{}\n\n`{}` **`{}`** (module `{}`)",
            crate::hover::code_fence(&snippet.to_string()),
            node.kind().as_str(),
            node.name(),
            res.module
        );
        if let Some(t) = node.type_name() {
            md.push_str(&format!("\n- type: `{t}`"));
        }
        if !node.keys().is_empty() {
            md.push_str(&format!("\n- keys: {}", node.keys().join(", ")));
        }
        Ok(Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: md,
            }),
            range: None,
        }))
    }

    /// M3/M5 diagnostics: unknown member / wrong module / depth over the whole
    /// document, plus leaf value validation (D31).
    async fn json_diagnostics(&self, uri: &str, version: i32) -> DocumentDiagnosticReportResult {
        let Some((rope, jdoc, lib)) = self.json_ctx(uri).await else {
            return diagnostic::report(version.to_string(), Vec::new());
        };
        let text = rope.to_string();
        let mut diags = crate::jmap::map(&jdoc, &lib).diags;
        diags.extend(crate::jmap::value_diags(&jdoc, &text, &lib));
        let items: Vec<Diagnostic> = diags
            .iter()
            .map(|d| Diagnostic {
                range: convert::range_to_lsp(&rope, d.range.clone()),
                severity: Some(DiagnosticSeverity::ERROR),
                code: Some(NumberOrString::String(d.code.to_owned())),
                source: Some("netconf".to_owned()),
                message: d.message.clone(),
                ..Default::default()
            })
            .collect();
        diagnostic::report(version.to_string(), items)
    }

    /// Make sure the **startup index** exists: a directory walk plus a
    /// parse-free basename index (`NameIndex`) and an empty catalog. This is
    /// all `initialize` pays for; header parsing happens later, only for the
    /// names an open closure actually needs. Runs once (OnceCell); every
    /// caller waits for the same build.
    async fn ensure_startup_index(&self) {
        if self.root_uri.get().is_none() {
            return;
        }
        self.scan
            .get_or_init(|| async {
                self.build_startup_index().await;
                self.sync_open_closure().await;
            })
            .await;
    }

    /// Make sure the whole-tree [`ReferenceIndex`] has been built before a
    /// whole-tree references search. Unlike [`Server::ensure_startup_index`] this
    /// runs lazily (not on startup): the index is only needed by
    /// "find all references" on a symbol whose usages live in modules that
    /// merely *import* the open one, and it costs a full statement-walk of the
    /// tree, so the first such request shows a server→client progress bar
    /// covering the build. The index mirrors the *on-disk* workspace, so it is
    /// **rebuilt** whenever disk content may have changed — see
    /// [`Server::invalidate_refidx`], called after a whole-tree rename that
    /// rewrote non-open files. Returns `None` when there is no workspace root.
    async fn ensure_refidx(&self) -> Option<Arc<ReferenceIndex>> {
        if let Some(ix) = self.refidx.read().await.clone() {
            return Some(ix);
        }
        // Rebuildable single-flight guard: a rename can invalidate the index,
        // so this is not a one-shot OnceCell. Handlers run serially
        // (`concurrency_level(1)`), but keep the double-checked lock anyway.
        let _guard = self.refidx_build.lock().await;
        if let Some(ix) = self.refidx.read().await.clone() {
            return Some(ix);
        }
        let root = self.root_uri.get()?;
        let Some(root_path) = workspace::url_to_path(&root.to_string()) else {
            Window::log(warning!("refidx scan skipped: cannot resolve root path")).await;
            return None;
        };
        let files = workspace::walk_yang_files(&root_path);
        let total = files.len();
        let progress = client::Progress::work_done(
            "Searching references",
            format!("Indexing {total} YANG files …"),
        )
        .await;
        let start = Instant::now();
        let scanned = tokio::task::spawn_blocking(move || {
            let mut ix = ReferenceIndex::default();
            let n = ix.scan_many_files_with(&files, |p| {
                workspace::path_to_url(p).map(|u| workspace::canon_url(&u))
            });
            (ix, n)
        })
        .await
        .expect("refidx scan task panicked");
        let (ix, n) = scanned;
        let duration = start.elapsed();
        let occ = ix.len();
        *self.refidx.write().await = Some(Arc::new(ix));
        if let Some(progress) = progress {
            progress
                .report(format!(
                    "Indexed {n}/{total} YANG files ({occ} references)."
                ))
                .await;
            progress.finish().await;
        }
        Window::log(info!(format!(
            "workspace reference index ready in {:.3}s: {n}/{total} yang files, {occ} occurrences",
            duration.as_secs_f64()
        )))
        .await;
        self.refidx.read().await.clone()
    }

    /// Drop the whole-tree [`ReferenceIndex`] because the on-disk workspace
    /// may have changed (a rename/workspace edit rewrote files the cached
    /// index no longer reflects). The next whole-tree references request
    /// rebuilds it lazily from disk. The Tier-1 summary index mirrors the same
    /// on-disk workspace, so it is invalidated alongside.
    async fn invalidate_refidx(&self) {
        *self.refidx.write().await = None;
        *self.summary.write().await = None;
        *self.id_graph.write().await = None;
    }

    /// Make sure the Tier-1 parse-level [`SummaryIndex`] exists: module name,
    /// namespace and top-level data/rpc/notification names for every on-disk
    /// `.yang` file — enough to classify an instance document and serve root
    /// completion with no compiled schema. Single-flight like
    /// [`Server::ensure_refidx`] (rebuildable, so a double-checked guard, not an
    /// `OnceCell`) and off-thread (`spawn_blocking`). Returns `None` when there
    /// is no workspace root.
    async fn ensure_summary_index(&self) -> Option<Arc<SummaryIndex>> {
        if let Some(ix) = self.summary.read().await.clone() {
            return Some(ix);
        }
        let _guard = self.summary_build.lock().await;
        if let Some(ix) = self.summary.read().await.clone() {
            return Some(ix);
        }
        let root = self.root_uri.get()?;
        let Some(root_path) = workspace::url_to_path(&root.to_string()) else {
            Window::log(warning!("summary scan skipped: cannot resolve root path")).await;
            return None;
        };
        let files = workspace::walk_yang_files(&root_path);
        let total = files.len();
        let progress = client::Progress::work_done(
            "Indexing YANG schemas",
            format!("Scanning {total} YANG files …"),
        )
        .await;
        let start = Instant::now();
        let scanned = tokio::task::spawn_blocking(move || {
            let mut ix = SummaryIndex::default();
            let n = ix.scan_many_files_with(&files, |p| {
                workspace::path_to_url(p).map(|u| workspace::canon_url(&u))
            });
            (ix, n)
        })
        .await
        .expect("summary scan task panicked");
        let (ix, n) = scanned;
        let duration = start.elapsed();
        *self.summary.write().await = Some(Arc::new(ix));
        if let Some(progress) = progress {
            progress
                .report(format!("Summarized {n}/{total} YANG files."))
                .await;
            progress.finish().await;
        }
        Window::log(info!(format!(
            "instance schema index ready in {:.3}s: {n} modules",
            duration.as_secs_f64()
        )))
        .await;
        self.summary.read().await.clone()
    }

    /// The workspace-wide identity graph, built lazily from the summary index
    /// and cached until [`Server::invalidate_refidx`] drops it. `None` when
    /// there is no workspace root. Handlers run serially, so the unlocked build
    /// cannot race.
    async fn ensure_id_graph(&self) -> Option<Arc<crate::idgraph::IdentityGraph>> {
        if let Some(graph) = self.id_graph.read().await.clone() {
            return Some(graph);
        }
        let index = self.ensure_summary_index().await?;
        let graph = Arc::new(crate::idgraph::IdentityGraph::build(&index));
        *self.id_graph.write().await = Some(graph.clone());
        Some(graph)
    }

    /// Tier 2: resolve `namespaces` to module names (via the Tier-1 summary
    /// index) and materialize their closures for the instance document `uri` in
    /// one reconcile. The NETCONF base namespace maps to `ietf-netconf` (its own
    /// module namespace is the base namespace, but a document may use the base
    /// namespace without that module being the namespace winner). Namespaces
    /// the workspace does not know are skipped. Returns the compiled library.
    async fn ensure_instance_namespaces(
        &self,
        uri: &str,
        namespaces: &[String],
    ) -> Option<Arc<Library>> {
        let index = self.ensure_summary_index().await?;
        let modules: Vec<String> = namespaces
            .iter()
            .filter_map(|ns| {
                if ns == inst::NETCONF_BASE_NS {
                    Some("ietf-netconf".to_owned())
                } else {
                    index.resolve_namespace(ns).map(|s| s.name.clone())
                }
            })
            .collect();
        self.ensure_instance_modules(uri, &modules).await
    }

    /// Record `modules` as the Tier-2 schemas of instance document `uri` and
    /// reconcile the repository closure **once** so they (and their imports) are
    /// materialized, then return the compiled library. Adding them one at a time
    /// would re-run the closure sync per module.
    async fn ensure_instance_modules(&self, uri: &str, modules: &[String]) -> Option<Arc<Library>> {
        self.ensure_startup_index().await;
        let changed = {
            let mut map = self.instance_modules.write().await;
            // Every module must be noted (the scan sets the map); `|=` keeps
            // that side effect, unlike a short-circuiting `any`.
            let mut changed = false;
            for m in modules {
                changed |= note_instance_module(&mut map, uri, m);
            }
            changed
        };
        if changed {
            self.sync_open_closure().await;
        }
        self.snapshot().await.lib
    }

    /// Seed the named modules that the workspace summary index knows, then
    /// return the compiled library. Used for RFC 7951 `identityref` values,
    /// which name their module directly (`module:name`); the index filter keeps
    /// a bogus value from seeding — and later logging — a module that cannot
    /// exist. Returns `None` when there is no workspace root.
    async fn ensure_known_instance_modules(
        &self,
        uri: &str,
        names: &[String],
    ) -> Option<Arc<Library>> {
        let index = self.ensure_summary_index().await?;
        let known: HashSet<&str> = index.summaries().map(|s| s.name.as_str()).collect();
        let modules: Vec<String> = names
            .iter()
            .filter(|n| known.contains(n.as_str()))
            .cloned()
            .collect();
        self.ensure_instance_modules(uri, &modules).await
    }

    /// Build the parse-free startup index: walk the workspace and map each
    /// basename (minus `@revision-date`) to its files. No header is parsed and
    /// no repository document is ingested — an empty catalog is installed and
    /// grows lazily as open closures need names.
    async fn build_startup_index(&self) {
        let Some(root) = self.root_uri.get() else {
            Window::log(warning!("scan skipped: no workspace root")).await;
            return;
        };
        let Some(root_path) = workspace::url_to_path(&root.to_string()) else {
            Window::log(warning!("scan skipped: cannot resolve root path")).await;
            return;
        };
        let start = Instant::now();
        let files = workspace::walk_yang_files(&root_path);
        let total = files.len();
        let index = crate::closure::NameIndex::build_owned(files);
        let names = index.names_len();
        let indexed = index.file_count();
        *self.names.write().await = Some(Arc::new(index));
        *self.catalog.write().await = Some(CatalogIndex::default());
        Window::log(info!(format!(
            "startup index: {indexed}/{total} yang files, {names} distinct names in {:.3}s (0 headers parsed)",
            start.elapsed().as_secs_f64()
        )))
        .await;
    }

    /// Reconcile the repository with the OPEN CLOSURE: it must contain exactly
    /// the open buffers (full parse — done by their `upsert_yang`) plus every
    /// on-disk module they can reach through the catalog (imports, includes,
    /// and the belongs-to parent of an open submodule), parsed text-light.
    ///
    /// The sync is incremental and cheap when nothing changed: header seeds are
    /// re-read from the (already parsed) open buffers, the catalog closure is
    /// recomputed, documents that left the closure are dropped and missing
    /// ones are read from disk once. It must be called only from the did_open /
    /// did_change / did_close / scan paths — never while a caller holds the
    /// repository read lock.
    async fn sync_open_closure(&self) {
        let names = self.names.read().await.clone();
        let Some(names) = names else {
            return; // no startup index yet (no root, or initialize not run)
        };
        let open: Vec<String> = self.open_yang.read().await.iter().cloned().collect();
        // Resolve the closure first (may parse candidate headers), then
        // reconcile the repository against the resulting need-set.
        let mut catalog = self.catalog.write().await;
        let Some(index) = catalog.as_mut() else {
            return;
        };
        let mut repo = self.repo.write().await;
        let mut seeds: Vec<crate::closure::Seed> = Vec::new();
        for url in &open {
            if let Some(root) = repo.statement(url) {
                seeds.extend(crate::closure::header_seeds(root));
            }
        }
        // Tier-2 instance modules: every module an open instance document
        // references, resolved like an open doc's seeds so their closures stay
        // materialized.
        for modules in self.instance_modules.read().await.values() {
            for module in modules {
                seeds.push((module.clone(), None));
            }
        }
        let url_for =
            |p: &std::path::Path| workspace::path_to_url(p).map(|u| workspace::canon_url(&u));
        let resolve_start = Instant::now();
        let (mut needed, stats) =
            crate::closure::lazy_closure_urls(index, &names, &seeds, &url_for);
        let resolve_ms = resolve_start.elapsed().as_secs_f64() * 1000.0;
        let resolved = stats.names.saturating_sub(stats.missing.len());
        if !stats.missing.is_empty() {
            let mut missed = self.missed.write().await;
            for name in &stats.missing {
                missed.insert(name.clone());
            }
            let total_missed = missed.len();
            drop(missed);
            Window::log(warning!(format!(
                "closure: {} name(s) have no filename candidates (bounded prefix fallback exhausted; {total_missed} total): {}",
                stats.missing.len(),
                stats.missing.join(", ")
            )))
            .await;
        }
        Window::log(info!(format!(
            "closure: {resolved}/{} names resolved, {} candidate headers parsed in {:.1} ms",
            stats.names, stats.parsed, resolve_ms
        )))
        .await;
        for url in &open {
            needed.insert(url.clone());
        }
        let mut changed = false;
        let urls: Vec<String> = repo.urls().into_iter().map(str::to_owned).collect();
        for url in urls {
            if !needed.contains(&url) {
                repo.remove(&url);
                changed = true;
            }
        }
        repo.set_text_light(true);
        for url in &needed {
            if repo.contains(url) {
                continue;
            }
            if let Some(text) = Self::disk_text(url) {
                repo.upsert(url.clone(), text);
                changed = true;
            }
        }
        repo.set_text_light(false);
        if changed {
            self.bump();
        }
    }

    /// Read a canonical url's file text from disk (used for closure members).
    fn disk_text(url: &str) -> Option<String> {
        workspace::url_to_path(url).and_then(|p| std::fs::read_to_string(p).ok())
    }

    /// Compile the repository (cached by generation). Re-compiles only when a
    /// document changed since the last snapshot.
    async fn snapshot(&self) -> Snapshot {
        let generation = self.generation.load(Ordering::Relaxed);
        {
            let snap = self.snap.read().await;
            if let Some(s) = snap.as_ref()
                && s.generation == generation
            {
                return s.clone();
            }
        }
        let outcome = self.repo.read().await.compile();
        let snap = Snapshot {
            generation,
            lib: outcome.library,
            diags: outcome.diagnostics,
        };
        *self.snap.write().await = Some(snap.clone());
        snap
    }

    /// The module (for prefix maps / symbol lookup) a document's root belongs
    /// to: the module's own name, or the `belongs-to` parent for a submodule.
    fn module_scope(root: &Statement) -> Option<String> {
        use StatementKind as K;
        match root.kind {
            K::Submodule => root
                .find_one(K::BelongsTo)
                .and_then(|b| b.arg.as_ref())
                .map(|a| a.name().to_owned()),
            _ => root.arg.as_ref().map(|a| a.name().to_owned()),
        }
    }

    async fn caret_byte(&self, uri: &str, pos: Position) -> jsonrpc::Result<usize> {
        let doc = self.open_doc(uri).await?;
        convert::position_to_byte(&doc.rope, pos).ok_or_else(Error::internal_error)
    }
}

/// Record `module` as a Tier-2 schema of instance document `uri`; returns
/// whether the document's set changed (a repeated resolution of the same
/// namespace must not re-run the closure sync). An empty module name is ignored.
fn note_instance_module(
    map: &mut HashMap<String, BTreeSet<String>>,
    uri: &str,
    module: &str,
) -> bool {
    if module.is_empty() {
        return false;
    }
    map.entry(uri.to_owned())
        .or_default()
        .insert(module.to_owned())
}

/// Drop the Tier-2 modules of a closed instance document; returns whether an
/// entry was present (so the caller knows the closure needs reconciling).
fn forget_instance_module(map: &mut HashMap<String, BTreeSet<String>>, uri: &str) -> bool {
    map.remove(uri).is_some()
}

/// The distinct namespace URIs an XML document references: every element's
/// effective namespace **plus every `xmlns`/`xmlns:p` declaration it writes**.
/// The declarations matter because a value QName (an XML-encoded `identityref`)
/// can name a module no element belongs to, and that module must still be
/// compiled to validate the value. A document writes a handful of namespaces,
/// so this is a cheap bounded scan; the result is sorted so seeding is
/// deterministic (order is immaterial to the closure).
fn distinct_instance_namespaces(doc: &crate::xml::XmlDoc) -> Vec<String> {
    let mut out = BTreeSet::new();
    for n in &doc.nodes {
        if let Some(ns) = &n.ns {
            out.insert(ns.clone());
        }
        out.extend(n.own_ns.iter().map(|d| d.uri.clone()));
    }
    out.into_iter().collect()
}

/// The distinct module qualifiers of a JSON (RFC 7951) document's members — the
/// modules a document references. Bare members carry no qualifier: they inherit
/// their parent object's module, which the enclosing qualified member already
/// contributed. Sorted for deterministic seeding (order is immaterial).
fn distinct_member_modules(doc: &crate::json::JsonDoc) -> Vec<String> {
    let mut out = BTreeSet::new();
    for m in &doc.members {
        if let Some(module) = &m.module {
            out.insert(module.clone());
        }
    }
    out.into_iter().collect()
}

/// True when `source` does not even parse as a YANG module/submodule
/// (parse error or not a YANG document). Used to keep formatting safe.
fn syntax_broken(source: &str) -> bool {
    let mut repo = yrepo::Repository::new();
    repo.upsert("_check.yang", source);
    repo.compile().diagnostics.iter().any(|d| {
        matches!(
            &d.code,
            yrepo::DiagnosticCode::ParseError | yrepo::DiagnosticCode::NotYangDocument
        )
    })
}

/// The byte range of the identifier token containing `byte` in `rope`
/// (rename `prepare` placeholder; identifiers may contain `-`, `_`, `.`).
fn range_for_word(rope: &Rope, byte: usize) -> std::ops::Range<usize> {
    let len = rope.len_bytes();
    if byte >= len {
        return byte..byte;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.';
    let text = rope.to_string();
    let as_bytes = text.as_bytes();
    let mut start = byte;
    let mut end = byte;
    while start > 0 && is_word(as_bytes[start - 1]) {
        start -= 1;
    }
    while end < len && is_word(as_bytes[end]) {
        end += 1;
    }
    start..end
}

fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

impl LanguageServer for Server {
    async fn initialize(&self, params: InitializeParams) -> jsonrpc::Result<InitializeResult> {
        #[allow(deprecated)]
        if let Some(uri) = params.root_uri {
            let _ = self.root_uri.set(uri);
        }
        let dynamic = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.did_change_watched_files.as_ref())
            .and_then(|watched| watched.dynamic_registration)
            .unwrap_or(false);
        self.watch_scripts
            .store(dynamic, std::sync::atomic::Ordering::Relaxed);

        // Run the initial workspace scan + closure sync here, blocking the
        // `initialize` response until it finishes. tower-lsp can never emit a
        // client progress during `initialize` (it drops pre-initialize
        // notifications), so the visible progress bar is shown by the extension
        // while it awaits `client.start()` — which only resolves once this
        // response is out — making the bar cover exactly the scan duration. It
        // also keeps the first diagnostic pull from racing a half-built catalog.
        self.ensure_startup_index().await;

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "netconf-language-server".to_owned(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                semantic_tokens_provider: Some(semantic_token::capability()),
                folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
                document_formatting_provider: Some(OneOf::Left(true)),
                definition_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                rename_provider: Some(OneOf::Left(true)),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                completion_provider: Some(completion::capability()),
                diagnostic_provider: Some(DiagnosticServerCapabilities::Options(
                    DiagnosticOptions::default(),
                )),
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: vec!["netconf/insertTemplate".to_owned()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        Window::log(info!("[netconf-language-server] initialized.")).await;

        // Fetch configuration now that the server is initialized. tower-lsp
        // rejects client *requests* (workspace/configuration etc.) until the
        // initialize response has been sent, so a fetch inside `initialize` was
        // silently failing and config stayed at its default.
        if let Some(uri) = self.root_uri.get() {
            let item = ConfigurationItem {
                scope_uri: Some(uri.clone()),
                section: Some("netconf".to_owned()),
            };
            if let Ok(values) = Workspace::configuration(vec![item]).await
                && let Some(value) = values.into_iter().next()
                && let Ok(config) = serde_json::from_value::<Config>(value)
            {
                Window::log(info!(format!("config: {:?}", config))).await;
                self.set_config(config).await;
            }
        }
        // A declared script changing recompiles the declarations, which also
        // resets the script memo and republishes `.tl` diagnostics. Register
        // the watcher only when the client supports dynamic registration.
        if self
            .watch_scripts
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            client::watch_glob("**/*.tl").await;
        }
    }

    async fn did_change_watched_files(&self, _: DidChangeWatchedFilesParams) {
        if let Some(uri) = self.root_uri.get() {
            let item = ConfigurationItem {
                scope_uri: Some(uri.clone()),
                section: Some("netconf".to_owned()),
            };
            if let Ok(values) = Workspace::configuration(vec![item]).await
                && let Some(value) = values.into_iter().next()
                && let Ok(config) = serde_json::from_value::<Config>(value)
            {
                self.set_config(config).await;
            }
        }
    }

    async fn shutdown(&self) -> jsonrpc::Result<()> {
        Window::log(info!("[netconf-language-server] shutdown")).await;
        Ok(())
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        let Ok(config) = serde_json::from_value::<Config>(params.settings) else {
            Window::log(warning!(
                "didChangeConfiguration: could not parse netconf settings"
            ))
            .await;
            return;
        };
        let semantic_changed = self.config().await.semantic != config.semantic;
        self.set_config(config).await;
        Window::log(info!(format!(
            "config updated: {:?} (semantic {})",
            self.config().await,
            if semantic_changed {
                "changed"
            } else {
                "unchanged"
            }
        )))
        .await;
        // A classification change only shows once open documents re-request
        // semantic tokens: ask the client to refresh them now, otherwise the
        // new `netconf.semantic` roles would not appear until a document is
        // edited or reopened.
        if semantic_changed {
            crate::client::Semantics::refresh();
        }
        // Vendor-extension declarations feed pull diagnostics, so a settings
        // change must re-pull them; the registry itself is already live for
        // goto/hover (it is read per request).
        crate::client::Diagnostics::refresh();
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = workspace::canon_url(&params.text_document.uri.to_string());
        let version = params.text_document.version;
        let text = params.text_document.text;
        Window::log(info!(format!("did_open: {uri}"))).await;
        self.put_doc(&uri, &text, version).await;
        match workspace::doc_lang(&uri) {
            workspace::DocLang::Yang => {
                self.upsert_yang(&uri, &text).await;
                // A newly opened module can satisfy imports of already-open docs.
                Diagnostics::refresh();
            }
            // XML/JSON are never fed to `yrepo`; just observe their intent (M0).
            workspace::DocLang::Xml | workspace::DocLang::Json => self.recognize(&uri).await,
            workspace::DocLang::Other => {}
        }
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = workspace::canon_url(&params.text_document.uri.to_string());
        for change in &params.content_changes {
            if change.range.is_some() {
                Window::log(warning!("unsupported incremental change")).await;
            } else {
                self.put_doc(&uri, &change.text, params.text_document.version)
                    .await;
                if workspace::is_yang(&uri) {
                    self.upsert_yang(&uri, &change.text).await;
                }
            }
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = workspace::canon_url(&params.text_document.uri.to_string());
        Window::log(info!(format!("did_close: {uri}"))).await;
        self.docs.remove(&uri).await;
        if workspace::is_yang(&uri) {
            self.revert_yang(&uri).await;
            // A module going away may break other documents' imports.
            Diagnostics::refresh();
        } else if matches!(
            workspace::doc_lang(&uri),
            workspace::DocLang::Xml | workspace::DocLang::Json
        ) {
            // Drop the instance document's Tier-2 module so its closure can
            // leave the repository (the mapping is per open instance doc).
            let forgotten = {
                let mut map = self.instance_modules.write().await;
                forget_instance_module(&mut map, &uri)
            };
            if forgotten {
                self.sync_open_closure().await;
            }
        }
    }

    /// Insert a NETCONF skeleton at the caret (M2 templates). Invoked by the
    /// client as `workspace/executeCommand` with `{uri, kind, position}`.
    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> jsonrpc::Result<Option<LSPAny>> {
        if params.command != "netconf/insertTemplate" {
            return Ok(None);
        }
        let Some(arg) = params.arguments.first() else {
            return Ok(None);
        };
        let Ok(args) = serde_json::from_value::<InsertTemplateArgs>(arg.clone()) else {
            return Ok(None);
        };
        let Some(new_text) = crate::template::skeleton(&args.kind) else {
            return Ok(None);
        };
        let Ok(uri) = args.uri.parse::<Uri>() else {
            return Ok(None);
        };
        let position = args.position;
        let edit = WorkspaceEdit {
            changes: Some(HashMap::from([(
                uri,
                vec![TextEdit {
                    range: Range {
                        start: position,
                        end: position,
                    },
                    new_text: new_text.to_owned(),
                }],
            )])),
            ..Default::default()
        };
        client::Edits::apply(edit).await;
        Ok(None)
    }

    async fn references(&self, params: ReferenceParams) -> jsonrpc::Result<Option<Vec<Location>>> {
        let tdp = &params.text_document_position;
        let uri = workspace::canon_url(&tdp.text_document.uri.to_string());
        if !workspace::is_yang(&uri) {
            Window::log(warning!(format!("references: not a YANG doc: {uri}"))).await;
            return Ok(None);
        }
        self.ensure_startup_index().await;
        let byte = match self.caret_byte(&uri, tdp.position).await {
            Ok(b) => b,
            Err(_) => {
                Window::log(warning!(format!(
                    "references: failed to get caret byte for URI: {uri}"
                )))
                .await;
                return Ok(None);
            }
        };
        let include_decl = params.context.include_declaration;
        let started = Instant::now();
        let Some(rope) = self.rope_for(&uri).await else {
            Window::log(warning!(format!("references: no rope for URI: {uri}"))).await;
            return Ok(None);
        };
        let (def, mut hits) = {
            let repo = self.repo.read().await;
            let Some(root) = repo.statement(&uri) else {
                Window::log(warning!(format!("references: no statement for URI: {uri}"))).await;
                return Ok(None);
            };
            let Some(scope) = Self::module_scope(root) else {
                Window::log(warning!(format!("references: no scope for URI: {uri}"))).await;
                return Ok(None);
            };
            let caret_word = rope
                .get_byte_slice(range_for_word(&rope, byte))
                .map(|s| s.to_string())
                .unwrap_or_default();
            let snap = self.snapshot().await;
            let Some(lib) = snap.lib.as_ref() else {
                Window::log(warning!(format!("references: no library for URI: {uri}"))).await;
                return Ok(None);
            };
            let Some(def) = references::def_at(&rope, root, byte, &scope, lib) else {
                // Say *where* the caret landed so "no definition found" is
                // diagnosable: e.g. prose inside a `description` that merely
                // contains the word (not a reference) vs a real name the
                // engine does not know how to resolve.
                let ctx = root
                    .narrowest_at(byte)
                    .map(|s| {
                        let spot = if s.keyword.as_ref().is_some_and(|k| k.contains(&byte)) {
                            "keyword"
                        } else if s.arg.as_ref().is_some_and(|a| a.range.contains(&byte)) {
                            "argument"
                        } else {
                            "body"
                        };
                        format!("{:?} ({spot})", s.kind)
                    })
                    .unwrap_or_else(|| "no statement".to_owned());
                Window::log(warning!(format!(
                    "references: no definition found at '{caret_word}' in module '{scope}' (nearest statement {ctx}) for URI: {uri}"
                )))
                .await;
                return Ok(None);
            };
            Window::log(info!(format!(
                "references: caret on '{caret_word}' in module '{scope}' → {{ module: {}, local: {} }} (include_declaration={include_decl}) for URI: {uri}",
                def.module, def.local
            )))
            .await;
            let mut urls: Vec<String> = Vec::new();
            for m in lib.modules() {
                for u in m.source_urls() {
                    let s = u.to_string();
                    if !urls.contains(&s) {
                        urls.push(s);
                    }
                }
            }
            for sm in lib.submodules() {
                let s = sm.url().to_string();
                if !urls.contains(&s) {
                    urls.push(s);
                }
            }
            let docs: Vec<(String, &Statement, String)> = urls
                .iter()
                .filter_map(|u| {
                    let st = repo.statement(u)?;
                    let sc = Self::module_scope(st)?;
                    Some((u.clone(), st, sc))
                })
                .collect();
            Window::log(info!(format!(
                "references: open-closure search over {} docs for URI: {uri}",
                docs.len()
            )))
            .await;
            let closure = references::find_references(&def, &docs, lib, include_decl);
            Window::log(info!(format!(
                "references: open closure found {} hits for URI: {uri}",
                closure.len()
            )))
            .await;
            (def, closure)
        };
        // Whole-tree search: usages in every on-disk module that imports the
        // definition's module. Those modules are never materialized into the
        // open closure, so the closure search above cannot see them; the
        // whole-tree ReferenceIndex answers them from its recorded
        // occurrences. Open buffers are covered by the closure search (live
        // text), so the index only adds on-disk documents.
        if let Some(ix) = self.ensure_refidx().await {
            let open: HashSet<String> = self.open_yang.read().await.iter().cloned().collect();
            let mut added = 0usize;
            for (u, range) in ix.references(&def.module, &def.local, include_decl) {
                let s = u.to_string();
                if open.contains(&s) || hits.iter().any(|(hu, hr)| hu == &s && hr == &range) {
                    continue;
                }
                hits.push((s, range));
                added += 1;
            }
            Window::log(info!(format!(
                "references: whole-tree index ({} docs) added {added} hits for {}:{} for URI: {uri}",
                ix.doc_count(),
                def.module,
                def.local
            )))
            .await;
        }
        if hits.is_empty() {
            Window::log(info!(format!(
                "references: no references found for URI: {uri}"
            )))
            .await;
            return Ok(Some(Vec::new()));
        }
        let mut out = Vec::with_capacity(hits.len());
        for (u, range) in hits {
            let Some(rrope) = self.rope_for(&u).await else {
                continue;
            };
            let Ok(luri) = u.parse::<Uri>() else {
                continue;
            };
            out.push(Location {
                uri: luri,
                range: convert::range_to_lsp(&rrope, range),
            });
        }
        Window::log(info!(format!(
            "references: found {} references for URI: {uri} in {:.1} ms",
            out.len(),
            started.elapsed().as_secs_f64() * 1e3
        )))
        .await;
        Ok(Some(out))
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> jsonrpc::Result<Option<PrepareRenameResponse>> {
        let uri = workspace::canon_url(&params.text_document.uri.to_string());
        if !workspace::is_yang(&uri) {
            return Ok(None);
        }
        let Some(rope) = self.rope_for(&uri).await else {
            return Ok(None);
        };
        let byte = self.caret_byte(&uri, params.position).await?;
        let (def, range) = {
            let repo = self.repo.read().await;
            let Some(root) = repo.statement(&uri) else {
                return Ok(None);
            };
            let Some(scope) = Self::module_scope(root) else {
                return Ok(None);
            };
            let snap = self.snapshot().await;
            let Some(lib) = snap.lib.as_ref() else {
                return Ok(None);
            };
            let Some(def) = references::def_at(&rope, root, byte, &scope, lib) else {
                return Ok(None);
            };
            (def, byte)
        };
        let local = references::local_name_range(&rope, range_for_word(&rope, range));
        Ok(Some(PrepareRenameResponse::RangeWithPlaceholder {
            range: convert::range_to_lsp(&rope, local),
            placeholder: def.local,
        }))
    }

    async fn rename(&self, params: RenameParams) -> jsonrpc::Result<Option<WorkspaceEdit>> {
        let tdp = &params.text_document_position;
        let uri = workspace::canon_url(&tdp.text_document.uri.to_string());
        if !workspace::is_yang(&uri) {
            return Ok(None);
        }
        if !is_valid_identifier(&params.new_name) {
            return Err(jsonrpc::Error::invalid_params(format!(
                "invalid symbol name '{}'",
                params.new_name
            )));
        }
        self.ensure_startup_index().await;
        let byte = self.caret_byte(&uri, tdp.position).await?;
        let Some(rope) = self.rope_for(&uri).await else {
            return Ok(None);
        };
        let (module, local, mut hits) = {
            let repo = self.repo.read().await;
            let Some(root) = repo.statement(&uri) else {
                return Ok(None);
            };
            let Some(scope) = Self::module_scope(root) else {
                return Ok(None);
            };
            let snap = self.snapshot().await;
            let Some(lib) = snap.lib.as_ref() else {
                return Ok(None);
            };
            let Some(def) = references::def_at(&rope, root, byte, &scope, lib) else {
                return Ok(None);
            };
            let mut urls: Vec<String> = Vec::new();
            for m in lib.modules() {
                for u in m.source_urls() {
                    let s = u.to_string();
                    if !urls.contains(&s) {
                        urls.push(s);
                    }
                }
            }
            for sm in lib.submodules() {
                let s = sm.url().to_string();
                if !urls.contains(&s) {
                    urls.push(s);
                }
            }
            let docs: Vec<(String, &Statement, String)> = urls
                .iter()
                .filter_map(|u| {
                    let st = repo.statement(u)?;
                    let sc = Self::module_scope(st)?;
                    Some((u.clone(), st, sc))
                })
                .collect();
            let hits = references::find_references(&def, &docs, lib, true);
            (def.module.clone(), def.local.clone(), hits)
        };
        // Whole-tree rename: also rewrite usages in every on-disk module that
        // imports the definition's module (those are never materialized in the
        // open closure). Open buffers are covered by the closure search above
        // (live text), so the index only adds on-disk documents.
        if let Some(ix) = self.ensure_refidx().await {
            let open: HashSet<String> = self.open_yang.read().await.iter().cloned().collect();
            let mut added = 0usize;
            for (u, range) in ix.references(&module, &local, true) {
                let s = u.to_string();
                if open.contains(&s) || hits.iter().any(|(hu, hr)| hu == &s && hr == &range) {
                    continue;
                }
                hits.push((s, range));
                added += 1;
            }
            Window::log(info!(format!(
                "rename: whole-tree index ({} docs) added {added} sites for {}:{} for URI: {uri}",
                ix.doc_count(),
                module,
                local
            )))
            .await;
        }
        if hits.is_empty() {
            return Ok(None);
        }
        let mut changes: HashMap<String, Vec<TextEdit>> = HashMap::new();
        for (u, full) in hits {
            let Some(rrope) = self.rope_for(&u).await else {
                continue;
            };
            let local = references::local_name_range(&rrope, full);
            changes.entry(u.clone()).or_default().push(TextEdit {
                range: convert::range_to_lsp(&rrope, local),
                new_text: params.new_name.clone(),
            });
        }
        let mut uri_map: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        for (u, edits) in changes {
            if let Ok(lu) = u.parse::<Uri>() {
                uri_map.insert(lu, edits);
            }
        }
        // A successful rename rewrites files on disk (open buffers now carry
        // the new name, and whole-tree sites land in modules the cached
        // ReferenceIndex no longer reflects), so drop the whole-tree index:
        // the next whole-tree references request rebuilds it from the updated
        // disk. The client applies the edit asynchronously, so do NOT rebuild
        // here — just invalidate and let the next request re-read the disk.
        self.invalidate_refidx().await;
        Ok(Some(WorkspaceEdit {
            changes: Some(uri_map),
            ..Default::default()
        }))
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> jsonrpc::Result<Option<SemanticTokensResult>> {
        let uri = workspace::canon_url(&params.text_document.uri.to_string());
        // Highlight stays YANG-only so built-in XML/JSON coloring is untouched.
        if !workspace::is_yang(&uri) {
            return Ok(None);
        }
        let doc = self.open_doc(&uri).await?;
        let config = self.config().await;
        // The snapshot compiles the repo when it is stale; take it before the
        // read lock so a queued writer cannot interleave the two acquisitions.
        let snap = self.snapshot().await;
        let repo = self.repo.read().await;
        let root = repo.statement(&uri);
        let tokens = repo.tokens(&uri).unwrap_or(&[]);
        let data = semantic_token::handle(
            &doc.rope,
            root,
            tokens,
            &config.semantic,
            snap.lib.as_deref(),
        )
        .unwrap_or_default();
        let version = doc.version;
        drop(repo);
        Ok(Some(semantic_token::result(data, version)))
    }

    async fn folding_range(
        &self,
        params: FoldingRangeParams,
    ) -> jsonrpc::Result<Option<Vec<FoldingRange>>> {
        let uri = workspace::canon_url(&params.text_document.uri.to_string());
        // Folding stays YANG-only (built-in XML/JSON providers handle the rest).
        if !workspace::is_yang(&uri) {
            return Ok(None);
        }
        let doc = self.open_doc(&uri).await?;
        let repo = self.repo.read().await;
        let root = repo.statement(&uri);
        let ranges = fold::handle(&doc.rope, root);
        drop(repo);
        Ok(Some(ranges))
    }

    async fn formatting(
        &self,
        params: DocumentFormattingParams,
    ) -> jsonrpc::Result<Option<Vec<TextEdit>>> {
        let uri = workspace::canon_url(&params.text_document.uri.to_string());
        // Formatting stays YANG-only (built-in XML/JSON providers handle the rest).
        if !workspace::is_yang(&uri) {
            return Ok(None);
        }
        let doc = self.open_doc(&uri).await?;

        // Never rewrite syntactically broken YANG: the regenerator could drop
        // or re-shape error-recovered content and the result would then fail
        // to parse (e.g. an error over the whole document).
        let source = doc.rope.to_string();
        if syntax_broken(&source) {
            Window::log(warning!("formatting skipped: document has syntax errors")).await;
            return Ok(None);
        }

        let indent = self.config().await.indent_width();
        let formatted = {
            let repo = self.repo.read().await;
            let root = repo.statement(&uri);
            let comments = repo.comments(&uri).unwrap_or(&[]);
            format::handle(&doc.rope, root, comments, indent)
        };
        let Some(new_text) = formatted else {
            return Ok(None);
        };

        // Guard: applying the reformatted text must keep the document parseable.
        if syntax_broken(&new_text) {
            Window::log(warning!("formatting skipped: result would not parse")).await;
            return Ok(None);
        }

        let full = Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: convert::byte_to_position(&doc.rope, doc.rope.len_bytes()),
        };
        Ok(Some(vec![TextEdit {
            range: full,
            new_text,
        }]))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> jsonrpc::Result<Option<GotoDefinitionResponse>> {
        let uri = workspace::canon_url(
            &params
                .text_document_position_params
                .text_document
                .uri
                .to_string(),
        );
        // Non-YANG docs: XML/JSON instance read features (M1/M3).
        if !workspace::is_yang(&uri) {
            let pos = params.text_document_position_params.position;
            return match workspace::doc_lang(&uri) {
                workspace::DocLang::Xml => self.xml_goto_definition(&uri, pos).await,
                workspace::DocLang::Json => self.json_goto_definition(&uri, pos).await,
                _ => Ok(None),
            };
        }
        let pos = params.text_document_position_params.position;
        let byte = self.caret_byte(&uri, pos).await?;

        let (targets, source_rope) = {
            let repo = self.repo.read().await;
            let Some(root) = repo.statement(&uri) else {
                return Ok(None);
            };
            let Some(scope) = Self::module_scope(root) else {
                return Ok(None);
            };
            let snap = self.snapshot().await;
            let Some(lib) = snap.lib.as_ref() else {
                return Ok(None);
            };
            let doc = self.open_doc(&uri).await?;
            let registry = self.vendor_ext.read().await.clone();
            let source = doc.rope.to_string();
            let docs = vendor_ext::RepoDocs { repo: &repo, lib };
            let declared: Vec<goto::Target> =
                vendor_ext::goto(&registry, &source, root, &scope, lib, byte, &docs)
                    .into_iter()
                    .map(|t| goto::Target {
                        url: t.url,
                        target_range: t.range,
                        origin_range: t.origin,
                    })
                    .collect();
            let targets = if declared.is_empty() {
                goto::resolve(&doc.rope, root, &uri, byte, &scope, lib).unwrap_or_default()
            } else {
                declared
            };
            (targets, doc.rope.clone())
        };

        if targets.is_empty() {
            return Ok(None);
        }
        // Fetch each target file's text (open buffer or disk) once.
        let mut textmap: HashMap<String, Rope> = HashMap::new();
        for t in &targets {
            if !textmap.contains_key(&t.url)
                && let Some(rope) = self.rope_for(&t.url).await
            {
                textmap.insert(t.url.clone(), rope);
            }
        }
        let links: Vec<LocationLink> = goto::to_links(&source_rope, &targets, &textmap);
        if links.is_empty() {
            return Ok(None);
        }
        Ok(Some(GotoDefinitionResponse::Link(links)))
    }

    async fn hover(&self, params: HoverParams) -> jsonrpc::Result<Option<Hover>> {
        let uri = workspace::canon_url(
            &params
                .text_document_position_params
                .text_document
                .uri
                .to_string(),
        );
        // Non-YANG docs: XML/JSON instance read features (M1/M3).
        if !workspace::is_yang(&uri) {
            let pos = params.text_document_position_params.position;
            return match workspace::doc_lang(&uri) {
                workspace::DocLang::Xml => self.xml_hover(&uri, pos).await,
                workspace::DocLang::Json => self.json_hover(&uri, pos).await,
                _ => Ok(None),
            };
        }
        let pos = params.text_document_position_params.position;
        let byte = self.caret_byte(&uri, pos).await?;
        let doc = self.open_doc(&uri).await?;

        let markdown = {
            let repo = self.repo.read().await;
            let Some(root) = repo.statement(&uri) else {
                return Ok(None);
            };
            let Some(scope) = Self::module_scope(root) else {
                return Ok(None);
            };
            let snap = self.snapshot().await;
            let Some(lib) = snap.lib.as_ref() else {
                return Ok(None);
            };
            let registry = self.vendor_ext.read().await.clone();
            let source = doc.rope.to_string();
            let docs = vendor_ext::RepoDocs { repo: &repo, lib };
            vendor_ext::hover(&registry, &source, root, &scope, lib, byte, &docs)
                .or_else(|| hover::handle(&doc.rope, root, byte, &scope, lib))
        };
        Ok(markdown.map(|value| Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value,
            }),
            range: None,
        }))
    }

    async fn completion(
        &self,
        params: CompletionParams,
    ) -> jsonrpc::Result<Option<CompletionResponse>> {
        let uri =
            workspace::canon_url(&params.text_document_position.text_document.uri.to_string());
        if !workspace::is_yang(&uri) {
            // Instance writing: XML (M2) and JSON (M4) completion.
            let pos = params.text_document_position.position;
            let Some(rope) = self.rope_for(&uri).await else {
                return Ok(None);
            };
            let Some(byte) = convert::position_to_byte(&rope, pos) else {
                return Ok(None);
            };
            let text = rope.to_string();
            let lang = workspace::doc_lang(&uri);
            // The positions that need the FULL workspace module set (an XML
            // payload wrapper or the `<rpc>` envelope, a JSON root object) are
            // always answered from the summary index, never from the compiled
            // library, whose closure may hold only some of those modules.
            if let Some(index) = self.ensure_summary_index().await {
                let modules = schema_idx::module_summaries_from_summary(&index);
                let items = match lang {
                    workspace::DocLang::Xml => {
                        crate::xcomp::handle_summaries(&text, byte, &modules)
                    }
                    workspace::DocLang::Json => {
                        crate::jcomp::handle_summaries(&text, byte, &modules)
                    }
                    _ => Vec::new(),
                };
                if !items.is_empty() {
                    return Ok(Some(CompletionResponse::Array(items)));
                }
            }
            // Nested position: the compiled schema, materializing every module
            // this document references first (Tier 2 seeding).
            let lib = match lang {
                workspace::DocLang::Xml => self.xml_ctx(&uri).await.map(|(_, _, lib)| lib),
                workspace::DocLang::Json => self.json_ctx(&uri).await.map(|(_, _, lib)| lib),
                _ => None,
            };
            let Some(lib) = lib else {
                return Ok(Some(CompletionResponse::Array(Vec::new())));
            };
            // Identityref values (both encodings): offer the workspace
            // identities derived from the leaf's `base`. XML at an `xmlns:`
            // declaration or in the leaf's content; JSON inside the value
            // string. Needs the summary-index identity graph, so it covers
            // modules outside the compiled closure.
            if let Some(graph) = self.ensure_id_graph().await {
                let items = match lang {
                    workspace::DocLang::Xml => crate::idcomp::handle(&rope, byte, &lib, &graph),
                    workspace::DocLang::Json => {
                        crate::jcomp::identity_completion(&rope, byte, &lib, &graph)
                    }
                    _ => Vec::new(),
                };
                if !items.is_empty() {
                    return Ok(Some(CompletionResponse::Array(items)));
                }
            }
            let items = match lang {
                workspace::DocLang::Xml => crate::xcomp::handle(&text, byte, &lib),
                workspace::DocLang::Json => crate::jcomp::handle(&text, byte, &lib),
                _ => Vec::new(),
            };
            return Ok(Some(CompletionResponse::Array(items)));
        }
        let pos = params.text_document_position.position;
        let byte = self.caret_byte(&uri, pos).await?;
        let Some(rope) = self.rope_for(&uri).await else {
            return Ok(None);
        };
        let repo = self.repo.read().await;
        let Some(root) = repo.statement(&uri) else {
            return Ok(None);
        };
        let Some(scope) = Self::module_scope(root) else {
            return Ok(None);
        };
        let snap = self.snapshot().await;
        let Some(lib) = snap.lib.as_ref() else {
            return Ok(None);
        };
        // A declared vendor-extension argument completes from its target form
        // (schema children, statement children, map step names).
        let registry = self.vendor_ext.read().await.clone();
        if !registry.is_empty() {
            let source = rope.to_string();
            let docs = vendor_ext::RepoDocs { repo: &repo, lib };
            if let Some(items) =
                vendor_ext::completions(&registry, &source, root, &scope, lib, byte, &docs, &rope)
            {
                return Ok(Some(CompletionResponse::Array(items)));
            }
        }
        let items = completion::handle(root, &rope, byte, &scope, lib, &params);
        drop(repo);
        Ok(items.map(CompletionResponse::Array))
    }

    async fn diagnostic(
        &self,
        params: DocumentDiagnosticParams,
    ) -> jsonrpc::Result<DocumentDiagnosticReportResult> {
        let uri = workspace::canon_url(&params.text_document.uri.to_string());
        // XML/JSON instance docs pull `netconf` diagnostics (M1/M3); other
        // non-YANG docs stay dormant (empty).
        if !workspace::is_yang(&uri) {
            let version = self.open_doc(&uri).await.map(|d| d.version).unwrap_or(0);
            return Ok(match workspace::doc_lang(&uri) {
                workspace::DocLang::Xml => self.xml_diagnostics(&uri, version).await,
                workspace::DocLang::Json => self.json_diagnostics(&uri, version).await,
                _ => diagnostic::report(version.to_string(), Vec::new()),
            });
        }
        // Wait for (or run) the initial workspace scan so the very first pull
        // already sees the whole module set — no transient import errors.
        self.ensure_startup_index().await;
        let snap = self.snapshot().await;
        let generation = snap.generation;
        let rope = self
            .rope_for(&uri)
            .await
            .unwrap_or_else(|| Rope::from_str(""));

        let mut items = diagnostic::convert(&rope, &snap.diags, &uri);

        // LS-side checks (conflict prefix, declared vendor targets).
        let repo = self.repo.read().await;
        let root = repo.statement(&uri);
        items.extend(diagnostic::conflict_prefix(&rope, root));
        if let Some(root) = root
            && let Some(scope) = Self::module_scope(root)
            && let Some(lib) = snap.lib.as_ref()
        {
            let registry = self.vendor_ext.read().await.clone();
            if !registry.is_empty() {
                let source = rope.to_string();
                let docs = vendor_ext::RepoDocs { repo: &repo, lib };
                let findings = vendor_ext::findings(&registry, &source, root, &scope, lib, &docs);
                items.extend(diagnostic::from_findings(&rope, &findings));
            }
        }
        drop(repo);

        Ok(diagnostic::report(generation.to_string(), items))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BTreeSet, HashMap, distinct_instance_namespaces, distinct_member_modules,
        forget_instance_module, note_instance_module,
    };

    #[test]
    fn instance_module_seed_set_is_added_and_removed_per_document() {
        let mut map: HashMap<String, BTreeSet<String>> = HashMap::new();
        let doc = "file:///w/config.xml";
        // The first namespace resolution of a doc seeds its module.
        assert!(note_instance_module(&mut map, doc, "ietf-interfaces"));
        assert_eq!(
            map.get(doc).map(|s| s.iter().cloned().collect::<Vec<_>>()),
            Some(vec!["ietf-interfaces".to_owned()])
        );
        // Re-resolving the same namespace is a no-op (no closure re-sync).
        assert!(!note_instance_module(&mut map, doc, "ietf-interfaces"));
        // A second namespace (the envelope's own module) is *added*, not a
        // replacement: one document spans several modules.
        assert!(note_instance_module(&mut map, doc, "ietf-netconf"));
        assert_eq!(
            map.get(doc)
                .map(|s| s.iter().cloned().collect::<BTreeSet<_>>()),
            Some(
                ["ietf-interfaces", "ietf-netconf"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            )
        );
        // An empty module name is never recorded.
        assert!(!note_instance_module(&mut map, "file:///w/other.xml", ""));
        assert!(!map.contains_key("file:///w/other.xml"));
        // Closing the doc removes exactly its entry.
        assert!(forget_instance_module(&mut map, doc));
        assert!(map.is_empty());
        assert!(!forget_instance_module(&mut map, doc));
    }

    #[test]
    fn two_instance_docs_union_their_modules_and_drop_only_their_own() {
        let mut map: HashMap<String, BTreeSet<String>> = HashMap::new();
        let a = "file:///w/a.xml";
        let b = "file:///w/b.json";
        // Two docs from different modules seed both (the closure is a union).
        assert!(note_instance_module(&mut map, a, "mod-a"));
        assert!(note_instance_module(&mut map, b, "mod-b"));
        assert_eq!(map.len(), 2, "both docs' modules are seeded");
        // Closing one drops only its own entry; the other module stays seeded.
        assert!(forget_instance_module(&mut map, a));
        assert!(map.get(b).is_some_and(|s| s.contains("mod-b")));
        assert!(!map.contains_key(a));

        // Two docs may share a module: dropping one keeps it while the other
        // doc still maps to it.
        let c = "file:///w/c.xml";
        let d = "file:///w/d.xml";
        assert!(note_instance_module(&mut map, c, "shared"));
        assert!(note_instance_module(&mut map, d, "shared"));
        assert!(forget_instance_module(&mut map, c));
        assert!(
            map.values().any(|s| s.contains("shared")),
            "the shared module is still seeded by the open doc {d}"
        );
        assert!(forget_instance_module(&mut map, d));
        assert!(!map.values().any(|s| s.contains("shared")));
    }

    #[test]
    fn distinct_instance_namespaces_include_declared_prefixes() {
        // `urn:extra` is only a prefix declaration (no element is in it), but a
        // value QName can point into it, so it must be seeded too.
        let doc = crate::xml::parse(
            r#"<config xmlns="urn:netconf" xmlns:ext="urn:extra">
  <interfaces xmlns="urn:if"><interface/></interfaces>
  <alias xmlns="urn:netconf"/>
</config>"#,
        )
        .expect("xml");
        assert_eq!(
            distinct_instance_namespaces(&doc),
            vec![
                "urn:extra".to_owned(),
                "urn:if".to_owned(),
                "urn:netconf".to_owned()
            ]
        );
    }

    #[test]
    fn distinct_member_modules_are_deduplicated() {
        let doc = crate::json::parse(
            r#"{
  "mod-a:top": { "child": { "mod-b:leaf": 1 } },
  "mod-c:other": {}
}"#,
        )
        .expect("json");
        assert_eq!(
            distinct_member_modules(&doc),
            vec!["mod-a".to_owned(), "mod-b".to_owned(), "mod-c".to_owned()]
        );
    }
}
