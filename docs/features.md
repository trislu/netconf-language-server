# LSP Features

> **Overview & index.** What the language server does, how to read the
> per-feature docs, and where every supported feature is documented. Each
> feature lives in [`docs/features/`](features/README.md) as its own `.md` with
> two clearly separated views:
>
> - **For users** — what it does, when it kicks in, usage and limitations.
> - **For developers** — implementation files, coupling, and tests.
>
> Users can stop at the user view (or the
> [extension README](../clients/vscode/README.md)); only maintainers need the
> developer view, plus [`architecture.md`](architecture.md) (D1–D31 decision
> log), [`serving-large-trees.md`](serving-large-trees.md) (catalog + closure +
> reference-index model), and [`design-ideas.md`](design-ideas.md) (unstable
> ideas).

Two feature families are served by one process, routed per document:

- **YANG authoring** — `*.yang` modules: highlight, folding, formatting,
  diagnostics, goto/hover, find-references/rename, completion.
- **NETCONF instance documents** — `.xml` NETCONF envelopes/payloads and
  RFC 7951 JSON: detection, read (goto/hover/diagnostics), write (templates +
  completion), leaf value validation.

## Feature index

### YANG authoring

| Feature | Doc | User / developer |
| --- | --- | --- |
| Semantic tokens (highlight) | [01-yang-highlight.md](features/01-yang-highlight.md) | both |
| Folding & formatting | [02-yang-fold-and-format.md](features/02-yang-fold-and-format.md) | both |
| Diagnostics | [03-yang-diagnostics.md](features/03-yang-diagnostics.md) | both |
| Go-to-definition & hover | [04-yang-goto-and-hover.md](features/04-yang-goto-and-hover.md) | both |
| Find references & rename (whole-tree) | [05-yang-find-references-rename.md](features/05-yang-find-references-rename.md) | both |
| Completion | [06-yang-completion.md](features/06-yang-completion.md) | both |

### NETCONF instance documents

| Feature | Doc | User / developer |
| --- | --- | --- |
| Read: detection · goto · hover · diagnostics | [07-netconf-instances-read.md](features/07-netconf-instances-read.md) | both |
| Write: templates & completion | [08-netconf-write.md](features/08-netconf-write.md) | both |
| Leaf value validation | [09-value-validation.md](features/09-value-validation.md) | both |

### Extension surface

| Feature | Doc | User / developer |
| --- | --- | --- |
| Commands & settings | [10-commands-and-settings.md](features/10-commands-and-settings.md) | both |

## Status & cross-cutting limits

- Per-feature limitations are listed under each doc's **user** view.
- Not implemented (cross-cutting): `leafref` value *chasing* and fully-semantic
  `instance-identifier`; NETCONF envelope goto-modeling; quick-fixes /
  code actions / comment-out; automatic re-scan when files change on disk
  outside the editor; incremental repository compile; out-of-workspace include
  dirs; multiple workspace folders (planned — see
  [multi-root-workspaces.md](multi-root-workspaces.md)).
- `.yin` (XML) input is out of scope; YANG compile happens through `yrepo`
  (see [`architecture.md`](architecture.md) §14).

## Examples

Hand-test everything against the `examples/` folder:

`examples/` is numbered by feature, matching the feature index above. Each
directory is one feature; the `.yang` files inside are named after their
module, as YANG convention expects. Open `examples/` as the workspace and try
the feature the directory names.

| Directory | Module | Feature |
| --- | --- | --- |
| `000_interfaces/` | `example-ietf-interfaces.yang` | shared target schema |
| `001_highlight/` | `example-highlight.yang` | every token class the highlighter distinguishes |
| `002_fold/` | `example-fold.yang` | nested blocks to fold |
| `003_format/` | `example-format.yang` | badly formatted on purpose; run Format Document |
| `004_diagnostics/` | `example-diagnostics.yang` | three planted problems (import, unknown type, duplicate) |
| `005_goto_and_hover/` | `example-goto.yang` | typedef chain, `uses`, cross-file augment |
| `006_references_and_rename/` | `example-references.yang` | one typedef with several uses |
| `007_completion/` | `example-completion.yang` | typedefs, builtins and identities to complete |
| `008_instance_read/` | `example-instance.yang`, `instance-read.xml` | instance read: goto, hover, diagnostics |
| `009_instance_write/` | `instance-write.xml` | instance write: templates and completion |
| `010_value_validation/` | `value-validation.xml`, `.json` | wrong values, XML and RFC 7951 |
| `012_vendor_schema_node_id/` | `example-schema-node-id.yang` | vendor `schema-node-id` |
| `013_vendor_statement_path/` | `example-statement-path.yang` | vendor `statement-path` |
| `014_vendor_statement_map/` | `example-statement-map.yang` | vendor `statement-map` |
| `015_vendor_script_path/` | `example-script-path.yang`, `.tl` | a script normalizing a one-based path |
| `016_vendor_script_map/` | `example-script-map.yang`, `.tl` | a script normalizing a structural spelling |

`examples/.vscode/settings.json` declares all five vendor examples, so opening
`examples/` as the workspace makes them resolve without further setup.

## Status & cross-cutting limits

- Per-feature limitations are listed under each doc's **user** view.
- Not implemented (cross-cutting): `leafref` value *chasing* and fully-semantic
  `instance-identifier`; NETCONF envelope goto-modeling; quick-fixes /
  code actions / comment-out; automatic re-scan when files change on disk
  outside the editor; incremental repository compile; out-of-workspace include
  dirs; multiple workspace folders (planned — see
  [multi-root-workspaces.md](multi-root-workspaces.md)).
- `.yin` (XML) input is out of scope; YANG compile happens through `yrepo`
  (see [`architecture.md`](architecture.md) §14).

## Examples

Hand-test everything against the `examples/` folder:

`examples/` is numbered by feature, matching the feature index above.
`000_ietf_interfaces.yang` is the shared target schema every other module
imports; open each file alone to try the one feature it names.

| Files | Feature |
| --- | --- |
| `001_highlight.yang` | every token class the highlighter distinguishes |
| `002_fold.yang` | nested blocks to fold |
| `003_format.yang` | badly formatted on purpose; run Format Document |
| `004_diagnostics.yang` | three planted problems (import, unknown type, duplicate) |
| `005_goto_and_hover.yang` | typedef chain, `uses`, cross-file augment |
| `006_references_and_rename.yang` | one typedef with several uses |
| `007_completion.yang` | typedefs, builtins and identities to complete |
| `008_instance_read.yang` + `008_instance_read.xml` | instance read: goto, hover, diagnostics |
| `009_instance_write.xml` | instance write: templates and completion |
| `010_value_validation.xml`, `011_value_validation.json` | wrong values, XML and RFC 7951 |
| `012_vendor_schema_node_id.yang` … `016_vendor_script_map.tl` | vendor extension declarations: the three target forms and the two script examples |
