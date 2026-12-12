//! Vendor-extension declarations (D32–D34, phase 2).
//!
//! A vendor declares, in `netconf.vendorExtensions`, which target form its
//! extension's argument already is:
//!
//! - `schema-node-id` — an absolute `schema-node-id` resolved against the
//!   compiled library (semantic);
//! - `statement-path` — an absolute path through the statement tree;
//! - `statement-map` — a prefix plus a structural selector written with the
//!   declared step symbols.
//!
//! The two syntactic forms compile to the same **selector**: a scope (one
//! module) plus a sequence of steps, each naming one statement by name, or by
//! keyword and 0-based ordinal. This module owns the declaration registry, the
//! use-site matcher and the selector resolver, plus the features the server runs
//! against a resolved target: diagnostics, goto and hover.
//!
//! Everything is pure: it takes the statement tree plus the document text and
//! returns byte-ranged findings and targets, so it is testable without an LSP
//! session.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use ropey::Rope;
use serde::Deserialize;
use tower_lsp_server::ls_types::{
    CompletionItem, CompletionItemKind, CompletionTextEdit, TextEdit,
};
use yrepo::{Library, Repository, Statement, StatementKind};

use crate::{convert, teal};

/// The target form a declaration names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    SchemaNodeId,
    StatementPath,
    StatementMap,
    /// A Teal script that normalizes a vendor spelling into a target.
    Script,
}

/// One validated declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decl {
    pub(crate) form: Form,
    /// `statement-map` only: the `<module>:<extension>` symbols that introduce
    /// a step.
    pub(crate) steps: Vec<String>,
    /// `script` only: the path and the Lua the host compiled once, at
    /// configuration time.
    pub(crate) script: Option<ScriptDecl>,
}

/// One problem the Teal compiler reported for a declared script. It is
/// published on the script's own URI (D7 exception).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScriptProblem {
    /// 1-based line, when the compiler reports one.
    pub(crate) line: Option<u32>,
    pub(crate) message: String,
}

/// Per-(script, statement) memo of a script's target list, so diagnostics,
/// hover and goto reuse one sandbox run. The registry owns it; a configuration
/// read (including a watched-script change) builds a fresh one.
pub(crate) type ScriptCache = std::sync::Arc<
    std::sync::Mutex<HashMap<(String, Range<usize>), Result<Vec<teal::Target>, Vec<String>>>>,
>;

/// One compiled script declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScriptDecl {
    /// The path, relative to the workspace root (for messages).
    pub(crate) path: String,
    /// The Lua source the Teal compiler produced.
    pub(crate) lua: String,
}

/// `netconf.vendorExtensions`, validated. Keyed by `<module>:<extension>`; the
/// key names the **defining module**, never a prefix (§4.1).
#[derive(Debug, Clone, Default)]
pub(crate) struct Registry {
    decls: BTreeMap<String, Decl>,
    /// Compile problems per script file, published on the script's URI.
    pub(crate) script_problems: BTreeMap<std::path::PathBuf, Vec<ScriptProblem>>,
    /// Memo for script runs (see [`ScriptCache`]).
    pub(crate) script_cache: ScriptCache,
}

/// The raw JSON shape of `netconf.vendorExtensions`, before validation.
///
/// Two spellings are accepted: the **list** form (the one the settings UI
/// renders, one object per declaration with an `argument` dropdown) and the
/// **map** form keyed `<module>:<extension>`. Both compile to the same registry;
/// the list is the recommended shape because it needs no schema reading to fill
/// in.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawSettings {
    List(Vec<RawItem>),
    Map(BTreeMap<String, RawEntry>),
}

impl Default for RawSettings {
    fn default() -> Self {
        RawSettings::Map(BTreeMap::new())
    }
}

/// One declaration in the list form.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct RawItem {
    #[serde(default)]
    pub(crate) module: Option<String>,
    #[serde(default)]
    pub(crate) extension: Option<String>,
    #[serde(default)]
    pub(crate) argument: Option<String>,
    #[serde(default)]
    pub(crate) steps: Vec<String>,
    #[serde(default)]
    pub(crate) script: Option<String>,
    #[serde(flatten)]
    pub(crate) unknown: BTreeMap<String, serde_json::Value>,
}

/// One raw entry: `{ "argument": …, "steps": […], "script": … }`.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct RawEntry {
    #[serde(default)]
    pub(crate) argument: Option<String>,
    #[serde(default)]
    pub(crate) steps: Vec<String>,
    #[serde(default)]
    pub(crate) script: Option<String>,
    /// Any other field is a configuration problem (§4.3), not a silent
    /// extension of the schema.
    #[serde(flatten)]
    pub(crate) unknown: BTreeMap<String, serde_json::Value>,
}

impl Registry {
    /// Validate the raw settings. Problems are configuration problems (§4.3):
    /// they have no document, so the server reports them once as a warning when
    /// the configuration is read.
    pub(crate) fn from_settings(
        raw: &RawSettings,
        workspace_root: Option<&std::path::Path>,
    ) -> (Registry, Vec<String>) {
        let mut decls = BTreeMap::new();
        let mut problems = Vec::new();
        let mut script_problems: BTreeMap<std::path::PathBuf, Vec<ScriptProblem>> = BTreeMap::new();
        // Normalize both spellings to `<module>:<extension>` + fields.
        let entries: Vec<(String, RawEntry)> = match raw {
            RawSettings::Map(map) => map.iter().map(|(k, e)| (k.clone(), e.clone())).collect(),
            RawSettings::List(list) => list
                .iter()
                .filter_map(|item| {
                    let (Some(module), Some(extension)) = (&item.module, &item.extension) else {
                        problems.push("list entry is missing `module` or `extension`".to_string());
                        return None;
                    };
                    Some((
                        format!("{module}:{extension}"),
                        RawEntry {
                            argument: item.argument.clone(),
                            steps: item.steps.clone(),
                            script: item.script.clone(),
                            unknown: item.unknown.clone(),
                        },
                    ))
                })
                .collect(),
        };
        for (key, entry) in &entries {
            if !key.contains(':') || key.starts_with(':') || key.ends_with(':') {
                problems.push(format!("`{key}`: expected `<module>:<extension>`"));
                continue;
            }
            if !entry.unknown.is_empty() {
                let mut names: Vec<&str> = entry.unknown.keys().map(String::as_str).collect();
                names.sort_unstable();
                problems.push(format!("`{key}`: unknown field(s) {}", names.join(", ")));
                continue;
            }
            match (&entry.argument, &entry.script) {
                (Some(argument), None) => {
                    let form = match argument.as_str() {
                        "schema-node-id" => Form::SchemaNodeId,
                        "statement-path" => Form::StatementPath,
                        "statement-map" => Form::StatementMap,
                        other => {
                            problems.push(format!(
                                "`{key}`: unknown argument form `{other}` (expected \
                                 `schema-node-id`, `statement-path` or `statement-map`)"
                            ));
                            continue;
                        }
                    };
                    if form == Form::StatementMap {
                        if entry.steps.is_empty() {
                            problems.push(format!(
                                "`{key}`: `statement-map` needs a non-empty `steps` list"
                            ));
                            continue;
                        }
                        let mut bad = false;
                        for step in &entry.steps {
                            if !step.contains(':') {
                                problems.push(format!(
                                    "`{key}`: step `{step}` is not `<module>:<extension>`"
                                ));
                                bad = true;
                            }
                        }
                        if bad {
                            continue;
                        }
                    } else if !entry.steps.is_empty() {
                        problems.push(format!("`{key}`: `steps` only applies to `statement-map`"));
                        continue;
                    }
                    decls.insert(
                        key.clone(),
                        Decl {
                            form,
                            steps: entry.steps.clone(),
                            script: None,
                        },
                    );
                }
                (None, Some(script)) => {
                    if !entry.steps.is_empty() {
                        problems.push(format!("`{key}`: `steps` only applies to `statement-map`"));
                        continue;
                    }
                    let path = std::path::Path::new(script);
                    if script.is_empty() {
                        problems.push(format!("`{key}`: `script` is empty"));
                        continue;
                    }
                    if path.is_absolute() {
                        problems.push(format!(
                            "`{key}`: `script` must be relative to the workspace root"
                        ));
                        continue;
                    }
                    if path
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)
                    {
                        problems.push(format!("`{key}`: `script` must stay inside the workspace"));
                        continue;
                    }
                    if let Some(root) = workspace_root
                        && !root.join(path).starts_with(root)
                    {
                        problems.push(format!("`{key}`: `script` must stay inside the workspace"));
                        continue;
                    }
                    let Some(root) = workspace_root else {
                        problems.push(format!("`{key}`: no workspace root to resolve the script"));
                        continue;
                    };
                    let lua = match std::fs::read_to_string(root.join(path)) {
                        Ok(source) => match teal::compile(&source) {
                            Ok(lua) => lua,
                            Err(errors) => {
                                script_problems.entry(root.join(path)).or_default().extend(
                                    errors.into_iter().map(|error| ScriptProblem {
                                        line: error.line.and_then(|line| u32::try_from(line).ok()),
                                        message: error.message,
                                    }),
                                );
                                continue;
                            }
                        },
                        Err(err) => {
                            problems.push(format!("`{key}`: cannot read `{script}`: {err}"));
                            continue;
                        }
                    };
                    decls.insert(
                        key.clone(),
                        Decl {
                            form: Form::Script,
                            steps: Vec::new(),
                            script: Some(ScriptDecl {
                                path: script.clone(),
                                lua,
                            }),
                        },
                    );
                }
                _ => problems.push(format!(
                    "`{key}`: exactly one of `argument` and `script` is required"
                )),
            }
        }
        (
            Registry {
                decls,
                script_problems,
                script_cache: ScriptCache::default(),
            },
            problems,
        )
    }

    /// Look up `<module>:<extension>`.
    pub(crate) fn get(&self, module: &str, extension: &str) -> Option<&Decl> {
        self.decls.get(&format!("{module}:{extension}"))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.decls.is_empty()
    }
}

/// The document's prefix scope: prefix → module name.
///
/// Built from the module's own `prefix`, its `import`s and (for a submodule) its
/// `belongs-to`. A prefix is document scoped, which is why a declaration is
/// keyed by module and not by prefix (§4.1).
pub(crate) fn prefix_map(root: &Statement) -> HashMap<String, String> {
    use StatementKind as K;
    let mut map = HashMap::new();
    let own = if root.kind == K::Submodule {
        root.children
            .iter()
            .find(|c| c.kind == K::BelongsTo)
            .and_then(|c| c.arg.as_ref().map(|a| a.name().to_string()))
    } else {
        root.arg.as_ref().map(|a| a.name().to_string())
    };
    for child in &root.children {
        match child.kind {
            K::Prefix => {
                if let (Some(prefix), Some(module)) = (child.arg.as_ref(), own.as_ref()) {
                    map.insert(prefix.name().to_string(), module.clone());
                }
            }
            K::Import | K::BelongsTo => {
                let Some(module) = child.arg.as_ref().map(|a| a.name().to_string()) else {
                    continue;
                };
                for sub in &child.children {
                    if sub.kind == K::Prefix
                        && let Some(prefix) = sub.arg.as_ref()
                    {
                        map.insert(prefix.name().to_string(), module.clone());
                    }
                }
            }
            _ => {}
        }
    }
    map
}

/// One use site of a declared extension.
pub(crate) struct UseSite<'a> {
    pub(crate) stmt: &'a Statement,
    pub(crate) decl: &'a Decl,
    /// The module the use-site prefix resolves to.
    pub(crate) module: String,
    /// The extension's local name.
    pub(crate) extension: String,
}

/// Split an extension head (`p:name`) into prefix and local name.
pub(crate) fn split_head(head: &str) -> Option<(&str, &str)> {
    let (prefix, name) = head.split_once(':')?;
    if prefix.is_empty() || name.is_empty() {
        return None;
    }
    Some((prefix, name))
}

/// Walk the document and return every use site whose head matches a
/// declaration. A use site whose prefix does not resolve, or whose extension is
/// not declared, simply does not match (§4.2).
pub(crate) fn use_sites<'a>(
    registry: &'a Registry,
    source: &str,
    root: &'a Statement,
) -> Vec<UseSite<'a>> {
    let prefixes = prefix_map(root);
    let mut out = Vec::new();
    for stmt in root.preorder() {
        let Some(head) = stmt.keyword.as_ref().map(|r| &source[r.clone()]) else {
            continue;
        };
        let Some((prefix, extension)) = split_head(head) else {
            continue;
        };
        let Some(module) = prefixes.get(prefix) else {
            continue;
        };
        let Some(decl) = registry.get(module, extension) else {
            continue;
        };
        out.push(UseSite {
            stmt,
            decl,
            module: module.clone(),
            extension: extension.to_string(),
        });
    }
    out
}

/// The target document of a module, looked up by name.
///
/// The selector resolvers walk statements **as written**, so they need the
/// module's own document — not its compiled tree.
pub(crate) trait ModuleDocs {
    fn root<'a>(&'a self, module: &str) -> Option<(&'a str, &'a Statement)>;
}

/// [`ModuleDocs`] over the server's open-closure repository.
pub(crate) struct RepoDocs<'a> {
    pub(crate) repo: &'a Repository,
    pub(crate) lib: &'a Library,
}

impl ModuleDocs for RepoDocs<'_> {
    fn root<'a>(&'a self, module: &str) -> Option<(&'a str, &'a Statement)> {
        let rec = self.lib.module(module)?;
        let url = rec.source_urls().first()?;
        let stmt = self.repo.statement(url.as_ref())?;
        Some((url.as_ref(), stmt))
    }
}

/// A resolved target: where it is defined and how to describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) url: String,
    pub(crate) range: Range<usize>,
    /// The use-site argument this target was resolved from (goto's origin).
    pub(crate) origin: Range<usize>,
    pub(crate) label: String,
}

/// Why a declared target did not resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Problem {
    Missing { message: String },
    Ambiguous { message: String },
}

impl Problem {
    fn message(&self) -> &str {
        match self {
            Problem::Missing { message } | Problem::Ambiguous { message } => message,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FindingSeverity {
    Error,
    Warning,
}

/// A byte-ranged diagnostic the server converts to LSP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    pub(crate) severity: FindingSeverity,
    pub(crate) range: Range<usize>,
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

/// The argument's byte range (the whole argument, not just its text).
pub(crate) fn argument_range(stmt: &Statement) -> Option<Range<usize>> {
    stmt.arg.as_ref().map(|arg| arg.range.clone())
}

// --- target forms ---------------------------------------------------------

/// Resolve one use site to its target(s).
fn resolve_site(
    site: &UseSite<'_>,
    source: &str,
    root: &Statement,
    declaring_module: &str,
    lib: &Library,
    docs: &dyn ModuleDocs,
    cache: &ScriptCache,
) -> Result<Vec<Target>, Problem> {
    let Some(arg) = site.stmt.arg.as_ref() else {
        return Err(Problem::Missing {
            message: format!(
                "`{}:{}` has no argument to resolve",
                site.module, site.extension
            ),
        });
    };
    let origin = arg.range.clone();
    let prefixes = prefix_map(root);
    match site.decl.form {
        Form::SchemaNodeId => {
            let path = arg.logical.trim();
            let Some(node) = lib.resolve_abs_schema_node_id(declaring_module, path) else {
                return Err(Problem::Missing {
                    message: format!("annotated schema node `{path}` not found"),
                });
            };
            let location = node.defining();
            Ok(vec![Target {
                url: location.url.to_string(),
                range: location.range.clone(),
                origin,
                label: format!("{} `{}`", node.kind().as_str(), node.name()),
            }])
        }
        Form::StatementPath => {
            let (url, range, label) =
                resolve_path(arg.logical.trim(), declaring_module, &prefixes, docs)?;
            Ok(vec![Target {
                url,
                range,
                origin,
                label,
            }])
        }
        Form::StatementMap => {
            let mut targets = resolve_map(site, source, &prefixes, docs)?;
            for target in &mut targets {
                target.origin = origin.clone();
            }
            Ok(targets)
        }
        Form::Script => {
            let Some(script) = site.decl.script.as_ref() else {
                return Ok(Vec::new());
            };
            let key = (script.path.clone(), site.stmt.range.clone());
            let cached = cache.lock().ok().and_then(|cache| cache.get(&key).cloned());
            let targets = match cached {
                Some(result) => result,
                None => {
                    let result =
                        teal::normalize_lua(&script.lua, site.stmt, declaring_module, source);
                    if let Ok(mut cache) = cache.lock() {
                        cache.insert(key, result.clone());
                    }
                    result
                }
            };
            let targets = targets.map_err(|errors| Problem::Missing {
                message: format!("script `{}`: {}", script.path, errors.join("; ")),
            })?;
            let mut out = Vec::new();
            for target in targets {
                match target {
                    teal::Target::NodeId(path) => {
                        let Some(node) = lib.resolve_abs_schema_node_id(declaring_module, &path)
                        else {
                            return Err(Problem::Missing {
                                message: format!(
                                    "script `{}`: schema node `{path}` not found",
                                    script.path
                                ),
                            });
                        };
                        let location = node.defining();
                        out.push(Target {
                            url: location.url.to_string(),
                            range: location.range.clone(),
                            origin: origin.clone(),
                            label: format!("{} `{}`", node.kind().as_str(), node.name()),
                        });
                    }
                    teal::Target::Selector { scope, steps } => {
                        let (url, stmt) = resolve_selector(&scope, &steps, &prefixes, docs)?;
                        let range = stmt
                            .arg
                            .as_ref()
                            .map(|arg| arg.range.clone())
                            .or_else(|| stmt.keyword.clone())
                            .unwrap_or_else(|| stmt.span());
                        out.push(Target {
                            url,
                            range,
                            origin: origin.clone(),
                            label: statement_label(stmt),
                        });
                    }
                }
            }
            Ok(out)
        }
    }
}

/// The module a syntactic form's root names (the first segment's prefix, or a
/// map's argument), resolved through the declaring module's imports.
fn root_module(site: &UseSite<'_>, prefixes: &HashMap<String, String>) -> Option<String> {
    let arg = site.stmt.arg.as_ref()?;
    let text = arg.logical.trim();
    let prefix = match site.decl.form {
        Form::StatementPath => text
            .trim_start_matches('/')
            .split('/')
            .next()
            .and_then(|seg| seg.split_once(':').map(|(p, _)| p)),
        Form::StatementMap => Some(text),
        Form::SchemaNodeId | Form::Script => None,
    }?;
    prefixes.get(prefix).cloned()
}

/// A path segment: `[prefix:]name` with an optional `[N]` ordinal.
struct Segment<'a> {
    prefix: Option<&'a str>,
    name: &'a str,
    ordinal: Option<usize>,
}

fn parse_segment(text: &str) -> Segment<'_> {
    let (body, ordinal) = match text.split_once('[') {
        Some((body, rest)) => (body, rest.strip_suffix(']').and_then(|s| s.parse().ok())),
        None => (text, None),
    };
    let (prefix, name) = match body.split_once(':') {
        Some((p, n)) => (Some(p), n),
        None => (None, body),
    };
    Segment {
        prefix,
        name,
        ordinal,
    }
}

/// The kinds a keyword segment may select. `deviate` covers its four variants;
/// `augment` covers the `uses`-augment variant too.
fn keyword_kinds(name: &str) -> Vec<StatementKind> {
    use StatementKind as K;
    match name {
        "deviate" => vec![
            K::DeviateAdd,
            K::DeviateDelete,
            K::DeviateReplace,
            K::DeviateNotSupported,
        ],
        "augment" => vec![K::Augment, K::UsesAugment],
        // `from_node_type` has an `Unknown` fallback for grammars; a path
        // segment is only a keyword when it names a real statement.
        _ => match K::from_node_type(&format!("{}_stmt", name.replace('-', "_"))) {
            None | Some(K::Unknown(_)) => Vec::new(),
            Some(kind) => vec![kind],
        },
    }
}

/// Whether the statement names itself by its argument (§5, first table row).
fn self_naming(kind: &StatementKind) -> Option<&'static str> {
    use StatementKind as K;
    Some(match kind {
        K::Container => "container",
        K::Leaf => "leaf",
        K::LeafList => "leaf-list",
        K::List => "list",
        K::Choice => "choice",
        K::Case => "case",
        K::Anyxml => "anyxml",
        K::Anydata => "anydata",
        K::Rpc => "rpc",
        K::Action => "action",
        K::Notification => "notification",
        K::Typedef => "typedef",
        K::Grouping => "grouping",
        K::Identity => "identity",
        K::Feature => "feature",
        K::Extension => "extension",
        K::Enum => "enum",
        K::Bit => "bit",
        K::Import => "import",
        K::Include => "include",
        K::BelongsTo => "belongs-to",
        _ => return None,
    })
}

/// The keyword text of a statement that does not name itself (the path form
/// reaches those by `keyword[N]`; a map cannot reach them at all).
fn keyword_of(kind: &StatementKind) -> Option<&'static str> {
    use StatementKind as K;
    Some(match kind {
        K::Must => "must",
        K::When => "when",
        K::Type => "type",
        K::Input => "input",
        K::Output => "output",
        K::Augment => "augment",
        K::UsesAugment => "augment",
        K::Refine => "refine",
        K::DeviateAdd => "deviate",
        K::DeviateDelete => "deviate",
        K::DeviateReplace => "deviate",
        K::DeviateNotSupported => "deviate",
        K::Range => "range",
        K::Length => "length",
        K::Pattern => "pattern",
        K::Default => "default",
        K::Mandatory => "mandatory",
        K::Config => "config",
        K::Status => "status",
        K::Description => "description",
        K::Reference => "reference",
        K::Key => "key",
        K::Unique => "unique",
        K::OrderedBy => "ordered-by",
        K::MinElements => "min-elements",
        K::MaxElements => "max-elements",
        K::Presence => "presence",
        K::Path => "path",
        K::Base => "base",
        K::IfFeature => "if-feature",
        K::Units => "units",
        _ => return None,
    })
}

fn statement_label(stmt: &Statement) -> String {
    let keyword = self_naming(&stmt.kind).unwrap_or("statement");
    let arg = stmt.arg.as_ref().map(|a| a.logical.as_str()).unwrap_or("");
    if arg.is_empty() {
        keyword.to_string()
    } else {
        format!("{keyword} `{arg}`")
    }
}

/// Select one child for a path segment.
///
/// A name selects a statement that names itself; a keyword selects by keyword
/// (the only way to reach `must`, `type`, `augment`, `input`, …). `[N]` picks
/// the N-th match from 0. An ambiguous target is an error, never a guess (§5.4).
fn select<'a>(
    children: &'a [Statement],
    segment: &Segment<'_>,
    path: &str,
) -> Result<&'a Statement, Problem> {
    let kinds = keyword_kinds(segment.name);
    let is_keyword = !kinds.is_empty();
    let matches: Vec<&Statement> = if is_keyword {
        children
            .iter()
            .filter(|c| kinds.contains(&c.kind))
            .collect()
    } else {
        children
            .iter()
            .filter(|c| {
                self_naming(&c.kind).is_some()
                    && c.arg.as_ref().is_some_and(|a| a.logical == segment.name)
            })
            .collect()
    };
    let missing = || Problem::Missing {
        message: format!("statement `{path}` not found: no `{}` here", segment.name),
    };
    match matches.len() {
        0 => Err(missing()),
        1 => {
            // A name-kind reached positionally is the documented error: the
            // name is stable, the position is not.
            if is_keyword
                && segment.ordinal.is_some()
                && let Some(kind) = kinds.first()
                && self_naming(kind).is_some()
            {
                let name = matches[0]
                    .arg
                    .as_ref()
                    .map(|a| a.logical.as_str())
                    .unwrap_or("");
                return Err(Problem::Ambiguous {
                    message: format!(
                        "`{path}`: `{name}` is unambiguous; use the name instead of a position"
                    ),
                });
            }
            if segment.ordinal.unwrap_or(0) == 0 {
                Ok(matches[0])
            } else {
                Err(missing())
            }
        }
        _ => match segment.ordinal {
            Some(n) => matches.get(n).copied().ok_or_else(missing),
            None if is_keyword => Err(Problem::Ambiguous {
                message: format!(
                    "statement `{path}`: `{}` matches {} siblings; add `[N]`",
                    segment.name,
                    matches.len()
                ),
            }),
            None => Err(Problem::Ambiguous {
                message: format!(
                    "statement `{path}`: the name `{}` is ambiguous; use a keyword step with `[N]`",
                    segment.name
                ),
            }),
        },
    }
}

/// Resolve the statement at an absolute path, with the document that holds it.
fn resolve_path_statement<'d>(
    path: &str,
    declaring_module: &str,
    prefixes: &HashMap<String, String>,
    docs: &'d dyn ModuleDocs,
) -> Result<(String, &'d Statement), Problem> {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return Err(Problem::Missing {
            message: "statement path is empty".to_string(),
        });
    }
    let first = parse_segment(segments[0]);
    let module = match first.prefix {
        Some(prefix) => prefixes
            .get(prefix)
            .cloned()
            .ok_or_else(|| Problem::Missing {
                message: format!("statement path `{path}`: prefix `{prefix}` is not imported"),
            })?,
        None => declaring_module.to_string(),
    };
    let Some((url, root)) = docs.root(&module) else {
        return Err(Problem::Missing {
            message: format!("statement path `{path}`: module `{module}` is not loaded"),
        });
    };
    let mut stmt = select(&root.children, &first, path)?;
    for text in &segments[1..] {
        let segment = parse_segment(text);
        if let Some(prefix) = segment.prefix
            && prefixes.get(prefix).is_none_or(|m| *m != module)
        {
            return Err(Problem::Missing {
                message: format!(
                    "statement path `{path}`: segment `{text}` leaves module `{module}`"
                ),
            });
        }
        stmt = select(&stmt.children, &segment, path)?;
    }
    Ok((url.to_string(), stmt))
}

/// Resolve an absolute statement path: `/p:first/p:second[0]/must[1]`.
fn resolve_path(
    path: &str,
    declaring_module: &str,
    prefixes: &HashMap<String, String>,
    docs: &dyn ModuleDocs,
) -> Result<(String, Range<usize>, String), Problem> {
    let (url, stmt) = resolve_path_statement(path, declaring_module, prefixes, docs)?;
    let range = stmt
        .arg
        .as_ref()
        .map(|a| a.range.clone())
        .or_else(|| stmt.keyword.clone())
        .unwrap_or_else(|| stmt.span());
    Ok((url, range, statement_label(stmt)))
}

/// Resolve a statement map: the root argument names the module, each declared
/// step symbol introduces a level, and a level with payload is a target (§5.3).
fn resolve_map(
    site: &UseSite<'_>,
    source: &str,
    prefixes: &HashMap<String, String>,
    docs: &dyn ModuleDocs,
) -> Result<Vec<Target>, Problem> {
    let Some(arg) = site.stmt.arg.as_ref() else {
        return Ok(Vec::new());
    };
    let prefix = arg.logical.trim();
    let Some(module) = prefixes.get(prefix) else {
        // An unresolvable prefix is the ordinary `unresolved-prefix`
        // diagnostic; the declaration adds nothing (§5.3 rule 1).
        return Ok(Vec::new());
    };
    let Some((url, root)) = docs.root(module) else {
        return Ok(Vec::new());
    };
    let mut targets = Vec::new();
    walk_map(
        site,
        source,
        prefixes,
        &root.children,
        &site.stmt.children,
        url,
        &mut targets,
    )?;
    Ok(targets)
}

fn walk_map(
    site: &UseSite<'_>,
    source: &str,
    prefixes: &HashMap<String, String>,
    statements: &[Statement],
    steps: &[Statement],
    url: &str,
    targets: &mut Vec<Target>,
) -> Result<(), Problem> {
    let is_step = |child: &Statement| {
        child
            .keyword
            .as_ref()
            .map(|r| &source[r.clone()])
            .and_then(split_head)
            .and_then(|(prefix, ext)| prefixes.get(prefix).map(|m| format!("{m}:{ext}")))
            .is_some_and(|symbol| site.decl.steps.contains(&symbol))
    };
    for child in steps {
        if !is_step(child) {
            continue; // payload belongs to the level, not the selector
        }
        let Some(name) = child.arg.as_ref().map(|a| a.logical.trim().to_string()) else {
            continue;
        };
        let matches: Vec<&Statement> = statements
            .iter()
            .filter(|s| {
                self_naming(&s.kind).is_some() && s.arg.as_ref().is_some_and(|a| a.logical == name)
            })
            .collect();
        let target = match matches.len() {
            0 => {
                return Err(Problem::Missing {
                    message: format!("statement map: no `{name}` under the current level"),
                });
            }
            1 => matches[0],
            n => {
                return Err(Problem::Ambiguous {
                    message: format!(
                        "statement map: `{name}` matches {n} siblings; a map cannot disambiguate"
                    ),
                });
            }
        };
        // A level with payload is a target; a level with only steps is a
        // waypoint.
        if child.children.iter().any(|c| !is_step(c)) {
            targets.push(Target {
                url: url.to_string(),
                range: target
                    .arg
                    .as_ref()
                    .map(|a| a.range.clone())
                    .or_else(|| target.keyword.clone())
                    .unwrap_or_else(|| target.span()),
                origin: 0..0, // filled by the caller
                label: statement_label(target),
            });
        }
        walk_map(
            site,
            source,
            prefixes,
            &target.children,
            &child.children,
            url,
            targets,
        )?;
    }
    Ok(())
}

/// Resolve a script's selector: `scope` is a prefix, each step names one
/// statement (a name, or a keyword and its 0-based ordinal).
fn resolve_selector<'d>(
    scope: &str,
    steps: &[teal::Step],
    prefixes: &HashMap<String, String>,
    docs: &'d dyn ModuleDocs,
) -> Result<(String, &'d Statement), Problem> {
    let module = prefixes
        .get(scope)
        .cloned()
        .ok_or_else(|| Problem::Missing {
            message: format!("selector scope `{scope}` is not imported"),
        })?;
    let Some((url, root)) = docs.root(&module) else {
        return Err(Problem::Missing {
            message: format!("selector scope `{scope}`: module `{module}` is not loaded"),
        });
    };
    if steps.is_empty() {
        return Err(Problem::Missing {
            message: "selector has no steps".to_string(),
        });
    }
    let mut stmt = root;
    for step in steps {
        stmt = match step {
            teal::Step::Name(name) => {
                let matches: Vec<&Statement> = stmt
                    .children
                    .iter()
                    .filter(|child| {
                        self_naming(&child.kind).is_some()
                            && child.arg.as_ref().is_some_and(|arg| &arg.logical == name)
                    })
                    .collect();
                match matches.len() {
                    0 => {
                        return Err(Problem::Missing {
                            message: format!("selector step `{name}` matches no statement"),
                        });
                    }
                    1 => matches[0],
                    n => {
                        return Err(Problem::Ambiguous {
                            message: format!("selector step `{name}` matches {n} statements"),
                        });
                    }
                }
            }
            teal::Step::Keyword { keyword, index } => {
                let kinds = keyword_kinds(keyword);
                stmt.children
                    .iter()
                    .filter(|child| kinds.contains(&child.kind))
                    .nth(*index)
                    .ok_or_else(|| Problem::Missing {
                        message: format!("selector step `{keyword}[{index}]` matches no statement"),
                    })?
            }
        };
    }
    Ok((url.to_string(), stmt))
}

/// The use site whose argument contains `byte`, if any.
pub(crate) fn site_at<'a>(sites: &'a [UseSite<'a>], byte: usize) -> Option<&'a UseSite<'a>> {
    sites
        .iter()
        .find(|site| argument_range(site.stmt).is_some_and(|r| r.start <= byte && byte <= r.end))
}

// --- features -------------------------------------------------------------

/// Findings for the document: a declared argument that resolves to nothing is an
/// error; a syntactic form whose root module is the declaring module is a
/// warning (§5.5).
pub(crate) fn findings(
    registry: &Registry,
    source: &str,
    root: &Statement,
    declaring_module: &str,
    lib: &Library,
    docs: &dyn ModuleDocs,
) -> Vec<Finding> {
    if registry.is_empty() {
        return Vec::new();
    }
    let prefixes = prefix_map(root);
    let mut out = Vec::new();
    for site in use_sites(registry, source, root) {
        let Some(range) = argument_range(site.stmt) else {
            continue;
        };
        let syntactic = matches!(site.decl.form, Form::StatementPath | Form::StatementMap);
        if syntactic && root_module(&site, &prefixes).as_deref() == Some(declaring_module) {
            out.push(Finding {
                severity: FindingSeverity::Warning,
                range: range.clone(),
                code: "vendor-extension-self-reference",
                message: format!(
                    "`{}:{}` annotates this module's own statements; place the payload inline instead",
                    site.module, site.extension
                ),
            });
        }
        if let Err(problem) = resolve_site(
            &site,
            source,
            root,
            declaring_module,
            lib,
            docs,
            &registry.script_cache,
        ) {
            out.push(Finding {
                severity: FindingSeverity::Error,
                range,
                code: "vendor-extension-target-not-found",
                message: problem.message().to_string(),
            });
        }
    }
    out
}

/// Goto targets for the use site at `byte`.
///
/// A `schema-node-id` is a path, so a caret on an ancestor segment answers for
/// that segment — its node, or the `import` binding its prefix names — exactly
/// as a standard `augment`/`deviation`/`path` argument does. Only the last
/// segment is the declared target.
#[allow(clippy::too_many_arguments)]
pub(crate) fn goto(
    registry: &Registry,
    source: &str,
    root: &Statement,
    declaring_module: &str,
    lib: &Library,
    byte: usize,
    docs: &dyn ModuleDocs,
    rope: &Rope,
    url: &str,
) -> Vec<Target> {
    let sites = use_sites(registry, source, root);
    let Some(site) = site_at(&sites, byte) else {
        return Vec::new();
    };
    if site.decl.form == Form::SchemaNodeId
        && let Some(arg) = site.stmt.arg.as_ref()
        && let Some(targets) =
            crate::goto::path_target(rope, root, arg, url, byte, declaring_module, lib)
    {
        return targets
            .into_iter()
            .map(|t| Target {
                url: t.url,
                range: t.target_range,
                origin: t.origin_range,
                label: String::new(),
            })
            .collect();
    }
    resolve_site(
        site,
        source,
        root,
        declaring_module,
        lib,
        docs,
        &registry.script_cache,
    )
    .unwrap_or_default()
}

/// Hover text for the use site at `byte`: the target(s) and the declaration.
///
/// A `schema-node-id` hover describes the segment under the caret (a "path
/// node", or the prefix binding), so an ancestor segment never reports the
/// declared target.
#[allow(clippy::too_many_arguments)]
pub(crate) fn hover(
    registry: &Registry,
    source: &str,
    root: &Statement,
    declaring_module: &str,
    lib: &Library,
    byte: usize,
    docs: &dyn ModuleDocs,
    rope: &Rope,
) -> Option<String> {
    let sites = use_sites(registry, source, root);
    let site = site_at(&sites, byte)?;
    if site.decl.form == Form::SchemaNodeId
        && let Some(arg) = site.stmt.arg.as_ref()
        && let Some(inner) =
            crate::hover::path_hover(rope, root, arg, byte, declaring_module, lib, "target node")
    {
        return Some(format!("**{}:{}**\n\n{inner}", site.module, site.extension));
    }
    let targets = resolve_site(
        site,
        source,
        root,
        declaring_module,
        lib,
        docs,
        &registry.script_cache,
    )
    .ok()?;
    if targets.is_empty() {
        return None;
    }
    let mut text = format!(
        "**{}:{}** — {} target(s)\n",
        site.module,
        site.extension,
        match site.decl.form {
            Form::SchemaNodeId => "schema",
            Form::StatementPath | Form::StatementMap => "statement",
            Form::Script => "script",
        }
    );
    for target in &targets {
        text.push_str(&format!("\n- {}", target.label));
    }
    Some(text)
}

// --- completion -------------------------------------------------------------

/// Complete the argument of the declared extension whose statement holds
/// `byte`. Returns `None` when the caret is outside a declared argument (the
/// generic YANG completion then runs).
#[allow(clippy::too_many_arguments)]
pub(crate) fn completions(
    registry: &Registry,
    source: &str,
    root: &Statement,
    declaring_module: &str,
    lib: &Library,
    byte: usize,
    docs: &dyn ModuleDocs,
    rope: &Rope,
) -> Option<Vec<CompletionItem>> {
    if registry.is_empty() {
        return None;
    }
    let sites = use_sites(registry, source, root);
    let site = sites
        .iter()
        .find(|site| site.stmt.range.start <= byte && byte <= site.stmt.range.end)?;
    let prefixes = prefix_map(root);
    let (typed, candidates) = match site.decl.form {
        Form::SchemaNodeId => {
            let arg = site.stmt.arg.as_ref()?;
            if !arg.range.contains(&byte) {
                return None;
            }
            let (typed, base) = split_typed(source, arg.range.start, byte, '/');
            let candidates = schema_candidates(&base, declaring_module, &prefixes, lib);
            (typed, candidates)
        }
        Form::StatementPath => {
            let arg = site.stmt.arg.as_ref()?;
            if !arg.range.contains(&byte) {
                return None;
            }
            let (typed, base) = split_typed(source, arg.range.start, byte, '/');
            let candidates = path_candidates(&base, declaring_module, &prefixes, docs);
            (typed, candidates)
        }
        Form::StatementMap => {
            let (typed, candidates) = map_candidates(site, source, byte, &prefixes, docs);
            (typed, candidates)
        }
        Form::Script => return None,
    };
    if candidates.is_empty() {
        return None;
    }
    let mut candidates = candidates;
    candidates.sort();
    candidates.dedup_by(|a, b| a.0 == b.0);
    let range = byte.saturating_sub(typed.len())..byte;
    Some(
        candidates
            .into_iter()
            .map(|(label, detail)| CompletionItem {
                label: label.clone(),
                kind: Some(CompletionItemKind::VALUE),
                detail: Some(detail),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: convert::range_to_lsp(rope, range.clone()),
                    new_text: label,
                })),
                ..Default::default()
            })
            .collect(),
    )
}

/// (`typed`, `base`) of the argument text up to the caret: the segment after
/// the last `sep` (excluding the leading quote) and everything before it,
/// `sep` included.
fn split_typed(source: &str, arg_start: usize, byte: usize, sep: char) -> (String, String) {
    let raw = &source[arg_start..byte];
    let text = raw.trim_start_matches(['"', '\'']);
    match text.rfind(sep) {
        Some(i) => (text[i + 1..].to_string(), text[..i + 1].to_string()),
        None => (text.to_string(), String::new()),
    }
}

/// Children of the node the partial `schema-node-id` points into.
fn schema_candidates(
    base: &str,
    declaring_module: &str,
    prefixes: &HashMap<String, String>,
    lib: &Library,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if base.trim_matches('/').is_empty() {
        // First segment: every imported module's top-level nodes, prefixed.
        for (prefix, module) in prefixes {
            let Some(rec) = lib.module(module) else {
                continue;
            };
            for id in rec.top_nodes() {
                if let Some(node) = rec.node(*id) {
                    out.push((
                        format!("{prefix}:{}", node.name()),
                        format!("{} in {module}", node.kind().as_str()),
                    ));
                }
            }
        }
        return out;
    }
    let parent = base.trim_end_matches('/');
    let Some(node) = lib.resolve_abs_schema_node_id(declaring_module, parent) else {
        return out;
    };
    // The path walks one module's effective tree: its first segment names it.
    let first = parent
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or("");
    let module = match first.split_once(':') {
        Some((prefix, _)) => prefixes.get(prefix).cloned(),
        None => Some(declaring_module.to_string()),
    };
    let Some(module) = module else {
        return out;
    };
    let Some(rec) = lib.module(&module) else {
        return out;
    };
    let reverse: HashMap<&str, &str> = prefixes
        .iter()
        .map(|(prefix, module)| (module.as_str(), prefix.as_str()))
        .collect();
    for id in node.children() {
        let Some(child) = rec.node(*id) else {
            continue;
        };
        let name = child.name();
        let segment = if child.instance_module() == module {
            name.to_string()
        } else if let Some(prefix) = reverse.get(child.instance_module()) {
            format!("{prefix}:{name}")
        } else {
            name.to_string()
        };
        out.push((
            segment,
            format!("{} in {}", child.kind().as_str(), child.instance_module()),
        ));
    }
    out
}

/// Children of the statement the partial `statement-path` points into: names
/// for statements that name themselves, `keyword[N]` for the rest.
fn path_candidates(
    base: &str,
    declaring_module: &str,
    prefixes: &HashMap<String, String>,
    docs: &dyn ModuleDocs,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if base.is_empty() {
        // First segment: `prefix:name` over every imported module's top level.
        for (prefix, module) in prefixes {
            let Some((_, root)) = docs.root(module) else {
                continue;
            };
            for child in &root.children {
                let Some(keyword) = self_naming(&child.kind) else {
                    continue;
                };
                let Some(name) = child.arg.as_ref().map(|a| a.logical.as_str()) else {
                    continue;
                };
                if !name.is_empty() {
                    out.push((format!("{prefix}:{name}"), format!("{keyword} in {module}")));
                }
            }
        }
        return out;
    }
    let Ok((_, stmt)) =
        resolve_path_statement(base.trim_end_matches('/'), declaring_module, prefixes, docs)
    else {
        return out;
    };
    let mut ordinals: HashMap<&'static str, usize> = HashMap::new();
    for child in &stmt.children {
        if let Some(keyword) = self_naming(&child.kind) {
            let name = child
                .arg
                .as_ref()
                .map(|a| a.logical.clone())
                .unwrap_or_else(|| keyword.to_string());
            out.push((name, format!("statement `{keyword}`")));
        } else if let Some(keyword) = keyword_of(&child.kind) {
            let n = ordinals.entry(keyword).or_insert(0);
            out.push((format!("{keyword}[{n}]"), format!("statement `{keyword}`")));
            *n += 1;
        }
    }
    out
}

/// Names at the map level the caret is in (or the module prefixes when the
/// caret is in the map's root argument).
fn map_candidates(
    site: &UseSite<'_>,
    source: &str,
    byte: usize,
    prefixes: &HashMap<String, String>,
    docs: &dyn ModuleDocs,
) -> (String, Vec<(String, String)>) {
    let Some(arg) = site.stmt.arg.as_ref() else {
        return (String::new(), Vec::new());
    };
    let raw = &source[arg.range.start..byte];
    let typed = raw.trim_start_matches(['"', '\'']).to_string();
    if arg.range.contains(&byte) {
        let out = prefixes
            .iter()
            .map(|(prefix, module)| (prefix.clone(), format!("prefix for {module}")))
            .collect();
        return (typed, out);
    }
    let Some(module) = prefixes.get(arg.logical.trim()) else {
        return (typed, Vec::new());
    };
    let Some((_, root)) = docs.root(module) else {
        return (typed, Vec::new());
    };
    let names = walk_map_candidates(
        site,
        source,
        prefixes,
        &root.children,
        &site.stmt.children,
        byte,
    );
    (typed, names)
}

fn walk_map_candidates(
    site: &UseSite<'_>,
    source: &str,
    prefixes: &HashMap<String, String>,
    statements: &[Statement],
    steps: &[Statement],
    byte: usize,
) -> Vec<(String, String)> {
    let is_step = |child: &Statement| {
        child
            .keyword
            .as_ref()
            .map(|r| &source[r.clone()])
            .and_then(split_head)
            .and_then(|(prefix, ext)| prefixes.get(prefix).map(|m| format!("{m}:{ext}")))
            .is_some_and(|symbol| site.decl.steps.contains(&symbol))
    };
    for child in steps {
        if !is_step(child) {
            continue;
        }
        let Some(arg) = child.arg.as_ref() else {
            continue;
        };
        if arg.range.contains(&byte) {
            return statements
                .iter()
                .filter_map(|statement| {
                    let keyword = self_naming(&statement.kind)?;
                    let name = statement.arg.as_ref()?.logical.clone();
                    Some((name, format!("statement `{keyword}`")))
                })
                .collect();
        }
        let name = arg.logical.trim();
        let target = statements.iter().find(|statement| {
            self_naming(&statement.kind).is_some()
                && statement.arg.as_ref().is_some_and(|a| a.logical == name)
        });
        if let Some(target) = target {
            let found = walk_map_candidates(
                site,
                source,
                prefixes,
                &target.children,
                &child.children,
                byte,
            );
            if !found.is_empty() {
                return found;
            }
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn registry(entries: serde_json::Value) -> (Registry, Vec<String>) {
        registry_in(entries, None)
    }

    fn registry_in(
        entries: serde_json::Value,
        root: Option<&std::path::Path>,
    ) -> (Registry, Vec<String>) {
        let raw: RawSettings = serde_json::from_value(entries).expect("raw settings");
        Registry::from_settings(&raw, root)
    }

    /// A test [`ModuleDocs`] over in-memory (url, source, root) triples.
    struct Docs(HashMap<String, (String, Statement)>);

    impl ModuleDocs for Docs {
        fn root<'a>(&'a self, module: &str) -> Option<(&'a str, &'a Statement)> {
            self.0.get(module).map(|(url, root)| (url.as_str(), root))
        }
    }

    fn docs(files: &[(&str, &str, &str)]) -> Docs {
        let mut out = HashMap::new();
        for (module, url, source) in files {
            out.insert(
                module.to_string(),
                (url.to_string(), statements(url, source)),
            );
        }
        Docs(out)
    }

    fn statements(url: &str, source: &str) -> Statement {
        let mut repo = Repository::new();
        repo.upsert(url, source);
        let _ = repo.compile();
        repo.statement(url).expect("root").clone()
    }

    fn lib_with(files: &[(&str, &str)]) -> std::sync::Arc<Library> {
        let mut repo = Repository::new();
        for (url, source) in files {
            repo.upsert(*url, *source);
        }
        let out = repo.compile();
        out.library.expect("library")
    }

    const VENDOR: &str = r#"module vendor {
  namespace "urn:v";
  prefix v;
  extension semantic;
  extension path;
  extension scope;
  extension stmt;
}"#;

    const SYSTEM: &str = r#"module system {
  namespace "urn:sys";
  prefix sys;
  container system {
    container user {
      leaf name { type string; }
    }
    list session { key "id"; leaf id { type string; } }
  }
  rpc op {
    input { leaf arg { type string; } }
    output { leaf out { type string; } }
  }
}"#;

    const MODEL: &str = r#"module vnd-model {
  namespace "urn:vm";
  prefix vm;
  import system { prefix sys; }
  import vendor { prefix vnd; }

  vnd:semantic "/sys:system/sys:user";
  vnd:semantic "/sys:system/sys:missing";
}"#;

    const PATH_MODEL: &str = r#"module pm {
  namespace "urn:pm";
  prefix pm;
  import system { prefix sys; }
  import vendor { prefix vnd; }
  vnd:path "/sys:system/sys:user/sys:name";
  vnd:path "/sys:system/sys:session[0]/sys:id";
  vnd:path "/sys:op/input[0]";
  vnd:path "/sys:system/sys:missing";
  vnd:path "/sys:container[0]";
}"#;

    const IFACE: &str = r#"module ietf-interfaces {
  namespace "urn:if";
  prefix if;
  container interfaces {
    list interface {
      key "name";
      leaf name { type string; }
      leaf description { type string; }
    }
  }
}"#;

    const BOB_EXT: &str = r#"module bob-ext {
  namespace "urn:bob";
  prefix bob;
  extension annotate-scope;
  extension annotate-stmt;
  extension tag;
}"#;

    const MAP_MODEL: &str = r#"module bd {
  namespace "urn:bd";
  prefix bd;
  import ietf-interfaces { prefix if; }
  import bob-ext { prefix bob; }
  bob:annotate-scope "if" {
    bob:annotate-stmt "interfaces" {
      bob:annotate-stmt "interface" {
        bob:annotate-stmt "name" { bob:tag "base64"; }
        bob:annotate-stmt "description" { bob:tag "omit"; }
      }
    }
  }
}"#;

    const MAP_MODEL_BAD: &str = r#"module bd2 {
  namespace "urn:bd2";
  prefix bd;
  import ietf-interfaces { prefix if; }
  import bob-ext { prefix bob; }
  bob:annotate-scope "if" {
    bob:annotate-stmt "no-such-node" { bob:tag "x"; }
  }
}"#;

    // --- config -----------------------------------------------------------

    #[test]
    fn config_accepts_all_three_forms() {
        let (reg, problems) = registry(json!({
            "vendor:semantic": { "argument": "schema-node-id" },
            "vendor:path": { "argument": "statement-path" },
            "bob-ext:annotate-scope": {
                "argument": "statement-map",
                "steps": ["bob-ext:annotate-stmt"]
            }
        }));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            reg.get("bob-ext", "annotate-scope").unwrap().steps,
            vec!["bob-ext:annotate-stmt"]
        );
    }

    #[test]
    fn config_problems_are_reported_not_ignored() {
        let (_reg, problems) = registry(json!({
            "no-colon": { "argument": "schema-node-id" },
            "a:b": {},
            "a:c": { "argument": "schema-node-id", "script": "x.tl" },
            "a:d": { "argument": "nope" },
            "a:e": { "argument": "statement-path", "steps": ["a:b"] },
            "a:f": { "argument": "statement-map" },
            "a:g": { "argument": "statement-map", "steps": ["no-colon"] },
            "a:h": { "argument": "schema-node-id", "typo": 1 },
            "a:i": { "script": "plugins/i.tl" }
        }));
        assert_eq!(problems.len(), 9, "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("unknown argument form")));
        assert!(
            problems.iter().any(|p| p.contains("no workspace root")),
            "a script needs a root to resolve it: {problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("expected `<module>:<extension>`"))
        );
    }

    #[test]
    fn config_list_form_normalizes_and_validates() {
        let (reg, problems) = registry(json!([
            { "module": "vendor", "extension": "semantic", "argument": "schema-node-id" },
            { "extension": "x", "argument": "schema-node-id" },
            { "module": "a", "extension": "b", "argument": "nope" },
            { "module": "a", "extension": "c", "argument": "schema-node-id", "typo": 1 }
        ]));
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(reg.get("vendor", "semantic").is_some());
    }

    #[test]
    fn config_accepts_a_script_inside_the_workspace() {
        let dir = std::env::temp_dir().join(format!(
            "netconf-script-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::fs::write(
            dir.join("plugins/path.tl"),
            "local function normalize(ctx: any): any\n    return nil\nend\n\nreturn { version = 1, normalize = normalize }\n",
        )
        .unwrap();
        let (reg, problems) = registry_in(
            json!({ "example-script-path:annotate": { "script": "plugins/path.tl" } }),
            Some(&dir),
        );
        std::fs::remove_dir_all(&dir).ok();
        assert!(problems.is_empty(), "{problems:?}");
        let decl = reg
            .get("example-script-path", "annotate")
            .expect("declared");
        assert_eq!(decl.form, Form::Script);
        let script = decl.script.as_ref().expect("compiled script");
        assert_eq!(script.path, "plugins/path.tl");
        assert!(!script.lua.is_empty(), "compiled to Lua");
    }

    #[test]
    fn config_reports_a_script_compile_error_on_the_script_uri() {
        let dir = std::env::temp_dir().join(format!(
            "netconf-bad-script-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::fs::write(dir.join("plugins/bad.tl"), "local x = \nreturn x\n").unwrap();
        let (reg, problems) =
            registry_in(json!({ "a:b": { "script": "plugins/bad.tl" } }), Some(&dir));
        let key = dir.join("plugins/bad.tl");
        let found = reg.script_problems.get(&key).cloned();
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            problems.is_empty(),
            "no configuration warning: {problems:?}"
        );
        let found = found.expect("the compile problem is on the script's URI");
        assert!(!found.is_empty(), "{found:?}");
        assert!(
            found.iter().any(|problem| problem.line.is_some()),
            "syntax errors carry a line: {found:?}"
        );
    }

    #[test]
    fn config_rejects_a_script_outside_the_workspace() {
        let root = std::path::Path::new("/workspace");
        let (reg, problems) = registry_in(
            json!({ "a:escape": { "script": "../outside.tl" } }),
            Some(root),
        );
        assert!(reg.is_empty(), "{reg:?}");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("inside the workspace"), "{problems:?}");
    }

    /// An absolute path is rejected as "relative to the workspace root". The
    /// spelling depends on the platform: `/etc/passwd` is not `is_absolute()`
    /// on Windows (it has a root but no drive), so it reaches the containment
    /// check instead.
    #[cfg(unix)]
    #[test]
    fn config_rejects_an_absolute_script_path() {
        let root = std::path::Path::new("/workspace");
        let (reg, problems) = registry_in(
            json!({ "a:absolute": { "script": "/etc/passwd" } }),
            Some(root),
        );
        assert!(reg.is_empty(), "{reg:?}");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("relative"), "{problems:?}");
    }

    #[cfg(windows)]
    #[test]
    fn config_rejects_an_absolute_script_path() {
        let root = std::path::Path::new("C:\\workspace");
        let (reg, problems) = registry_in(
            json!({ "a:absolute": { "script": "C:\\etc\\passwd" } }),
            Some(root),
        );
        assert!(reg.is_empty(), "{reg:?}");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("relative"), "{problems:?}");
    }

    #[test]
    fn script_selector_resolves_to_the_annotated_statement() {
        let lua = teal::compile(include_str!(
            "../examples/015_vendor_script_path/example-script-path.tl"
        ))
        .expect("the example compiles");
        let mut decls = BTreeMap::new();
        decls.insert(
            "example-script-path:annotate".to_string(),
            Decl {
                form: Form::Script,
                steps: Vec::new(),
                script: Some(ScriptDecl {
                    path: "examples/015_vendor_script_path/example-script-path.tl".to_string(),
                    lua,
                }),
            },
        );
        let reg = Registry {
            decls,
            ..Registry::default()
        };
        let demo = include_str!("../examples/015_vendor_script_path/example-script-path.yang");
        let ifaces = include_str!("../examples/000_interfaces/example-ietf-interfaces.yang");
        let lib = lib_with(&[
            ("/example-script-path.yang", demo),
            ("/example-ietf-interfaces.yang", ifaces),
        ]);
        let root = statements("/example-script-path.yang", demo);
        let docs = docs(&[(
            "example-ietf-interfaces",
            "/example-ietf-interfaces.yang",
            ifaces,
        )]);
        let findings = findings(&reg, demo, &root, "example-script-path", &lib, &docs);
        assert!(findings.is_empty(), "{findings:?}");
        let byte = demo
            .find("\"/if:interfaces/if:interface/name/type[1]\"")
            .expect("the annotate-path argument")
            + 2;
        let targets = goto(
            &reg,
            demo,
            &root,
            "example-script-path",
            &lib,
            byte,
            &docs,
            &Rope::from_str(demo),
            "/example-script-path.yang",
        );
        assert_eq!(targets.len(), 1, "{targets:?}");
        assert!(targets[0].url.ends_with("example-ietf-interfaces.yang"));
        assert!(
            ifaces[targets[0].range.clone()].contains("string"),
            "{:?}",
            &ifaces[targets[0].range.clone()]
        );
    }

    // --- use sites -------------------------------------------------------

    #[test]
    fn use_sites_match_through_the_prefix_scope() {
        let (reg, _) = registry(json!({
            "vendor:semantic": { "argument": "schema-node-id" },
            "vendor:path": { "argument": "statement-path" }
        }));
        let root = statements("/vnd-model.yang", MODEL);
        let sites = use_sites(&reg, MODEL, &root);
        assert_eq!(sites.len(), 2);
        assert!(sites.iter().all(|s| s.module == "vendor"));
    }

    // --- schema-node-id --------------------------------------------------

    #[test]
    fn schema_node_id_found_and_missing() {
        let (reg, _) = registry(json!({ "vendor:semantic": { "argument": "schema-node-id" } }));
        let lib = lib_with(&[
            ("/vendor.yang", VENDOR),
            ("/system.yang", SYSTEM),
            ("/vnd-model.yang", MODEL),
        ]);
        let root = statements("/vnd-model.yang", MODEL);
        let docs = docs(&[("system", "/system.yang", SYSTEM)]);
        let findings = findings(&reg, MODEL, &root, "vnd-model", &lib, &docs);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].severity, FindingSeverity::Error);
        assert_eq!(findings[0].code, "vendor-extension-target-not-found");
        assert_eq!(
            &MODEL[findings[0].range.clone()],
            r#""/sys:system/sys:missing""#
        );
    }

    // --- statement-path --------------------------------------------------

    #[test]
    fn statement_path_resolves_names_keywords_and_ordinals() {
        let (reg, _) = registry(json!({ "vendor:path": { "argument": "statement-path" } }));
        let lib = lib_with(&[
            ("/vendor.yang", VENDOR),
            ("/system.yang", SYSTEM),
            ("/pm.yang", PATH_MODEL),
        ]);
        let root = statements("/pm.yang", PATH_MODEL);
        let docs = docs(&[("system", "/system.yang", SYSTEM)]);
        let findings = findings(&reg, PATH_MODEL, &root, "pm", &lib, &docs);
        // Only the missing target and the positional `container[0]` are errors;
        // the three valid paths (including `input[0]`) resolve.
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(
            findings
                .iter()
                .all(|f| f.severity == FindingSeverity::Error)
        );
        assert!(findings.iter().any(|f| f.message.contains("not found")));
        assert!(findings.iter().any(|f| f.message.contains("unambiguous")));
    }

    #[test]
    fn statement_path_goto_points_at_the_target_keyword() {
        let (reg, _) = registry(json!({ "vendor:path": { "argument": "statement-path" } }));
        let lib = lib_with(&[
            ("/vendor.yang", VENDOR),
            ("/system.yang", SYSTEM),
            ("/pm.yang", PATH_MODEL),
        ]);
        let root = statements("/pm.yang", PATH_MODEL);
        let docs = docs(&[("system", "/system.yang", SYSTEM)]);
        let byte = PATH_MODEL.find("/sys:system/sys:user/sys:name").unwrap() + 2;
        let targets = goto(
            &reg,
            PATH_MODEL,
            &root,
            "pm",
            &lib,
            byte,
            &docs,
            &Rope::from_str(PATH_MODEL),
            "/pm.yang",
        );
        assert_eq!(targets.len(), 1, "{targets:?}");
        assert!(targets[0].url.ends_with("/system.yang"));
        assert_eq!(&SYSTEM[targets[0].range.clone()], "name");
    }

    // --- statement-map ---------------------------------------------------

    fn map_registry() -> (Registry, Vec<String>) {
        registry(json!({
            "bob-ext:annotate-scope": {
                "argument": "statement-map",
                "steps": ["bob-ext:annotate-stmt"]
            }
        }))
    }

    #[test]
    fn statement_map_resolves_targets_and_reports_missing() {
        let (reg, _) = map_registry();
        let lib = lib_with(&[
            ("/bob-ext.yang", BOB_EXT),
            ("/ietf-interfaces.yang", IFACE),
            ("/bd2.yang", MAP_MODEL_BAD),
        ]);
        let root = statements("/bd2.yang", MAP_MODEL_BAD);
        let docs = docs(&[("ietf-interfaces", "/ietf-interfaces.yang", IFACE)]);
        let findings = findings(&reg, MAP_MODEL_BAD, &root, "bd2", &lib, &docs);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(findings[0].message.contains("no-such-node"), "{findings:?}");
    }

    #[test]
    fn statement_map_hover_lists_targets() {
        let (reg, _) = map_registry();
        let lib = lib_with(&[
            ("/bob-ext.yang", BOB_EXT),
            ("/ietf-interfaces.yang", IFACE),
            ("/bd.yang", MAP_MODEL),
        ]);
        let root = statements("/bd.yang", MAP_MODEL);
        let docs = docs(&[("ietf-interfaces", "/ietf-interfaces.yang", IFACE)]);
        let byte = MAP_MODEL.find(r#""if""#).expect("map argument") + 2;
        let text = hover(
            &reg,
            MAP_MODEL,
            &root,
            "bd",
            &lib,
            byte,
            &docs,
            &Rope::from_str(MAP_MODEL),
        )
        .expect("hover");
        assert!(text.contains("leaf `name`"), "{text}");
        assert!(text.contains("leaf `description`"), "{text}");
    }

    // --- completion ------------------------------------------------------

    fn completion_items(
        reg: &Registry,
        lib: &Library,
        source: &str,
        module: &str,
        caret: usize,
        docs: &dyn ModuleDocs,
    ) -> Option<Vec<CompletionItem>> {
        let root = statements("/cm.yang", source);
        let rope = Rope::from_str(source);
        completions(reg, source, &root, module, lib, caret, docs, &rope)
    }

    const SCHEMA_SITE: &str = r#"module cm {
  namespace "urn:cm";
  prefix cm;
  import system { prefix sys; }
  import vendor { prefix vnd; }
  vnd:semantic "/sys:system/";
}"#;

    #[test]
    fn completion_of_a_schema_node_id_lists_the_parent_children() {
        let (reg, _) = registry(json!({ "vendor:semantic": { "argument": "schema-node-id" } }));
        let lib = lib_with(&[
            ("/vendor.yang", VENDOR),
            ("/system.yang", SYSTEM),
            ("/cm.yang", SCHEMA_SITE),
        ]);
        let caret = SCHEMA_SITE.find("/sys:system/").expect("path") + "/sys:system/".len();
        let docs = docs(&[("system", "/system.yang", SYSTEM)]);
        let items =
            completion_items(&reg, &lib, SCHEMA_SITE, "cm", caret, &docs).unwrap_or_default();
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"user"), "{labels:?}");
        assert!(labels.contains(&"session"), "{labels:?}");
    }

    const PATH_SITE: &str = r#"module cm {
  namespace "urn:cm";
  prefix cm;
  import system { prefix sys; }
  import vendor { prefix vnd; }
  vnd:path "/sys:op/";
}"#;

    #[test]
    fn completion_of_a_statement_path_offers_names_and_keywords() {
        let (reg, _) = registry(json!({ "vendor:path": { "argument": "statement-path" } }));
        let lib = lib_with(&[
            ("/vendor.yang", VENDOR),
            ("/system.yang", SYSTEM),
            ("/cm.yang", PATH_SITE),
        ]);
        let caret = PATH_SITE.find("/sys:op/").expect("path") + "/sys:op/".len();
        let docs = docs(&[("system", "/system.yang", SYSTEM)]);
        let items = completion_items(&reg, &lib, PATH_SITE, "cm", caret, &docs).unwrap_or_default();
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"input[0]"), "{labels:?}");
        assert!(labels.contains(&"output[0]"), "{labels:?}");
    }

    #[test]
    fn completion_of_a_map_lists_names_at_the_level() {
        let (reg, _) = registry(json!({
            "bob-ext:annotate-scope": {
                "argument": "statement-map",
                "steps": ["bob-ext:annotate-stmt"]
            }
        }));
        let source = MAP_MODEL.replace(
            r#"bob:annotate-stmt "interface" {"#,
            r#"bob:annotate-stmt "interf" {"#,
        );
        let lib = lib_with(&[
            ("/bob-ext.yang", BOB_EXT),
            ("/ietf-interfaces.yang", IFACE),
            ("/bd.yang", &source),
        ]);
        let caret = source.find(r#""interf""#).expect("inner step") + r#""interf"#.len();
        let docs = docs(&[("ietf-interfaces", "/ietf-interfaces.yang", IFACE)]);
        let items = completion_items(&reg, &lib, &source, "bd", caret, &docs).unwrap_or_default();
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["interface"], "{labels:?}");
    }

    #[test]
    fn completion_outside_a_declared_argument_is_none() {
        let (reg, _) = registry(json!({ "vendor:semantic": { "argument": "schema-node-id" } }));
        let lib = lib_with(&[("/vendor.yang", VENDOR), ("/system.yang", SYSTEM)]);
        let docs = docs(&[("system", "/system.yang", SYSTEM)]);
        let caret = SCHEMA_SITE.find("urn:cm").expect("namespace") + 2;
        assert!(
            completion_items(&reg, &lib, SCHEMA_SITE, "cm", caret, &docs).is_none(),
            "the caret is in the namespace, not in a declared argument"
        );
    }

    // --- self-reference --------------------------------------------------

    #[test]
    fn syntactic_self_reference_is_a_warning() {
        let (reg, _) = registry(json!({ "vendor:path": { "argument": "statement-path" } }));
        let own = r#"module own {
  namespace "urn:own";
  prefix o;
  import vendor { prefix vnd; }
  container c { leaf l { type string; } }
  vnd:path "/o:c/o:l";
}"#;
        let lib = lib_with(&[("/vendor.yang", VENDOR), ("/own.yang", own)]);
        let root = statements("/own.yang", own);
        let docs = docs(&[("own", "/own.yang", own)]);
        let findings = findings(&reg, own, &root, "own", &lib, &docs);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].severity, FindingSeverity::Warning);
        assert_eq!(findings[0].code, "vendor-extension-self-reference");
    }

    /// The demo pair under `examples/`: a declared `example-schema-node-id:annotate`
    /// schema-node-id resolves to the stand-in interface list, which is the
    /// configuration users try first.
    #[test]
    fn demo_annotate_resolves_to_the_interface_list() {
        const DEMO: &str =
            include_str!("../examples/012_vendor_schema_node_id/example-schema-node-id.yang");
        const IFACES: &str =
            include_str!("../examples/000_interfaces/example-ietf-interfaces.yang");
        let (reg, problems) = registry(json!({
            "example-schema-node-id:annotate": { "argument": "schema-node-id" }
        }));
        assert!(problems.is_empty(), "{problems:?}");
        let lib = lib_with(&[
            ("/example-schema-node-id.yang", DEMO),
            ("/example-ietf-interfaces.yang", IFACES),
        ]);
        let root = statements("/example-schema-node-id.yang", DEMO);
        let docs = docs(&[]);
        let findings = findings(&reg, DEMO, &root, "example-schema-node-id", &lib, &docs);
        assert!(findings.is_empty(), "{findings:?}");
        // The module also has an `augment` with the same path; start the search
        // at the annotate use site and put the caret on the LAST segment.
        let annotate = DEMO.find("d:annotate").expect("annotate statement");
        let last = DEMO[annotate..]
            .find("/if:interface\"")
            .expect("last segment")
            + annotate
            + 4;
        let targets = goto(
            &reg,
            DEMO,
            &root,
            "example-schema-node-id",
            &lib,
            last,
            &docs,
            &Rope::from_str(DEMO),
            "/example-schema-node-id.yang",
        );
        assert_eq!(targets.len(), 1, "{targets:?}");
        assert!(targets[0].url.ends_with("/example-ietf-interfaces.yang"));
        // A schema node's defining range is its whole statement.
        assert!(
            IFACES[targets[0].range.clone()]
                .trim_start()
                .starts_with("list interface"),
            "{:?}",
            &IFACES[targets[0].range.clone()]
        );
    }

    /// A `schema-node-id` argument is a path: an ancestor segment answers for
    /// itself, as it does under a standard `augment`/`deviation` argument.
    #[test]
    fn demo_annotate_answers_for_the_segment_under_the_caret() {
        const DEMO: &str =
            include_str!("../examples/012_vendor_schema_node_id/example-schema-node-id.yang");
        const IFACES: &str =
            include_str!("../examples/000_interfaces/example-ietf-interfaces.yang");
        let (reg, _) = registry(
            json!({ "example-schema-node-id:annotate": { "argument": "schema-node-id" } }),
        );
        let lib = lib_with(&[
            ("/example-schema-node-id.yang", DEMO),
            ("/example-ietf-interfaces.yang", IFACES),
        ]);
        let root = statements("/example-schema-node-id.yang", DEMO);
        let docs = docs(&[]);
        let rope = Rope::from_str(DEMO);
        let quote = DEMO
            .find("\"/if:interfaces/if:interface\"")
            .expect("the annotate argument");

        // Caret on the ancestor segment's local name: that node, not the target.
        let ancestor = quote + 1 + "/if:".len();
        let text = hover(
            &reg,
            DEMO,
            &root,
            "example-schema-node-id",
            &lib,
            ancestor,
            &docs,
            &rope,
        )
        .expect("ancestor hover");
        assert!(text.contains("path node **`interfaces`**"), "{text}");
        assert!(!text.contains("`interface`"), "{text}");
        let targets = goto(
            &reg,
            DEMO,
            &root,
            "example-schema-node-id",
            &lib,
            ancestor,
            &docs,
            &rope,
            "/example-schema-node-id.yang",
        );
        assert_eq!(targets.len(), 1, "{targets:?}");
        assert!(targets[0].url.ends_with("/example-ietf-interfaces.yang"));
        assert!(
            IFACES[targets[0].range.clone()]
                .trim_start()
                .starts_with("container interfaces"),
            "{:?}",
            &IFACES[targets[0].range.clone()]
        );

        // Caret on the ancestor segment's prefix: the `import` binding.
        let prefix = quote + 2;
        let text = hover(
            &reg,
            DEMO,
            &root,
            "example-schema-node-id",
            &lib,
            prefix,
            &docs,
            &rope,
        )
        .expect("prefix hover");
        assert!(text.contains("prefix **`if`**"), "{text}");
        let targets = goto(
            &reg,
            DEMO,
            &root,
            "example-schema-node-id",
            &lib,
            prefix,
            &docs,
            &rope,
            "/example-schema-node-id.yang",
        );
        assert_eq!(targets.len(), 1, "{targets:?}");
        assert!(targets[0].url.ends_with("/example-schema-node-id.yang"));
        assert_eq!(&DEMO[targets[0].range.clone()], "if");
    }

    #[test]
    fn semantic_form_gets_no_self_reference_warning() {
        let (reg, _) = registry(json!({ "vendor:semantic": { "argument": "schema-node-id" } }));
        let own = r#"module own2 {
  namespace "urn:own2";
  prefix o;
  import vendor { prefix vnd; }
  container c { leaf l { type string; } }
  vnd:semantic "/o:c/o:l";
}"#;
        let lib = lib_with(&[("/vendor.yang", VENDOR), ("/own2.yang", own)]);
        let root = statements("/own2.yang", own);
        let docs = docs(&[("own2", "/own2.yang", own)]);
        assert!(findings(&reg, own, &root, "own2", &lib, &docs).is_empty());
    }
}
