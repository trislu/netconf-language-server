# Vendor extensions — declaration, targeting and scripting

> Status: **design settled, implementation staged** (2026-12-09). §7 splits the
> work into three phases with exit criteria. Phase 1 landed on 2026-12-09 and
> phase 2 on 2026-12-10 (declarations, the three target forms, completion,
> diagnostics, goto and hover), and phase 3's script host now compiles a
> declared `.tl` at configuration time and runs it from a use site through the
> same resolver, with compile errors shown on the script's `.tl` URI; script
> runs are memoized and a `**/*.tl` watcher recompiles the declarations.
>
> The problem statement, the industry survey and the reasoning that led here are
> in the workspace `development.md` chapter "2026-12-09 improvement". This
> document records the decisions, the contract each phase must honour, and what
> is deliberately out of scope.

## 0. TL;DR

- The server supports an extension **if and only if** its argument is one of
  three target forms: `schema-node-id` (semantic), `statement-path` or
  `statement-map` (syntactic).
- A declaration says which form the argument is. All three canonical forms need
  no code from the vendor.
- A **script** only normalizes: it turns a vendor spelling into one of those
  three forms. It never produces LSP output.
- An extension whose argument is something else has no editor meaning. The build
  owns it.
- The parser rewrite stays, because a `statement-map` body is a statement tree
  and today it is opaque text.

## 1. Problem

### 1.1 The gate: three target forms

An extension means something to the build, not to the editor. What the editor
can act on is the thing the extension points at. That gives one gate, and the
gate is the argument:

| form | level | target |
| --- | --- | --- |
| `schema-node-id` | semantic | one node of the effective schema tree |
| `statement-path` | syntactic | one statement |
| `statement-map` | syntactic | one or more statements, matched by structure |

An extension whose argument encodes something else — an opcode, a byte blob, an
XPath expression, a JSON document — is outside all three. The server does not
guess: it offers no argument-level capability for it, and a build-time plugin
(pyang-style) handles the semantics.

### 1.2 What the server does with a target

Four capabilities, all of them on the target and none of them on the payload:

1. **complete** the argument while it is typed;
2. **goto** from the argument to the target's definition, and for a map, from
   each matched level;
3. **hover** the target from the argument;
4. **diagnose** an argument that resolves to nothing.

A map yields several targets, so goto answers with several locations; that is
what `textDocument/definition` is for, and no new request method is needed.

A `schema-node-id` is a path, so its argument answers per segment exactly as a
standard `augment`/`deviation`/`leafref` `path` argument does: the node an
ancestor segment names, or the `import` binding a segment's prefix names,
answers for that segment. Only the last segment is the declared target, so a
caret on an ancestor never reports the target node.

Two things the server deliberately does not do:

- **read the payload.** A map's payload and an annotated statement's extra
  substatements are the vendor's business. The server matches selector levels
  and navigates; it never interprets what the vendor wrote there.
- **change the effective tree.** A vendor `deviate`-like statement is a semantic
  annotation for the editor and a build input for the compiler. The editor does
  not apply it.

### 1.3 What the gate does not cover

The gate applies to the argument, not to the statement. Classification of the
extension's own head, folding, formatting and hover to its `extension`
definition are grammar facts about any statement: they apply whether or not the
argument is one of the three forms. Gating those too would drop colour from every
vendor statement in a corpus, which is a regression, not a boundary.

### 1.4 Terms

| term | meaning |
| --- | --- |
| annotation | a vendor extension statement whose argument names something existing |
| declaration | the `netconf.vendorExtensions` entry that names the form of an argument |
| target | the schema node or statement an annotation resolves to |
| semantic annotation | the target is a schema node |
| syntactic annotation | the target is a statement |
| schema-node-id | an absolute schema path, RFC 7950's own concept |
| statement path | an absolute, linear selector over statements |
| statement map | a structural selector over named statements |
| payload | whatever the vendor writes under a target, or in a map place that is not a step |
| normalization | turning a vendor spelling into a target |
| script | a Teal function that performs normalization |

## 2. Constraints in the current code

These are the facts the design has to work with. They are verified against the
tree, not assumed.

### 2.1 A vendor-extension body is opaque text

`tree-sitter-yang` parses an extension usage as `unknown_stmt`: a `prefix:name`
head, one optional argument, then `;` or a `_brace_balanced` body
(`tree-sitter-yang/grammar.js:1517`). `_brace_balanced` is a raw token, and
`tests/035_vendor_extension.rs` pins that decision.

Three consequences:

- a `statement-map` body cannot be represented at all — there is no child
  statement to match, no range, no token;
- `vnd:semantic-annotate "/if:interfaces/if:interface" {}` hands the server a
  path string and nothing else, which is enough for that form;
- inside a body the token stream is one `_no_braces` token, classified `Other`,
  so highlight paints nothing useful there.

### 2.2 The token stream is parse output

`collect_tokens` walks the CST (`yrepo/src/syntax.rs:1025`); it skips `MISSING`
nodes and zero-width `ERROR` leaves, then reports whatever the grammar
recognised. The token stream is therefore a function of tree-sitter's recovery
decisions, and highlight drifts while a file is being edited.

A scanner decouples the two: the token stream stops depending on parse state,
and recovery stops being visible as dropped colour. The parser rewrite is also
what makes a `statement-map` body readable at all (§2.1).

### 2.3 The compiled tree has no annotation channel

`SchemaNode` has a fixed field set (`yrepo/src/schema.rs:74`); nothing carries
extension or annotation data. A target is therefore resolved on demand from the
statement tree and the compiled `Library`, and nothing is stored per node. That
keeps the design free of an annotation store, and it means an annotation never
survives a reload of the schema it points into.

### 2.4 Path arguments have three dispatch sites

Behaviour for a path argument is selected on `StatementKind` at exactly three
places:

| site | kinds |
| --- | --- |
| `src/goto.rs:429`, `src/goto.rs:442` | `augment`, `deviation` |
| `src/hover.rs:346`, `src/hover.rs:351` | `augment`, `deviation` |
| `src/completion.rs:101` | `path`, `augment`, `deviation` |

The path itself is resolved by `Library::resolve_abs_schema_node_id(module,
path)`, where `module` is the module that *writes* the statement. Prefix
resolution therefore already follows the declaring module, which is exactly what
a vendor delta module needs.

This is the whole cost of the semantic form: replace three kind matches with one
predicate, and feed the predicate from configuration. The two syntactic forms
have no such site; their resolver walks the statement tree, which is new code.

### 2.5 Serving model and release matrix

- The server syncs the **open closure** only: the open buffers plus the on-disk
  modules reachable through their imports and includes
  ([architecture.md §6.1](architecture.md#61-who-gets-upserted--the-open-closure)).
  A vendor delta module that no open buffer imports is not parsed, so nothing in
  this document can report on it.
- Compile runs on the request path under `concurrency_level(1)`. A script that
  loops forever would freeze the server, not one request.
- The release matrix builds six native targets. The crate graph already compiles
  C — tree-sitter's runtime everywhere, `mimalloc` on Linux — and the Linux jobs
  install `musl-tools`. A vendored Lua adds one more C dependency to a pipeline
  that already carries them.

## 3. Decisions

### 3.1 D32 — the declaration names a form, or a normalizer

`netconf.vendorExtensions` maps `<module>:<extension>` to either `argument`
(the vendor already writes one of the three forms) or `script` (the vendor's
spelling needs normalization). The two are mutually exclusive. A `statement-map`
entry adds one field, `steps`, naming the symbols that introduce a step; there is
nothing else: no effect, no title, no payload schema (§4).

Rejected alternatives:

- **one script per vendor, always** — forces code execution wherever a vendor
  extension appears, for arguments that are already a path;
- **per-vendor tables inside the server** — we do not have the vendor list, and
  each addition would need a release;
- **client-side handling** — the extension cannot see the compiled library.

### 3.2 D33 — a script only normalizes

The script turns a vendor spelling into a target and stops there. It does not
produce tokens, hover text, diagnostics or paths for the server to consume; those
come from the resolved target (§1.2). That is why the host can be small: the
contract is one function returning a list of targets (§6.3).

The host is `mlua` with vendored Lua 5.4 and an embedded `tl` compiler, in the
same binary the VSIX and the Zed extension ship. Rejected: an external process
(a protocol and a lifecycle for a function returning a few strings), LuaJIT
(build surface for no need), a WASM host (a bigger runtime than the payload).

### 3.3 D34 — three forms; the map is the multi-target one

`statement-path` and `statement-map` are two spellings of the same selector IR: a
sequence of steps, each naming a statement by name or by keyword and ordinal. The
path spells N steps linearly, yields one target, and may use an ordinal. The map
spells N branches structurally, yields one target per branch that carries
payload, and uses names only (§5.3).

Both are syntactic. Neither replaces `schema-node-id`, which is a YANG concept
and resolves through the compiled tree, not through source statements.

### 3.4 The parser rewrite is part of this decision

A `statement-map` body must parse into statements: the step symbols with their
name arguments, and the extension statements that carry the payload. Today an
`unknown` body is `_brace_balanced` raw text (§2.1), so the map form cannot be
read at all, and a script that normalizes a structured body cannot see it either.

That is the parser rewrite (yrepo D21), studied in
[`parser-recovery-feasibility.md`](parser-recovery-feasibility.md). Two of its
acceptance criteria change for this document: `ParsedDoc` parity is required
**except inside `Unknown` bodies**, and the token stream must stop depending on
parse state so colour does not drift during an edit.

## 4. The declaration

### 4.1 Schema

```jsonc
"netconf.vendorExtensions": [
  { "module": "eve-ext",   "extension": "annotate",       "argument": "schema-node-id" },
  { "module": "alice-ext", "extension": "annotate",       "argument": "statement-path" },
  { "module": "bob-ext",   "extension": "annotate-scope", "argument": "statement-map",
    "steps": [ "bob-ext:annotate-stmt" ] },
  { "module": "dave-ext",  "extension": "annotate",       "script": "plugins/dave.tl" }
]
```

| field | values | meaning |
| --- | --- | --- |
| `module` | module name | the module that *defines* the extension |
| `extension` | identifier | the extension's name, without a prefix |
| `argument` | `schema-node-id`, `statement-path`, `statement-map` | the argument already is that form |
| `steps` | list of `<module>:<extension>` | only for `statement-map`; the symbols that introduce a step |
| `script` | path from the workspace root | normalization is needed |

The list form is the canonical one: the settings UI renders it as one row per
declaration, `argument` as a dropdown, and every field carries its own
description, so a user never has to read a schema to fill it in. The
**NETCONF: Declare a Vendor Extension** command walks the same four fields and
writes the item, which is the shortest path for a new declaration. A map form
keyed `<module>:<extension>` is accepted as an equivalent shorthand (the key is
the defining module and the extension name joined by `:`), for settings written
before the list form existed.

Exactly one of `argument` and `script` is present. Anything else is a
configuration problem (§4.3). `steps` appears only with `statement-map` and
names the step symbols by module, the same way an entry names its own module
(§5.3).

`module` names the **defining module**, not a prefix. A prefix is document
scoped: `vnd:annotate` means one module in one file and possibly another module
in the next. Naming the module makes one entry mean one definition. For a
definition written in a submodule, the parent module is the name.

### 4.2 Matching a declaration to a use site

At a use site `p:name`, the server resolves `p` through the use-site module's
imports to module `M`, then looks up `M:name`. The module's own prefix resolves
to the module itself.

Three cases match nothing:

- `p` is not imported: the existing `unresolved-prefix` diagnostic stands;
- `name` is not declared anywhere: the argument gets no capability, and nothing
  else changes;
- the entry names a module that does not define the extension: the entry is
  inert, reported once at configuration time (§4.3), never per document.

### 4.3 Configuration problems

Configuration has no document, so its problems cannot be document diagnostics.
One `window/showMessage` warning, emitted when configuration is read, lists
every problem in it:

- an entry with both `argument` and `script`, or with neither;
- an unknown field or an unknown `argument` value;
- `steps` on an entry whose `argument` is not `statement-map`, or a `steps` entry
  whose module does not define that symbol;
- a `script` path outside the workspace root;
- an entry for a module that does not define the named extension.

A declaration never changes how a built-in statement is handled. The keyword
table is consulted first, and only a `prefix:name` use site whose prefix resolves
to the declared module consults the configuration.

### 4.4 What a resolved target enables

Nothing beyond §1.2. The four capabilities run against two resolvers. A
schema-node-id reuses the path scanner and
`Library::resolve_abs_schema_node_id`. The two syntactic forms share one selector
resolver, because a path and a map compile to the same selector (§5).

## 5. Target forms

One semantic form and two syntactic ones. Both syntactic spellings compile to the
same **selector**: a scope plus a sequence of steps, each step naming one
statement. The path is the linear spelling of that selector; the map is the
structural one; a script returns the selector directly (§6.3).

A step names a statement in one of two ways:

| step | matches |
| --- | --- |
| `name` | a statement whose argument is that text |
| `keyword` + `index` | the N-th sibling with that keyword |

Which one a statement takes follows from its argument:

| the statement's argument | examples | how a step names it |
| --- | --- | --- |
| names the statement itself | `container interfaces`, `typedef foo`, `leaf name` | the name |
| names something else | `type string`, `must "count(../a) > 0"`, `augment "/if:x"` | `keyword` + `index` |
| absent | `input`, `output` | `keyword` + `index` |

Two rules follow from that table:

- a `name` step selects only a statement that names itself: `string` never means
  the `type` statement, and `count(../a) > 0` never means the `must`;
- the other two kinds are selected by keyword and ordinal.

Matching an expression by its text is deliberately absent. The value of a
double-quoted argument depends on its layout — RFC 7950 §6.1.3 strips the
indentation of continuation lines against the opening quote's column — so
`count(a)` and `count( a )` are different strings, and an annotation could not
match a target without copying its whitespace. Expression identity is not
something a text comparison can establish.

A map accepts only the first row. Its steps are names and nothing else (§5.3), so
the two kinds below it are out of its reach.

The only escape is a name that is ambiguous, which a path may then disambiguate:
a module-level `typedef foo` and `container foo` are legal, and neither could be
reached otherwise. A position that contradicts the table — a `container[0]` where
`container interfaces` is unambiguous — is an error that points at the name to
use.

### 5.1 Schema-node-id — semantic

```yang
module vnd-model {
  import system { prefix sys; }
  import aaa { prefix aaa; }
  import vendor { prefix vnd; }

  vnd:semantic-annotate "/sys:system/aaa:user/aaa:password" {
    vnd:encrypt-algorithm "aes-256-gcm";
  }
}
```

The argument is an absolute `schema-node-id`, resolved from the declaring
module's prefix map, so a vendor delta module targets a standard module it
imports. Predicates are stripped segment-wise, as
`resolve_abs_schema_node_id` already does, and `+`-concatenated strings are
tolerated because `src/pathref.rs` reads the raw argument. Hover and goto read
the same segments, so they answer for the segment under the caret (§1.2).

This is the only form that needs no new resolver. It also names a node, never a
statement.

### 5.2 Statement path — syntactic, one target

A statement path walks the statement tree and can stop at **any** statement,
including the statement that defines a schema node:

```yang
// every segment carries its prefix
vnd:statement-annotate "/if:interfaces/if:interface/if:must[0]" {}

// the same target, with a prefix only where the module changes
vnd:statement-annotate "/if:interfaces/if:interface/must[0]" {}
```

The path is absolute and starts with `/`. Its first segment names the module
whose body it walks, resolved through the declaring module's imports — the same
rule `augment` follows. Every segment may carry a prefix; a segment without one
keeps the module of the segment before it, which is why both lines above name the
same statement.

A segment that is not a keyword names a statement that names itself, by its
argument: `interfaces` selects the `container interfaces`. A segment that is a
YANG keyword selects by keyword instead, which is the only way to reach `must`,
`augment` or `type`; when a name collides with a keyword, the keyword wins. An
`[N]` suffix picks the N-th match among siblings under the same rule, counting
from 0. Unlike a schema-node predicate, `[N]` selects no data instance.

For a node written directly in the module, a statement path and a schema-node-id
can spell the same text. The declaration picks the resolver, and the two part
company as soon as the schema is derived: a schema-node-id resolves through the
effective tree, so a grouping-born node resolves at its `uses` site, while a
statement path resolves through the statements as written, so the same node
resolves inside the `grouping`.

The spelling has no braces on purpose: RFC 7950 §6.1.3 excludes `{` and `}` from
an unquoted string, so a braced root would force every argument into quotes. Both
arguments above are legal unquoted.

### 5.3 Statement map — syntactic, several targets

A map spells the selector structurally, and one statement carries several
targets at once. It needs two symbols, because the module and the steps are
different things: the root's argument is a **prefix**, a step's argument is a
**name**.

```yang
module bob-delta {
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
}
```

Its declaration lists the step symbol (§4.1):

```jsonc
{ "bob-ext:annotate-scope": { "argument": "statement-map", "steps": [ "bob-ext:annotate-stmt" ] } }
```

Four rules:

1. **The root argument is a prefix**, resolved through the declaring module's
   imports. An unresolvable prefix is the ordinary `unresolved-prefix`
   diagnostic. The prefix forces the import to exist, so the dependency on that
   module is visible to any tool that reads the header.
2. **A child whose symbol is listed in `steps` is a step; anything else is
   payload.** A step's argument is a name, and only a name: the map walks named
   statements. The whole map walks one module's source, so a step never changes
   module.
3. **A level with payload is a target; a level with only steps is a waypoint.**
   The two inner statements above are targets; the two outer ones are waypoints.
4. **A name that matches two siblings is an error**, never a guess, and a map has
   no position to fall back on. Two statements can share a name when they live in
   different namespaces, such as a `typedef` and a `container`; the path form
   reaches either one (§5.2), the map reaches neither.

Standard statements are deliberately not steps. A body containing `container
interfaces` would be read as a real `container` statement by every tool that
parses the module, including this one after the parser phase, and by pyang or
libyang; a vendor symbol reads as an annotation and collides with nothing.

A map stops at statements that name themselves. A `must`, a `type`, an `augment`,
an `input`: none of them names itself, so a map cannot reach any of them. That is
deliberate. A position would carry the fragility of §5.4 into a form that
multiplies it at every level, and the annotations would look stable while quietly
pointing at the wrong statement after an edit.

The single positional reference survives in the path form (§5.2), where one
hand-written statement can afford it. A vendor who wants one inside a structural
listing is asking YANG for something its grammar does not offer: the limit
belongs to how the module was written, not to what this server can resolve.

### 5.4 Identity is the shared weakness

A name is the only stable handle, and not every statement has one. A path falls
back to a keyword and an ordinal, which moves when a sibling is inserted above it.
A map has no fallback and stops at named statements. Nothing identifies an
expression by its text (§5), so a rewritten `must` is reachable only through its
position.

Every route has the same rule: an ambiguous target is an error, never a guess.

### 5.5 Self-reference is a warning

A syntactic annotation whose root module is the declaring module is reported as
a warning: annotating your own statements with your own extension is the same as
putting the payload inline, one resolution step further away. The server says so
once per site and otherwise behaves normally.

The semantic form gets no such warning. Inline placement is equally available
there, but a path into the schema cannot silently match itself, so the noise is
not worth it.

## 6. Normalization by script

### 6.1 What a script is for

A vendor whose argument is not one of the three forms, but can be *computed* from
the statement, gets a script. The script reads the statement and returns a form
plus selectors; everything after that is the shared machinery of §5. A vendor
whose argument already is one of the three forms needs no script, and that is the
common case: a schema-node-id is a YANG concept, and this document publishes the
two syntactic spellings. §6.4 and §6.5 work through two vendor spellings that do
need one.

### 6.2 Runtime and sandbox

- `mlua` with the `vendored` feature (Lua 5.4), compiled into the server binary.
- The server ships `netconf.d.tl`, which declares `Ctx`, `Statement`, `Target`
  and `Step`. The host loads it into the compiler state, so a script is
  type-checked against the host surface before it runs, and a type error lands on
  the script's URI like any other compile error (§6.7).
- Scripts come only from `netconf.vendorExtensions.<key>.script`, resolved
  against the workspace root. There is no auto-discovery: opening a repository
  never executes code from it. A path outside the workspace root, an absolute
  path, or a `..` segment is rejected (§4.3).
- The script state has no `io`, `os`, `package` or `debug`. `require` is provided
  by the host and resolves only inside the script's directory. `load` stays,
  because the host instantiates the compiled chunk with it, and it inherits the
  budget.
- A VM instruction budget runs per call and per compile. PUC Lua has no memory
  ceiling, so the output caps in §6.3 bound the result, not the intermediate
  allocation; that residual risk is recorded in §10.

**Shipping the compiler.** The `tl` compiler is self-hosted, and its release is
Lua source, not a per-platform binary. That fixes four things:

- **Vendored from the rock, not fetched and not a submodule.**
  `scripts/vendor-teal.sh` downloads the pinned LuaRocks rock
  (`tl-<version>-1.src.rock`), verifies its checksum, and extracts the compiled
  `.lua` modules plus the LICENSE into `src/teal/`. The rock is the right
  artifact: the tag tarball carries `.tl` sources, and rebuilding those means
  compiling the Teal compiler with a Teal compiler. The extracted files are
  committed, so a build is offline and reproducible and the binary carries one
  fixed compiler version; upgrading is a normal dependency bump with a CHANGELOG
  line. The version is therefore stated by this repository, not resolved at build
  time: the script holds the one pinned version and writes the same string into
  the generated module table, so `--version` can report it.
- **Library subset only.** The rock also pulls `argparse` for its CLI, `lfs` for
  file discovery, and `compat53` for older Lua. None of them belongs in the
  server. The vendored set is the compiler library, and phase 3 must confirm that
  set loads without touching the filesystem; a module-level `require("lfs")`
  would get a stub, not a dependency.
- **Embedded, not on disk.** The modules are pulled in with `include_str!` and
  served by the host's `require` from a generated module-name → source table, so
  the compiler never reads a file and `package.loaded` keeps its once-only
  semantics.
- **A second, trusted state.** The compiler runs in its own Lua state, not in the
  sandbox. Teal compiles to Lua *source*, so the two states exchange text rather
  than objects: the trusted state turns `.tl` into Lua source, and the sandboxed
  state loads that text under the budget of §6.3. The sandbox therefore keeps no
  `io`, `os` or `package`, and the compiler does not have to be trimmed to fit
  it.
- **Lazy.** The compiler state is created only when a configured script ends in
  `.tl`. A workspace without scripts pays nothing, so startup is unchanged for
  everyone else. The first compilation of the compiler's own modules costs one
  parse of a few hundred kilobytes of Lua, once per process.

The binary grows by the size of those sources, a few hundred kilobytes, and the
vendored LICENSE ships beside them.

No role in this chain needs a Lua toolchain. An end user gets the compiler inside
the server binary, which is what the VSIX and the Zed package carry. A plugin
author gets compile and type errors from the server on the script's own URI, and
phase 3 exposes the same step as `--check-script <file>` so a script can be
checked outside an editor. A server developer needs `curl`, `unzip` and
`sha256sum` only when re-vendoring, because a rock is a zip archive.

`tl` itself would not help anybody *run* a script: it is a compiler, not a host.
A script's `Ctx` and `Statement` come from this server, so there is nothing to
load them from outside it. Running a script means running the server, or a test
that hands a statement to `normalize` and prints the targets.

The embedding itself is `include_str!`, not a release step: each module's source
becomes a `&'static str` in the binary's read-only data at compile time, on
whatever machine runs `cargo build`. The vendoring script writes the module table
next to the files, so the list of modules is generated once and committed with
them. CI only builds and packages; it never downloads Teal, which is what keeps
an offline build working.

### 6.3 The contract

A script returns a list of targets. Each target is either a selector — a scope
plus steps, the shape §5 describes — or a `nodeid` for a semantic annotation.

```lua
local function normalize(ctx: Ctx): {Target}?
  return {
    {
      scope = "if",
      steps = {
        { name = "interfaces" },
        { name = "interface" },
        { keyword = "must", index = 1 },
      },
    },
  }
end

return { version = 1, normalize = normalize }
```

`ctx.statement` is the annotated statement. Every node in it carries four
fields: `keyword` (the head text — `bob:annotate-stmt` for an extension,
`list` for a standard statement), `arg` (the logical argument, dequoted and
`+`-joined, or nil), `range`, and `children`. A script matches on `keyword`, not
on `kind`: a standard statement's kind is its keyword, but every extension
statement reports the same grammar node type.

Beside the statement, `ctx` carries the declaring module name,
`ctx.slice(a, b)` for source text, and `ctx.resolve_abs(path)` for a library
lookup.

A script returns either step form, and which one it uses follows from what the
vendor wrote. A syntax that names the statement yields `name`. A syntax that
carries a position yields `keyword` + `index`: `dave:must 2` becomes
`{ keyword = "must", index = 1 }`.

What a script cannot do is turn an expression into an ordinal. It sees one
statement, not the target module, so counting siblings would be a guess — and
§5 does not offer text matching for an expression at all. The remaining failure
mode is quiet: a stale `index` points at whatever moved into the slot after an
edit, which is why §5.4 states it.
Caps: 64 targets, 8 KB per step list, 64 KB per call. An over-cap result is
truncated once and logged, never silently accepted. A script that returns nil
annotates nothing, which is the right answer for a statement it does not
understand.

### 6.4 Example: one-based ordinals

Alice writes the canonical path but counts siblings from 1:

```yang
module alice-delta {
  import ietf-interfaces { prefix if; }
  import alice-ext { prefix alice; }

  alice:annotate "/if:interfaces/if:interface/must[1]" {
    alice:severity "critical";
  }
}
```

Her declaration points at a script:

```jsonc
{ "alice-ext:annotate": { "script": "plugins/alice.tl" } }
```

The normalization splits her path into a scope and steps, and turns each
one-based ordinal into the zero-based `index` of §5.

```lua
local function step(seg: string): Step
  local word, n = seg:match("^(.-)%[(%d+)%]$")
  if word and n then
    return { keyword = word, index = assert(tonumber(n)) - 1 }
  end
  return { name = seg:match("^[^:]+:(.+)$") or seg }
end

local function normalize(ctx: Ctx): {Target}?
  local arg = ctx.statement.arg
  if not arg then return nil end
  local segs: {string} = {}
  for seg in arg:gmatch("[^/]+") do
    table.insert(segs, seg)
  end
  if #segs == 0 then return nil end
  local scope, first = segs[1]:match("^([^:]+):(.+)$")
  if not scope or not first then return nil end
  local steps: {Step} = { { name = first } }
  for i = 2, #segs do
    table.insert(steps, step(segs[i]))
  end
  return { { scope = scope, steps = steps } }
end

return { version = 1, normalize = normalize }
```

The result is `scope = "if"` with steps `interfaces`, `interface`,
`must[index = 0]`, which the resolver of §5 turns into the statement the vendor
meant. The script reads only the argument text, so it works without the parser
phase.

### 6.5 Example: a positional step

Dave's syntax carries the ordinal as a one-based number:

```yang
module dave-delta {
  import ietf-interfaces { prefix if; }
  import dave-ext { prefix dave; }

  dave:annotate "if" {
    dave:at "interfaces" {
      dave:at "interface" {
        dave:must 2 { dave:tag "critical"; }
      }
    }
  }
}
```

His declaration:

```jsonc
{ "dave-ext:annotate": { "script": "plugins/dave.tl" } }
```

He cannot declare this as `statement-map`. A map step is a name, and `must` does
not name itself (§5); his syntax writes the position as a number instead, which
is the one thing a map never carries (§5.3).

The script walks the tree and appends a step per level, converting his one-based
number to the zero-based `index` of §5:

```lua
local AT = "dave-ext:at"
local MUST = "dave-ext:must"

local function normalize(ctx: Ctx): {Target}?
  local scope = ctx.statement.arg
  if not scope then return nil end
  local targets: {Target} = {}
  local steps: {Step} = {}

  local function walk(node: Statement)
    local payload = false
    for _, child in ipairs(node.children) do
      local step: Step? = nil
      if child.keyword == AT and child.arg then
        step = { name = child.arg }
      elseif child.keyword == MUST and child.arg then
        local n = tonumber(child.arg)
        if n then
          step = { keyword = "must", index = n - 1 }
        end
      end
      if step then
        table.insert(steps, step)
        walk(child)
        table.remove(steps)
      else
        payload = true
      end
    end
    if payload then
      local copy: {Step} = {}
      for i = 1, #steps do copy[i] = steps[i] end
      table.insert(targets, { scope = scope, steps = copy })
    end
  end

  walk(ctx.statement)
  return targets
end

return { version = 1, normalize = normalize }
```

The result is one target: scope `if`, steps `interfaces`, `interface`,
`must[index = 1]` — the second `must`, because `[N]` counts from 0 (§5.2).

Teal earns its place here: `tonumber` returns `number?`, so the `index`
arithmetic only compiles after the guard.

This script reads `ctx.statement.children`, so it waits for the parser phase
(§3.4). Alice's script in §6.4 reads only the argument text, which an extension
statement carries today, and works without it.

### 6.6 When a script runs

```mermaid
flowchart TD
    edit[didOpen / didChange] --> gen[generation + 1]
    req[hover / goto / completion / diagnostics] --> fresh{snapshot current?}
    fresh -->|yes| use[use cached targets]
    fresh -->|no| compile[compile: Library + diagnostics]
    compile --> walk[walk statements that have a declaration]
    walk --> kind{declaration kind}
    kind -->|argument| form[form from configuration]
    kind -->|script| hit{result cached for this generation?}
    hit -->|yes| form
    hit -->|no| tl[compile the .tl once per content hash]
    tl --> call[normalize: one call per site]
    call --> form
    form --> resolve[resolve: schema-node-id or selector]
    resolve --> use
    use --> answer[completion / goto / hover / diagnostic]
```

Three things follow from the placement.

**Scripts run inside compile, not inside a request.** A request that lands on a
current snapshot never touches a script. The compile itself is lazy: an edit only
bumps the generation, and the next request that needs the library pays for it
([architecture.md §6.1](architecture.md#61-who-gets-upserted--the-open-closure)).

**Two caches sit in the way.** The snapshot is keyed by generation (§6.7), and a
script result by script hash plus generation. Any edit therefore re-runs every
script's `normalize`, which is the cheap part, while the Teal compile, keyed by
content hash alone, runs once.

**The per-site cost is one call.** A `normalize` that walks a handful of
children is a handful of table operations. As an estimate, a few hundred sites
add a few milliseconds to a compile that already spends hundreds of milliseconds
on a corpus of a few thousand files (`yrepo` `examples/perf`, its documented
baseline). The Teal compile is the larger fixed cost, and it scales with the
number of scripts, not with the number of sites.

The worst case is bounded rather than predicted: the instruction budget caps one
call and a whole compile, and the server serialises messages, so the budget is
also a latency ceiling for the server as a whole. That is why it must stay small
(a few million instructions) and why §10 lists a runaway script as the top risk.

One optimisation is available and not required: a script that never calls
`ctx.resolve_abs` depends on the statement text alone, so its result could be
cached across generations. The host can record whether `resolve_abs` was called
during a run and key that result accordingly. Phase 3 does not need it; it needs
a counter on the budget hook to measure where the time goes.

### 6.7 Diagnostics, caching and failure

- A Teal compile error or a runtime error is pushed to the script's own URI, with
  its own ranges. This is the one deliberate exception to pull-only diagnostics
  (LS D7); the client watches the script directory through
  `workspace/didChangeWatchedFiles`, dynamically registered in phase 3.
- Results are cached per (script path, script content hash, library generation),
  so an edited script takes effect without a restart and an unrelated keystroke
  does not re-run it.
- A script that throws, exceeds the budget or returns an unusable shape is
  disabled for the session, reported once on its own URI, and stops affecting
  YANG documents. Everything else keeps working.

## 7. Phases and exit criteria

| phase | deliverable | exit criteria |
| --- | --- | --- |
| 1. parser | `yrepo` scanner + recursive descent in place of `syntax.rs`; extension bodies parse as statements; the grammar is used as an A/B oracle during the flip and removed once the gate passes | feasibility §4 in full, with item 1 amended to "identical except inside `Unknown` bodies"; highlight baseline with zero uncovered words (re-blessed: the six words the grammar could not tokenize are now coloured, nothing loses colour); no whole-file collapse; `examples/inspect` and `scripts/audit.sh` show no regression |
| 2. forms | `netconf.vendorExtensions`; both resolvers; the self-reference warning | a declared `schema-node-id` argument gets completion, goto, hover and a missing-target diagnostic; `statement-path` and `statement-map` resolve to their statements; an undeclared or non-conforming extension keeps its grammar-level presentation and gains nothing else |
| 3. scripts | mlua + vendored Lua 5.4 + embedded `tl`; settings-only paths; sandbox and budget; `.tl` diagnostics; caching | one vendor extension whose argument is not a canonical form normalizes through Teal and resolves to the same targets; a looping script is stopped instead of freezing the server; six targets still build |

Phase boundaries are release boundaries. Phase 1 ships as a `yrepo` minor; phases
2 and 3 each ship as a language-server minor with its own CHANGELOG entry.

## 8. Compatibility and release notes

`yrepo` (phase 1, minor):

- `ParsedDoc` gains children under an `Unknown` statement, and the token stream
  gains real tokens inside those bodies. Both are visible to consumers; neither
  breaks the API.
- `Statement::range` and the terminator conventions are unchanged, so
  format/fold/highlight keep their contracts.

Language server (phase 2 and 3, minor each):

- new configuration keys, no new request method, one dynamically registered file
  watcher; the `.tl` push diagnostics of §6.7 are the one deliberate deviation
  from D7;
- users see colour inside extension bodies after phase 1, path completion for
  declared extensions after phase 2, and normalized vendor spellings after
  phase 3. All three belong in the CHANGELOG.

## 9. Deferred

- Include directories and extra closure roots, which would make a vendor delta
  module visible without anyone importing it (D5's deferred item).
- RFC 7952 `md:annotation` definitions: data-instance metadata, a different
  surface from schema-side annotations.
- XPath in `must` and `when`; not modelled today and not needed by this design.
- Teal editing support inside `.tl`: completion, hover and goto in a script are a
  Teal language server's job, not this one's. This server reports compile and
  type errors on the script URI and stops there; a third-party Teal extension
  covers the rest of the authoring experience.
- Step debugging a script. The sandbox exposes no `debug` library, so there is no
  breakpoint or single-step mode; the available tools are the diagnostic on the
  script URI, the log, and a test that feeds a statement through `normalize`.

## 10. Risks

| risk | mitigation |
| --- | --- |
| A script freezes the server | instruction budget; the server serialises messages, so a hung call stalls everything — the hook is the only stop |
| A script allocates without looping | no memory ceiling in PUC Lua; output caps bound the result, not the intermediate allocation; fail closed and document it |
| A map step name matches two siblings | a map has no ordinal: report an error rather than pick one |
| Configuration drifts from the YANG it describes | entries are validated once at configuration time, never per document |
| Vendor delta modules stay invisible | the open-closure rule is documented (§2.5); include directories are the deferred fix |
| Teal compiler version drift | pin the embedded `tl` version and treat it as part of the dependency set |
| Cross-repo coupling | phase 1 ships as a yrepo release before phase 2 starts |

## 11. Decision trail

| question | answer |
| --- | --- |
| what the server supports | only three target forms; everything else is build-time |
| what is gated | the argument, never the statement's own presentation |
| schema-node-id handling | declaration only; the resolver already exists |
| syntactic handling | `statement-path` for one target, `statement-map` for several |
| expression identity | never matched by text; a statement that names nothing is reached by ordinal |
| statement path root | absolute `/`; every segment may carry a prefix, and a missing one is inherited |
| map shape | a declared pair: the root's argument is a prefix, a step's argument is a name |
| map steps | the symbols listed in the declaration; everything else is payload |
| map reach | named statements only; a path or a script covers the rest |
| vendor spellings | Teal normalization into a target |
| script output | a list of targets, each a selector or a `nodeid`; never LSP output |
| effective-tree effects | out of the server; the build applies them |
| self-reference | a warning for syntactic forms only |
| parser location | inside `yrepo`, replacing `syntax.rs` |
| parser acceptance | feasibility §4 in full plus a byte-identical highlight baseline |
