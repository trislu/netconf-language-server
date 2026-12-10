//! Instance → schema mapping for XML documents (M1, decisions D29/D30).
//!
//! Walks an [`XmlDoc`] and maps each element to the effective `yrepo` schema
//! node it instantiates (module + arena `NodeId`), using the D29/D30 instance
//! APIs: `ModuleRecord::data_children` (through `choice`/`case`), `rpc_input`
//! for RPC operation bodies, and per-node **instance module** namespaces.
//!
//! Also produces the two core diagnostics — unknown element and element in the
//! wrong namespace — inside payload contexts. Documents that are not NETCONF
//! (no root module match, or envelope internals without an envelope schema)
//! stay dormant: nothing is mapped and no diagnostics are emitted.

use std::ops::Range;

use yrepo::{Library, NodeKind, SchemaNode, ValueType};

use crate::depth;
use crate::inst::{NETCONF_BASE_NS, NETCONF_NOTIFICATION_NS};
use crate::xml::XmlDoc;

/// A schema node an element maps to: module + arena id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// Module whose arena holds `id` (nodes of `uses`/augment live here too).
    pub module: String,
    /// Arena `NodeId` inside that module.
    pub id: usize,
}

/// A diagnostic over an element name range (source: "netconf").
#[derive(Debug, Clone)]
pub struct InstDiag {
    pub range: Range<usize>,
    pub message: String,
    /// Stable code: `netconf_unknown_node` / `netconf_wrong_ns`.
    pub code: &'static str,
}

#[derive(Debug, Clone)]
enum Slot {
    /// This element maps to a schema node.
    Mapped(Resolved),
    /// Payload wrapper (`<config>`/`<data>`/`<filter>`) — children are
    /// top-level module nodes and are diagnosed.
    Top,
    /// `<rpc>` envelope — children are operation elements: a compiled module's
    /// top-level rpc/notification maps, anything else is silent (built-in
    /// NETCONF ops we do not model yet).
    RpcOp,
    /// Envelope/message internals without a schema yet — subtree silent.
    Silent,
    /// Unknown/dormant element — subtree skipped silently.
    Dead,
    /// `anyxml`/`anydata` content — unknown model, subtree silent.
    Opaque,
}

/// Result of mapping a whole document.
#[derive(Debug, Clone)]
pub struct InstMap {
    slots: Vec<Slot>,
    pub diags: Vec<InstDiag>,
}

impl InstMap {
    /// The schema node an element maps to, if it is a mapped data node.
    pub fn resolved(&self, elem: usize) -> Option<&Resolved> {
        match self.slots.get(elem) {
            Some(Slot::Mapped(r)) => Some(r),
            _ => None,
        }
    }
}

/// Namespace URI that owns `node` in instance data (its instance module's ns).
fn instance_ns(lib: &Library, node: &SchemaNode) -> Option<String> {
    lib.module(node.instance_module())
        .and_then(|m| m.namespace())
        .map(str::to_owned)
}

/// Whether an element is a NETCONF payload wrapper.
fn is_payload_wrapper(local: &str) -> bool {
    matches!(local, "config" | "data" | "filter")
}

/// Whether an element is an (unsupported-for-now) message envelope root.
fn is_message_envelope(ns: Option<&str>, local: &str) -> bool {
    match ns {
        Some(NETCONF_BASE_NS) => matches!(local, "rpc" | "rpc-reply" | "hello"),
        Some(NETCONF_NOTIFICATION_NS) => true,
        _ => false,
    }
}

/// Find the top-level data node of `e` across all modules (payload context).
fn match_top(lib: &Library, doc: &XmlDoc, e: usize) -> Option<Resolved> {
    let node = &doc.nodes[e];
    let ns = node.ns.as_deref()?;
    for m in lib.modules() {
        if m.namespace() != Some(ns) {
            continue;
        }
        for &id in m.top_nodes() {
            let Some(n) = m.node(id) else { continue };
            if n.kind().is_data() && n.name() == node.local {
                return Some(Resolved {
                    module: m.name().to_owned(),
                    id,
                });
            }
        }
    }
    None
}

/// Map an element that sits directly in a **payload-wrapper position**: its
/// parent is `<config>`/`<filter>`/`<data>` (a NETCONF wrapper, whether it is
/// unmodeled or the `anyxml` one in `ietf-netconf`), so it may be a top-level
/// data node of *any* compiled module. Resolves it or reports an unknown
/// top-level node.
fn map_top_child(lib: &Library, doc: &XmlDoc, e: usize, diags: &mut Vec<InstDiag>) -> Slot {
    match match_top(lib, doc, e) {
        Some(r) => Slot::Mapped(r),
        None => {
            let elem = &doc.nodes[e];
            diags.push(InstDiag {
                range: elem.name_range.clone(),
                message: format!(
                    "unknown element `<{}>` (no compiled module has this \
                     top-level data node in namespace `{}`)",
                    elem.local,
                    elem.ns.as_deref().unwrap_or("<none>")
                ),
                code: "netconf_unknown_node",
            });
            Slot::Dead
        }
    }
}

/// Find a top-level `rpc`/`notification` of `e` across all modules (the
/// operation element directly under `<rpc>`).
fn match_top_op(lib: &Library, doc: &XmlDoc, e: usize) -> Option<Resolved> {
    let node = &doc.nodes[e];
    let ns = node.ns.as_deref()?;
    for m in lib.modules() {
        if m.namespace() != Some(ns) {
            continue;
        }
        for &id in m.top_nodes() {
            let Some(n) = m.node(id) else { continue };
            if matches!(n.kind(), NodeKind::Rpc | NodeKind::Notification) && n.name() == node.local
            {
                return Some(Resolved {
                    module: m.name().to_owned(),
                    id,
                });
            }
        }
    }
    None
}

/// Candidate schema children an element may match under `(module,id)`.
fn candidates(lib: &Library, module: &str, id: usize) -> Vec<(usize, String, Option<String>)> {
    // (node id, name, instance ns)
    let rec = match lib.module(module) {
        Some(r) => r,
        None => return Vec::new(),
    };
    let Some(node) = rec.node(id) else {
        return Vec::new();
    };
    let ids: Vec<usize> = match node.kind() {
        // RPC/action operation bodies sit under `input` (request direction).
        NodeKind::Rpc | NodeKind::Action => rec
            .rpc_input(id)
            .map(|i| rec.data_children(i))
            .unwrap_or_default(),
        _ => rec.data_children(id),
    };
    ids.into_iter()
        .filter_map(|cid| {
            let n = rec.node(cid)?;
            Some((cid, n.name().to_owned(), instance_ns(lib, n)))
        })
        .collect()
}

/// Map a child element against schema children of its parent; emits a
/// diagnostic when it is unknown or in the wrong namespace.
fn match_child(
    lib: &Library,
    doc: &XmlDoc,
    e: usize,
    module: &str,
    id: usize,
    diags: &mut Vec<InstDiag>,
) -> Slot {
    let elem = &doc.nodes[e];
    let by_name: Vec<_> = candidates(lib, module, id)
        .into_iter()
        .filter(|(_, name, _)| name == &elem.local)
        .collect();
    if let Some((cid, _, _)) = by_name
        .iter()
        .find(|(_, _, ins)| ins.as_deref() == elem.ns.as_deref())
    {
        return Slot::Mapped(Resolved {
            module: module.to_owned(),
            id: *cid,
        });
    }
    // A name exists but in a different namespace here.
    if let Some((_, _, expected)) = by_name.first() {
        let exp = expected.as_deref().unwrap_or("<no namespace>");
        let got = elem.ns.as_deref().unwrap_or("<no namespace>");
        diags.push(InstDiag {
            range: elem.name_range.clone(),
            message: format!(
                "element `{}` is in namespace `{}`; expected `{}` here",
                elem.local, got, exp
            ),
            code: "netconf_wrong_ns",
        });
    } else {
        diags.push(InstDiag {
            range: elem.name_range.clone(),
            message: format!(
                "unknown element `<{}>` (not a child of this schema node)",
                elem.local
            ),
            code: "netconf_unknown_node",
        });
    }
    Slot::Dead
}

/// The node a mapped element refers to (for goto/hover), cloned `Location`.
pub fn defining_of(lib: &Library, res: &Resolved) -> Option<yrepo::Location> {
    let rec = lib.module(&res.module)?;
    let node = rec.node(res.id)?;
    Some(node.defining().clone())
}

/// Map every element of `doc` to a schema node (best effort) and collect the
/// payload-context diagnostics.
pub fn map_doc(doc: &XmlDoc, lib: &Library) -> InstMap {
    let mut slots: Vec<Slot> = vec![Slot::Dead; doc.nodes.len()];
    let mut diags = Vec::new();

    for i in 0..doc.nodes.len() {
        let elem = &doc.nodes[i];
        let outcome = match elem.parent {
            None => {
                // Root: payload wrapper, message envelope, or a module data node.
                if elem.ns.as_deref() == Some(NETCONF_BASE_NS) && is_payload_wrapper(&elem.local) {
                    Slot::Top
                } else if elem.ns.as_deref() == Some(NETCONF_BASE_NS) && elem.local == "rpc" {
                    // Operation elements under <rpc> can be module RPCs.
                    Slot::RpcOp
                } else if is_message_envelope(elem.ns.as_deref(), &elem.local) {
                    Slot::Silent
                } else {
                    match match_top(lib, doc, i) {
                        Some(r) => Slot::Mapped(r),
                        None => Slot::Dead,
                    }
                }
            }
            Some(p) => match slots.get(p) {
                Some(Slot::Mapped(r)) => {
                    let node = lib
                        .module(&r.module)
                        .and_then(|rec| rec.node(r.id))
                        .map(|n| n.kind());
                    let parent_elem = &doc.nodes[p];
                    // The NETCONF payload carriers are `anyxml` in the schema
                    // (`edit-config`'s `config`, `get`/`get-config`'s `filter`,
                    // `rpc-reply`'s `data`), but their content is a **data
                    // tree**, not arbitrary XML. Treat such a parent like a
                    // payload wrapper — otherwise the whole payload subtree
                    // went opaque and lost completion/hover/goto/diagnostics.
                    let anyxml_payload =
                        matches!(node, Some(NodeKind::Anyxml) | Some(NodeKind::Anydata))
                            && parent_elem.ns.as_deref() == Some(NETCONF_BASE_NS)
                            && is_payload_wrapper(&parent_elem.local);
                    match node {
                        // Any other anyxml/anydata content has no (known) schema.
                        Some(NodeKind::Anyxml) | Some(NodeKind::Anydata) if anyxml_payload => {
                            map_top_child(lib, doc, i, &mut diags)
                        }
                        Some(NodeKind::Anyxml) | Some(NodeKind::Anydata) => Slot::Opaque,
                        _ => match_child(lib, doc, i, &r.module, r.id, &mut diags),
                    }
                }
                Some(Slot::Top) => map_top_child(lib, doc, i, &mut diags),
                // Under <rpc>: a compiled module's operation maps; built-in ops
                // (get-config, edit-config, …) have no schema yet and stay silent.
                Some(Slot::RpcOp) => match match_top_op(lib, doc, i) {
                    Some(r) => Slot::Mapped(r),
                    None => Slot::Silent,
                },
                // A payload wrapper nested under an unmodeled envelope is a data
                // position again, not envelope internals: `<config>`/`<filter>`
                // inside a built-in `<edit-config>`/`<get-config>` body, or
                // `<data>` inside a captured `<rpc-reply>`. Without this the
                // whole payload subtree stayed silent and nested completion had
                // no mapping to expand.
                Some(Slot::Silent)
                    if elem.ns.as_deref() == Some(NETCONF_BASE_NS)
                        && is_payload_wrapper(&elem.local) =>
                {
                    Slot::Top
                }
                Some(Slot::Silent) => Slot::Silent,
                Some(Slot::Dead) | None => Slot::Dead,
                Some(Slot::Opaque) => Slot::Opaque,
            },
        };
        slots[i] = outcome;
    }

    // Which elements sit inside a `<filter>` subtree — partial content is
    // legal there, so the mandatory/key/choice checks below are suppressed.
    let in_filter = filter_mask(doc);

    // M4 diagnostics depth: for every present container/list, report its
    // missing required direct children (mandatory nodes, list keys) and any
    // `choice` with no instantiated case (best effort, D27).
    for i in 0..doc.nodes.len() {
        if in_filter[i] {
            continue;
        }
        let Slot::Mapped(r) = &slots[i] else {
            continue;
        };
        let Some(rec) = lib.module(&r.module) else {
            continue;
        };
        let Some(node) = rec.node(r.id) else {
            continue;
        };
        if !matches!(node.kind(), NodeKind::Container | NodeKind::List) {
            continue;
        }
        // Schema ids of this element's children that resolved (all live in the
        // same module arena as the parent, augment-born nodes included).
        let present: Vec<usize> = (0..doc.nodes.len())
            .filter(|&j| doc.nodes[j].parent == Some(i))
            .filter_map(|j| match slots.get(j) {
                Some(Slot::Mapped(c)) if c.module == r.module => Some(c.id),
                _ => None,
            })
            .collect();
        let report = depth::analyze(lib, &r.module, r.id, &|s| present.contains(&s));
        if !report.missing.is_empty() {
            let names = report.missing.join(", ");
            let word = if report.missing.len() == 1 {
                "element"
            } else {
                "elements"
            };
            diags.push(InstDiag {
                range: doc.nodes[i].name_range.clone(),
                message: format!("missing required {word}: {names}"),
                code: "netconf_missing_node",
            });
        }
        for gap in &report.choices {
            diags.push(InstDiag {
                range: doc.nodes[i].name_range.clone(),
                message: format!(
                    "no case of choice `{}` is present (expected one of: {})",
                    gap.name,
                    gap.options.join(", ")
                ),
                code: "netconf_missing_choice",
            });
        }
    }

    InstMap { slots, diags }
}

/// Which elements sit inside a `<filter>` subtree — partial content is legal
/// there, so the mandatory/key/choice and value checks are suppressed.
fn filter_mask(doc: &XmlDoc) -> Vec<bool> {
    let mut in_filter = vec![false; doc.nodes.len()];
    for i in 0..doc.nodes.len() {
        let elem = &doc.nodes[i];
        // A NETCONF `<filter>` selects partial content wherever it sits: a
        // payload file may root at `<filter>`, and the common case nests it
        // under the built-in `<get>`/`<get-config>` operation. Both subtrees
        // must be exempt from the mandatory/key/choice checks below.
        let own = elem.ns.as_deref() == Some(NETCONF_BASE_NS) && elem.local == "filter";
        in_filter[i] = own || elem.parent.map(|p| in_filter[p]).unwrap_or(false);
    }
    in_filter
}

/// How an XML `identityref` value resolves against its namespace context.
enum XmlIdentity {
    /// The value's module (XML namespace → compiled module) and local name.
    Resolved(String, String),
    /// The value is not a well-formed QName; the shared shape check reports it.
    Malformed,
    /// The value's namespace does not resolve to a compiled module: stay silent
    /// rather than report an "unknown identity" that is really a missing lazy
    /// schema.
    Skip,
}

/// Resolve an XML `identityref` value using the containing element's in-scope
/// XML namespace context: a prefix is an **XML** namespace prefix (declared on
/// the element or an ancestor), and an unprefixed value lives in the default
/// namespace in effect on the element (RFC 7950 §9.10.3).
fn resolve_xml_identityref(doc: &XmlDoc, lib: &Library, elem: usize, raw: &str) -> XmlIdentity {
    let v = raw.trim();
    if v.is_empty() || v.split_whitespace().count() > 1 || v.split(':').count() > 2 {
        return XmlIdentity::Malformed;
    }
    let (prefix, local) = match v.split_once(':') {
        Some((p, l)) => (Some(p), l),
        None => (None, v),
    };
    let Some(uri) = doc.in_scope_ns(elem, prefix) else {
        return XmlIdentity::Skip;
    };
    let Some(module) = lib.modules().iter().find(|m| m.namespace() == Some(uri)) else {
        return XmlIdentity::Skip;
    };
    XmlIdentity::Resolved(module.name().to_owned(), local.to_owned())
}

/// M5 leaf *value* validation over a whole document (best effort, D31): for
/// every mapped **leaf**/leaf-list element whose type reduces to a checked
/// scalar, evaluate its text content against the resolved [`yrepo::ValueType`].
/// Suppressed inside a `<filter>` (partial content is legal there).
pub fn value_diags(doc: &XmlDoc, text: &str, lib: &Library) -> Vec<InstDiag> {
    let map = map_doc(doc, lib);
    let in_filter = filter_mask(doc);
    let mut diags = Vec::new();
    for (i, _n) in doc.nodes.iter().enumerate() {
        if in_filter[i] {
            continue;
        }
        let Some(res) = map.resolved(i).cloned() else {
            continue;
        };
        let Some(rec) = lib.module(&res.module) else {
            continue;
        };
        let Some(node) = rec.node(res.id) else {
            continue;
        };
        if !matches!(node.kind(), NodeKind::Leaf | NodeKind::LeafList) {
            continue;
        }
        let Some(vt) = lib.value_type(&res.module, res.id) else {
            continue;
        };
        let Some((range, value)) = doc.leaf_text(text, i) else {
            continue;
        };
        // An XML `identityref` value names its module through an XML namespace
        // prefix or the in-scope default namespace (RFC 7950 §9.10.3), not a
        // YANG prefix. Resolve that module here and hand it to the
        // caller-resolved check; when the namespace does not resolve to a
        // compiled module, do not judge the value at all.
        let msg = match &vt {
            ValueType::Identityref { base } => match resolve_xml_identityref(doc, lib, i, &value) {
                XmlIdentity::Resolved(module, local) => crate::valcheck::check_identityref_value(
                    lib,
                    &res.module,
                    base.as_deref(),
                    &module,
                    &local,
                ),
                XmlIdentity::Malformed => {
                    crate::valcheck::check_value(lib, &res.module, &vt, &value)
                }
                XmlIdentity::Skip => None,
            },
            _ => crate::valcheck::check_value(lib, &res.module, &vt, &value),
        };
        if let Some(msg) = msg {
            diags.push(InstDiag {
                range,
                message: format!("invalid value: {msg}"),
                code: "netconf_bad_value",
            });
        }
    }
    diags
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use yrepo::Repository;

    use super::*;
    use crate::xml::parse;

    const MOD_IF: &str = r#"module ietf-interfaces {
  yang-version 1.1;
  namespace "urn:if";
  prefix if;
  revision 2026-01-01;
  container interfaces {
    list interface {
      key "name";
      leaf name { type string; }
      leaf enabled { type boolean; }
      choice speed {
        case fixed { leaf fixed-mbps { type uint32; } }
        leaf auto { type empty; }
      }
    }
  }
  rpc get {
    input { leaf with-defaults { type string; } }
  }
}"#;

    /// A minimal `ietf-netconf`-shaped envelope: its built-in operations carry
    /// the payload in an **`anyxml`** (`edit-config`'s `config`,
    /// `get-config`'s `filter`), exactly like the real module. When that module
    /// is compiled, the payload wrapper maps to a schema node whose kind is
    /// `anyxml`, not to the "unmodeled envelope" path.
    const MOD_NETCONF: &str = r#"module ietf-netconf {
  yang-version 1.1;
  namespace "urn:ietf:params:xml:ns:netconf:base:1.0";
  prefix nc;
  revision 2026-01-01;
  rpc edit-config {
    input {
      leaf default-operation { type string; }
      anyxml config;
    }
  }
  rpc get-config {
    input {
      anyxml filter;
    }
  }
}"#;

    fn compile() -> Arc<Library> {
        let mut repo = Repository::new();
        repo.upsert("/if.yang", MOD_IF);
        repo.compile().library.expect("library")
    }

    fn compile_envelope() -> Arc<Library> {
        let mut repo = Repository::new();
        repo.upsert("/if.yang", MOD_IF);
        repo.upsert("/ietf-netconf.yang", MOD_NETCONF);
        repo.compile().library.expect("library")
    }

    /// Identity fixtures: `va` declares the identityref base and the leaf, `vb`
    /// derives an identity from it in another module.
    const MOD_ID_A: &str = r#"module va {
  yang-version 1.1;
  namespace "urn:va";
  prefix va;
  revision 2026-01-01;
  identity base-id;
  identity lone;
  container box { leaf id { type identityref { base base-id; } } }
}"#;
    const MOD_ID_B: &str = r#"module vb {
  yang-version 1.1;
  namespace "urn:vb";
  prefix vb;
  revision 2026-01-01;
  import va { prefix va; }
  identity derived { base va:base-id; }
}"#;

    fn compile_ids() -> Arc<Library> {
        let mut repo = Repository::new();
        repo.upsert("/va.yang", MOD_ID_A);
        repo.upsert("/vb.yang", MOD_ID_B);
        repo.compile().library.expect("library")
    }

    fn bad_values(lib: &Library, text: &str) -> Vec<InstDiag> {
        let doc = parse(text).expect("parse");
        value_diags(&doc, text, lib)
            .into_iter()
            .filter(|d| d.code == "netconf_bad_value")
            .collect()
    }

    #[test]
    fn xml_identityref_resolves_prefix_through_xmlns_context() {
        let lib = compile_ids();
        // The XML prefix `z` is bound to `vb`'s namespace on the leaf element;
        // `derived` derives from `va`'s `base-id`, so the value is valid — even
        // though `z` is not a YANG prefix of `va`.
        let on_leaf = r#"<box xmlns="urn:va"><id xmlns:z="urn:vb">z:derived</id></box>"#;
        assert!(
            bad_values(&lib, on_leaf).is_empty(),
            "{:?}",
            bad_values(&lib, on_leaf)
        );
        // The same binding declared on an ancestor is inherited.
        let inherited = r#"<box xmlns="urn:va" xmlns:z="urn:vb"><id>z:derived</id></box>"#;
        assert!(bad_values(&lib, inherited).is_empty());
        // The unprefixed form uses the element's in-scope default namespace.
        let defaulted = r#"<box xmlns="urn:va"><id>base-id</id></box>"#;
        assert!(
            bad_values(&lib, defaulted).is_empty(),
            "base itself is valid"
        );
        let other_default = r#"<box xmlns="urn:va"><id xmlns="urn:vb">derived</id></box>"#;
        assert!(
            bad_values(&lib, other_default).is_empty(),
            "default ns wins over the leaf's module"
        );
        // A genuinely unknown identity in a compiled module is still flagged, as
        // is an existing identity that does not derive from the base.
        assert_eq!(
            bad_values(
                &lib,
                r#"<box xmlns="urn:va"><id xmlns:z="urn:vb">z:nope</id></box>"#
            )
            .len(),
            1
        );
        assert_eq!(
            bad_values(&lib, r#"<box xmlns="urn:va"><id>lone</id></box>"#).len(),
            1
        );
        // An unresolvable namespace stays silent: no false "unknown identity".
        let unresolved =
            r#"<box xmlns="urn:va"><id xmlns:z="urn:not-compiled">z:whatever</id></box>"#;
        assert!(bad_values(&lib, unresolved).is_empty());
    }

    fn find(doc: &XmlDoc, local: &str) -> usize {
        doc.nodes
            .iter()
            .position(|n| n.local == local)
            .unwrap_or_else(|| panic!("no element {local}"))
    }

    #[test]
    fn maps_data_tree_down_through_choice_case() {
        let lib = compile();
        let text = r#"<interfaces xmlns="urn:if">
  <interface>
    <name>eth0</name>
    <fixed-mbps>1000</fixed-mbps>
  </interface>
</interfaces>"#;
        let doc = parse(text).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(map.diags.is_empty(), "{:?}", map.diags);
        // container interfaces
        let c = find(&doc, "interfaces");
        let r = map.resolved(c).expect("interfaces maps");
        assert_eq!(
            lib.module(&r.module).unwrap().node(r.id).unwrap().name(),
            "interfaces"
        );
        // list entry interface
        let entry = find(&doc, "interface");
        assert!(map.resolved(entry).is_some());
        // leaf name (key)
        let name = find(&doc, "name");
        assert_eq!(
            lib.module(&map.resolved(name).unwrap().module)
                .unwrap()
                .node(map.resolved(name).unwrap().id)
                .unwrap()
                .name(),
            "name"
        );
        // leaf under a choice case resolves through choice/case wrappers.
        let fixed = find(&doc, "fixed-mbps");
        assert!(map.resolved(fixed).is_some(), "case leaf must map");
        // A compiled module RPC under <rpc> maps (children via its input); the
        // built-in <get-config> op has no schema yet and stays silent.
        let rpc_text = r#"<rpc xmlns="urn:ietf:params:xml:ns:netconf:base:1.0"><get xmlns="urn:if"><with-defaults>all</with-defaults></get></rpc>"#;
        let rdoc = parse(rpc_text).expect("parse rpc");
        let rmap = map_doc(&rdoc, &lib);
        assert!(rmap.diags.is_empty());
        assert!(rmap.resolved(find(&rdoc, "rpc")).is_none());
        assert!(rmap.resolved(find(&rdoc, "get")).is_some());
        assert!(rmap.resolved(find(&rdoc, "with-defaults")).is_some());

        let builtin_text = r#"<rpc xmlns="urn:ietf:params:xml:ns:netconf:base:1.0"><get-config xmlns="urn:ietf:params:xml:ns:netconf:base:1.0"><source><running/></source></get-config></rpc>"#;
        let bdoc = parse(builtin_text).expect("parse builtin");
        let bmap = map_doc(&bdoc, &lib);
        assert!(bmap.diags.is_empty());
        assert!(bmap.resolved(find(&bdoc, "get-config")).is_none());
    }

    #[test]
    fn config_payload_maps_top_level_across_modules_and_flags_unknowns() {
        let lib = compile();
        let text = r#"<config xmlns="urn:ietf:params:xml:ns:netconf:base:1.0">
  <interfaces xmlns="urn:if">
    <interface><name>x</name><bogus/></interface>
  </interfaces>
  <system xmlns="urn:demo"/>
</config>"#;
        let doc = parse(text).expect("parse");
        let map = map_doc(&doc, &lib);
        // <system> is not a top node of a compiled module → unknown; <bogus>
        // is not a child of interface.
        let unknown: Vec<&InstDiag> = map
            .diags
            .iter()
            .filter(|d| d.code == "netconf_unknown_node")
            .collect();
        assert_eq!(unknown.len(), 2, "{:?}", map.diags);
        // <interfaces> itself maps (namespace + top node).
        assert!(map.resolved(find(&doc, "interfaces")).is_some());
    }

    #[test]
    fn payload_wrapper_nested_in_an_unmodeled_envelope_maps_its_data_tree() {
        let lib = compile();
        // The common authoring template: a `<config>` payload inside the
        // built-in (unmodeled) `<edit-config>` operation. The payload body must
        // still map to data nodes and expand to children — before, the silent
        // envelope made the whole subtree unmappable, so nested completion had
        // nothing to expand.
        let rpc = r#"<rpc xmlns="urn:ietf:params:xml:ns:netconf:base:1.0">
  <edit-config>
    <target><running/></target>
    <default-operation>merge</default-operation>
    <config>
      <interfaces xmlns="urn:if">
        <interface><name>eth0</name><auto/></interface>
      </interfaces>
    </config>
  </edit-config>
</rpc>"#;
        let doc = parse(rpc).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(map.diags.is_empty(), "{:?}", map.diags);
        // The wrapper itself is a position, not a mapped node; the data tree
        // below it resolves all the way down (the list key included).
        assert!(map.resolved(find(&doc, "config")).is_none());
        assert!(map.resolved(find(&doc, "interfaces")).is_some());
        assert!(map.resolved(find(&doc, "interface")).is_some());
        assert!(map.resolved(find(&doc, "name")).is_some());

        // A captured `<rpc-reply>` is the read direction of the same rule:
        // `<data>` maps its subtree (validation) but is never a write position.
        let reply = r#"<rpc-reply xmlns="urn:ietf:params:xml:ns:netconf:base:1.0">
  <data>
    <interfaces xmlns="urn:if">
      <interface><name>eth0</name><auto/></interface>
    </interfaces>
  </data>
</rpc-reply>"#;
        let doc = parse(reply).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(map.diags.is_empty(), "{:?}", map.diags);
        assert!(map.resolved(find(&doc, "data")).is_none());
        assert!(map.resolved(find(&doc, "interfaces")).is_some());
    }

    #[test]
    fn anyxml_payload_carrier_maps_its_data_tree() {
        let lib = compile_envelope();
        // The schema (a compiled `ietf-netconf`) models `edit-config`'s payload
        // as `anyxml config`; its content is still a data tree and must map so
        // nested completion/hover/goto work, instead of turning opaque.
        let rpc = r#"<rpc xmlns="urn:ietf:params:xml:ns:netconf:base:1.0">
  <edit-config>
    <default-operation>merge</default-operation>
    <config>
      <interfaces xmlns="urn:if">
        <interface><name>eth0</name><auto/></interface>
      </interfaces>
    </config>
  </edit-config>
</rpc>"#;
        let doc = parse(rpc).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(map.diags.is_empty(), "{:?}", map.diags);
        // The `anyxml` node itself maps; below it the data tree resolves.
        assert!(map.resolved(find(&doc, "config")).is_some());
        assert!(map.resolved(find(&doc, "interfaces")).is_some());
        assert!(map.resolved(find(&doc, "interface")).is_some());
        assert!(map.resolved(find(&doc, "name")).is_some());

        // An element that is not a top-level data node of any compiled module
        // is still diagnosed inside the payload.
        let bad = r#"<rpc xmlns="urn:ietf:params:xml:ns:netconf:base:1.0"><edit-config><config><nope xmlns="urn:if"/></config></edit-config></rpc>"#;
        let doc = parse(bad).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(
            map.diags.iter().any(|d| d.code == "netconf_unknown_node"),
            "{:?}",
            map.diags
        );

        // `<filter>` is the other `anyxml` payload carrier, nested under the
        // built-in `<get-config>`. Its subtree maps, and being a filter it is
        // exempt from the mandatory/key/choice checks (partial content is
        // legal there) — no false "missing key" on the list entry.
        let filt = r#"<rpc xmlns="urn:ietf:params:xml:ns:netconf:base:1.0"><get-config><filter><interfaces xmlns="urn:if"><interface/></interfaces></filter></get-config></rpc>"#;
        let doc = parse(filt).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(map.resolved(find(&doc, "interfaces")).is_some());
        assert!(map.diags.is_empty(), "{:?}", map.diags);
    }

    #[test]
    fn wrong_namespace_is_reported() {
        let lib = compile();
        // `name` is a child of `interface` only in urn:if.
        let text = r#"<interfaces xmlns="urn:if">
  <interface xmlns="urn:if">
    <name xmlns="urn:other">x</name>
  </interface>
</interfaces>"#;
        let doc = parse(text).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(
            map.diags.iter().any(|d| d.code == "netconf_wrong_ns"),
            "{:?}",
            map.diags
        );
    }

    #[test]
    fn foreign_and_message_docs_stay_dormant() {
        let lib = compile();
        // Root namespace not compiled → dormant, no diagnostics.
        let doc = parse(r#"<widget xmlns="urn:other"><x/></widget>"#).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(map.diags.is_empty());
        assert!(map.resolved(find(&doc, "widget")).is_none());
        // hello envelope → silent subtree.
        let doc = parse(
            r#"<hello xmlns="urn:ietf:params:xml:ns:netconf:base:1.0"><capabilities><capability>urn:x</capability></capabilities></hello>"#,
        )
        .expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(map.diags.is_empty());
    }

    /// The real `examples/` modules: `example-ietf-interfaces` plus the
    /// augmenting `example-instance`.
    fn compile_demo() -> Arc<Library> {
        let mut repo = Repository::new();
        repo.upsert(
            "/example-ietf-interfaces.yang",
            include_str!("../examples/000_interfaces/example-ietf-interfaces.yang"),
        );
        repo.upsert(
            "/example-instance.yang",
            include_str!("../examples/008_instance_read/example-instance.yang"),
        );
        repo.compile().library.expect("library")
    }

    #[test]
    fn maps_cross_module_augmented_node_and_defines_to_its_module() {
        let lib = compile_demo();
        // example-instance augments /if:interfaces/if:interface with `admin-down`
        // (namespace urn:example:instance); example-ietf-interfaces owns the rest.
        let text = r#"<interfaces xmlns="urn:example:interfaces">
  <interface>
    <name>eth0</name>
    <enabled>true</enabled>
    <admin-down xmlns="urn:example:instance">false</admin-down>
  </interface>
</interfaces>"#;
        let doc = parse(text).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(map.diags.is_empty(), "{:?}", map.diags);
        for (local, in_demo) in [
            ("interfaces", false),
            ("interface", false),
            ("name", false),
            ("admin-down", true),
        ] {
            let e = find(&doc, local);
            let res = map
                .resolved(e)
                .unwrap_or_else(|| panic!("{local} unmapped"));
            let loc = defining_of(&lib, res).unwrap();
            let url: &str = &loc.url;
            if in_demo {
                assert!(url.ends_with("example-instance.yang"), "{url}");
            } else {
                assert!(url.ends_with("example-ietf-interfaces.yang"), "{url}");
            }
        }
    }

    const MOD_DEPTH: &str = r#"module d {
  yang-version 1.1;
  namespace "urn:d";
  prefix d;
  revision 2026-01-01;
  container server {
    leaf host { type string; mandatory true; }
    choice proto {
      case tcp { leaf port { type uint16; } }
      case udp { leaf sport { type uint16; } }
    }
    list iface {
      key "name";
      leaf name { type string; }
      leaf mtu { type uint32; mandatory true; }
    }
  }
}"#;

    fn compile_depth() -> Arc<Library> {
        let mut repo = Repository::new();
        repo.upsert("/d.yang", MOD_DEPTH);
        repo.compile().library.expect("library")
    }

    fn has_code(map: &InstMap, code: &str) -> bool {
        map.diags.iter().any(|d| d.code == code)
    }

    #[test]
    fn flags_missing_mandatory_keys_and_empty_choice() {
        let lib = compile_depth();
        // server present but missing mandatory `host` and any `proto` case; the
        // iface entry has its key but misses mandatory `mtu`.
        let text = r#"<server xmlns="urn:d">
  <iface>
    <name>eth0</name>
  </iface>
</server>"#;
        let doc = parse(text).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(has_code(&map, "netconf_missing_node"), "{:?}", map.diags);
        assert!(has_code(&map, "netconf_missing_choice"), "{:?}", map.diags);
        let missing: Vec<&str> = map
            .diags
            .iter()
            .filter(|d| d.code == "netconf_missing_node")
            .map(|d| d.message.as_str())
            .collect();
        let joined = missing.join("\n");
        assert!(joined.contains("host"), "{joined}");
        assert!(joined.contains("mtu"), "{joined}");
        let empty: Vec<&InstDiag> = map
            .diags
            .iter()
            .filter(|d| d.code == "netconf_missing_choice")
            .collect();
        assert_eq!(empty.len(), 1, "{:?}", empty);
        assert!(empty[0].message.contains("proto"), "{:?}", empty[0]);
    }

    #[test]
    fn complete_subtree_has_no_depth_diagnostics() {
        let lib = compile_depth();
        let text = r#"<server xmlns="urn:d">
  <host>h1</host>
  <port>443</port>
  <iface>
    <name>eth0</name>
    <mtu>1500</mtu>
  </iface>
</server>"#;
        let doc = parse(text).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(map.diags.is_empty(), "{:?}", map.diags);
    }

    #[test]
    fn filter_subtree_suppresses_depth_diagnostics() {
        let lib = compile_depth();
        // Partial content inside <filter> is legal → no depth diagnostics.
        let text = r#"<filter xmlns="urn:ietf:params:xml:ns:netconf:base:1.0">
  <server xmlns="urn:d">
    <iface>
      <name>x</name>
    </iface>
  </server>
</filter>"#;
        let doc = parse(text).expect("parse");
        let map = map_doc(&doc, &lib);
        assert!(
            !map.diags
                .iter()
                .any(|d| d.code.starts_with("netconf_missing")),
            "{:?}",
            map.diags
        );
    }

    const MOD_VALUE: &str = r#"module v {
  yang-version 1.1;
  namespace "urn:v";
  prefix v;
  revision 2026-01-01;
  container box {
    leaf port { type uint16 { range "1..65535"; } }
    leaf name { type string { length "1..3"; } }
    leaf flag { type boolean; }
    leaf color { type enumeration { enum red; enum green; } }
  }
}"#;

    fn compile_value() -> Arc<Library> {
        let mut repo = Repository::new();
        repo.upsert("/v.yang", MOD_VALUE);
        repo.compile().library.expect("library")
    }

    #[test]
    fn flags_invalid_leaf_values() {
        let lib = compile_value();
        let text = r#"<box xmlns="urn:v">
  <port>99999</port>
  <name>toolong</name>
  <flag>yes</flag>
  <color>blue</color>
</box>"#;
        let doc = parse(text).expect("parse");
        let diags = value_diags(&doc, text, &lib);
        let bad: Vec<&InstDiag> = diags
            .iter()
            .filter(|d| d.code == "netconf_bad_value")
            .collect();
        assert_eq!(bad.len(), 4, "{:?}", diags);
        let joined: Vec<&str> = bad.iter().map(|d| d.message.as_str()).collect();
        assert!(
            joined.iter().any(|m| m.contains("out of range")),
            "{joined:?}"
        );
        assert!(joined.iter().any(|m| m.contains("length")), "{joined:?}");
        assert!(joined.iter().any(|m| m.contains("true")), "{joined:?}");
        assert!(joined.iter().any(|m| m.contains("one of")), "{joined:?}");
    }

    #[test]
    fn valid_leaf_values_produce_no_value_diagnostics() {
        let lib = compile_value();
        let text = r#"<box xmlns="urn:v">
  <port>8080</port>
  <name>ok</name>
  <flag>true</flag>
  <color>red</color>
</box>"#;
        let doc = parse(text).expect("parse");
        let diags = value_diags(&doc, text, &lib);
        assert!(
            !diags.iter().any(|d| d.code == "netconf_bad_value"),
            "{:?}",
            diags
        );
    }

    const MOD_LEAFLIST: &str = r#"module ll {
  yang-version 1.1;
  namespace "urn:ll";
  prefix ll;
  revision 2026-01-01;
  container box {
    leaf-list port { type uint16 { range "1..10"; } }
  }
}"#;

    fn compile_leaflist() -> Arc<Library> {
        let mut repo = Repository::new();
        repo.upsert("/ll.yang", MOD_LEAFLIST);
        repo.compile().library.expect("library")
    }

    #[test]
    fn leaf_list_entries_are_value_checked_per_element() {
        let lib = compile_leaflist();
        let text = r#"<box xmlns="urn:ll">
  <port>1</port>
  <port>20</port>
</box>"#;
        let doc = parse(text).expect("parse");
        let diags = value_diags(&doc, text, &lib);
        let bad: Vec<&InstDiag> = diags
            .iter()
            .filter(|d| d.code == "netconf_bad_value")
            .collect();
        assert_eq!(bad.len(), 1, "{:?}", diags);
        assert!(bad[0].message.contains("20"), "{:?}", bad[0]);
    }

    #[test]
    fn identityref_values_checked_semantically() {
        let src = r#"module iv {
  yang-version 1.1;
  namespace "urn:iv";
  prefix iv;
  revision 2026-01-01;
  identity base;
  identity child { base base; }
  identity other;
  container c {
    leaf ref { type identityref { base base; } }
  }
}"#;
        let mut repo = Repository::new();
        repo.upsert("/iv.yang", src);
        let lib = repo.compile().library.expect("library");

        // Derived identity → no value diagnostic. The value prefix is an XML
        // namespace prefix (RFC 7950 §9.10.3), so it is declared here even
        // though it matches the module's YANG prefix.
        let text = r#"<c xmlns="urn:iv" xmlns:iv="urn:iv"><ref>iv:child</ref></c>"#;
        let doc = parse(text).expect("parse");
        let diags = value_diags(&doc, text, &lib);
        assert!(
            !diags.iter().any(|d| d.code == "netconf_bad_value"),
            "{:?}",
            diags
        );
        // Not derived from `base`.
        let text = r#"<c xmlns="urn:iv" xmlns:iv="urn:iv"><ref>iv:other</ref></c>"#;
        let doc = parse(text).expect("parse");
        let diags = value_diags(&doc, text, &lib);
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("not `base` or derived")),
            "{:?}",
            diags
        );
        // Unknown identity.
        let text = r#"<c xmlns="urn:iv" xmlns:iv="urn:iv"><ref>iv:nope</ref></c>"#;
        let doc = parse(text).expect("parse");
        let diags = value_diags(&doc, text, &lib);
        assert!(
            diags.iter().any(|d| d.message.contains("unknown identity")),
            "{:?}",
            diags
        );
    }
}
