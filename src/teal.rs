//! Teal script host (D33, phase 3).
//!
//! A vendor whose argument is not one of the three canonical forms declares a
//! `script` instead; the script normalizes the vendor spelling into a target.
//! Scripts are Teal: the server embeds the compiler (`src/teal/tl.lua`) and
//! runs it in a **trusted** Lua state to produce Lua source, which a separate
//! **sandboxed** state then loads (no `os`, `io`, `package` or `debug`).
//!
//! This slice owns the compile step and its diagnostics. The sandboxed
//! `normalize` call and the resolver wiring are the next slice, so the entry
//! points are not called from the server yet.

// The host is complete and tested; the resolver wiring consumes it in the next
// slice, so the entry points have no caller yet.
#![allow(dead_code)]

use yrepo::Statement;

const TL_LUA: &str = include_str!("teal/tl.lua");

/// One error the Teal compiler reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompileError {
    /// 1-based source line, when the compiler reports one.
    pub(crate) line: Option<i64>,
    pub(crate) message: String,
}

/// Compile a Teal script to Lua source, or return the compiler's diagnostics.
pub(crate) fn compile(source: &str) -> Result<String, Vec<CompileError>> {
    let lua = mlua::Lua::new();
    let fail = |err: mlua::Error| {
        vec![CompileError {
            line: None,
            message: err.to_string(),
        }]
    };
    let tl: mlua::Table = lua.load(TL_LUA).set_name("tl").eval().map_err(fail)?;
    // Type-check with `keep_going`, so collected syntax errors land in the
    // result table. `init_env(false)` is the Teal (not Lua) environment, and
    // the `.tl` filename keeps the parse-language heuristic on Teal.
    let init_env: mlua::Function = tl.get("init_env").map_err(fail)?;
    let env: mlua::Table = init_env.call(false).map_err(fail)?;
    env.set("keep_going", true).map_err(fail)?;
    let check: mlua::Function = tl.get("check_string").map_err(fail)?;
    // `check_string` returns the result table for syntax errors but *raises*
    // the first type error, so call it through `pcall`.
    let pcall: mlua::Function = lua.globals().get("pcall").map_err(fail)?;
    let (ok, value): (bool, mlua::Value) = pcall
        .call((check, source, env, "script.tl"))
        .map_err(fail)?;
    if !ok {
        return Err(vec![CompileError {
            line: None,
            message: value
                .to_string()
                .unwrap_or_else(|_| "type error".to_string()),
        }]);
    }
    let Some(result) = value.as_table() else {
        return Err(vec![CompileError {
            line: None,
            message: "Teal compiler returned no result".to_string(),
        }]);
    };
    let empty = |field: &str| {
        result
            .get::<mlua::Table>(field)
            .map(|errors| errors.raw_len() == 0)
            .unwrap_or(true)
    };
    if let (Ok(ast), true, true) = (
        result.get::<mlua::Table>("ast"),
        empty("syntax_errors"),
        empty("type_errors"),
    ) {
        let generate: mlua::Function = tl.get("generate").map_err(fail)?;
        let code: String = generate.call((ast, mlua::Value::Nil)).map_err(fail)?;
        return Ok(code);
    }
    Err(collect_errors(result.clone()))
}

fn collect_errors(result: mlua::Table) -> Vec<CompileError> {
    let mut out = Vec::new();
    for field in ["syntax_errors", "type_errors"] {
        let Ok(errors) = result.get::<mlua::Table>(field) else {
            continue;
        };
        for error in errors.sequence_values::<mlua::Table>().flatten() {
            let message = error
                .get::<String>("msg")
                .unwrap_or_else(|_| "Teal compile error".to_string());
            let line = error.get::<i64>("y").ok();
            out.push(CompileError { line, message });
        }
    }
    if out.is_empty() {
        out.push(CompileError {
            line: None,
            message: "Teal compiler produced no code".to_string(),
        });
    }
    out
}

/// A target a script returned: a selector (scope + steps) or a semantic
/// `nodeid`. One script call may return several.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Selector { scope: String, steps: Vec<Step> },
    NodeId(String),
}

/// One selector step: a named statement, or a keyword plus its 0-based index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    Name(String),
    Keyword { keyword: String, index: usize },
}

/// Instruction budget for one script call (in VM instructions).
const INSTRUCTION_BUDGET: u64 = 5_000_000;
/// The hook fires every this many instructions and counts one tick.
const TICK: u32 = 50_000;
/// Sandbox memory cap.
const MEMORY_BUDGET: usize = 64 * 1024 * 1024;
/// Cap on the targets one call may return (§6.3).
const TARGET_CAP: usize = 64;

/// Compile a Teal script and run its `normalize` against one statement.
///
/// The compiled Lua runs in a **sandboxed** state: only the table, string, math
/// and utf8 libraries, a memory cap and an instruction budget; no `os`, `io`,
/// `package` or `debug`. A script returns `{ version = 1, normalize = f }`,
/// where `f(ctx)` returns a list of targets or nil.
pub(crate) fn normalize(
    script: &str,
    statement: &Statement,
    module: &str,
    source: &str,
) -> Result<Vec<Target>, Vec<String>> {
    let code = compile(script).map_err(format_errors)?;
    normalize_lua(&code, statement, module, source)
}

fn format_errors(errors: Vec<CompileError>) -> Vec<String> {
    errors
        .into_iter()
        .map(|error| match error.line {
            Some(line) => format!("line {line}: {}", error.message),
            None => error.message,
        })
        .collect()
}

/// Run an already-compiled script (its Lua source) against one statement.
pub(crate) fn normalize_lua(
    code: &str,
    statement: &Statement,
    module: &str,
    source: &str,
) -> Result<Vec<Target>, Vec<String>> {
    let message = |err: mlua::Error| vec![err.to_string()];
    let lua = mlua::Lua::new_with(
        mlua::StdLib::TABLE | mlua::StdLib::STRING | mlua::StdLib::MATH | mlua::StdLib::UTF8,
        mlua::LuaOptions::default(),
    )
    .map_err(message)?;
    let _ = lua.set_memory_limit(MEMORY_BUDGET);
    let ticks = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let budget = INSTRUCTION_BUDGET / u64::from(TICK);
    let counter = ticks.clone();
    lua.set_hook(
        mlua::HookTriggers::new().every_nth_instruction(TICK),
        move |_lua, _debug| {
            counter.set(counter.get() + 1);
            if counter.get() > budget {
                Err(mlua::Error::runtime(
                    "script exceeded its instruction budget",
                ))
            } else {
                Ok(mlua::VmState::Continue)
            }
        },
    );

    let module_table: mlua::Table = lua
        .load(code)
        .set_name("script.tl")
        .eval()
        .map_err(message)?;
    let version: i64 = module_table.get("version").unwrap_or(0);
    if version != 1 {
        return Err(vec![format!(
            "unsupported script version {version} (expected 1)"
        )]);
    }
    let normalize: mlua::Function = module_table.get("normalize").map_err(message)?;
    let ctx = build_ctx(&lua, statement, module, source).map_err(message)?;
    let result: mlua::Value = normalize.call(ctx).map_err(message)?;
    parse_targets(result)
}

/// The `Ctx` a script receives: the annotated statement, the declaring module,
/// `slice(a, b)` and `resolve_abs(path)`.
fn build_ctx(
    lua: &mlua::Lua,
    statement: &Statement,
    module: &str,
    source: &str,
) -> mlua::Result<mlua::Table> {
    let ctx = lua.create_table()?;
    ctx.set("module", module)?;
    ctx.set("statement", statement_value(lua, statement, source)?)?;
    let text = source.to_string();
    ctx.set(
        "slice",
        lua.create_function(move |_, (start, end): (usize, usize)| {
            let start = start.min(text.len());
            let end = end.min(text.len()).max(start);
            Ok(text[start..end].to_string())
        })?,
    )?;
    // Semantic lookups need the compiled library, which the resolver wiring
    // passes in; until then a script sees no resolved node.
    ctx.set(
        "resolve_abs",
        lua.create_function(|_, _path: String| Ok(mlua::Value::Nil))?,
    )?;
    Ok(ctx)
}

fn statement_value(
    lua: &mlua::Lua,
    statement: &Statement,
    source: &str,
) -> mlua::Result<mlua::Table> {
    let value = lua.create_table()?;
    let keyword = statement
        .keyword
        .as_ref()
        .map(|range| &source[range.clone()])
        .unwrap_or("");
    value.set("keyword", keyword)?;
    if let Some(arg) = statement.arg.as_ref() {
        value.set("arg", arg.logical.clone())?;
    }
    let range = lua.create_table()?;
    range.set("start", statement.range.start)?;
    range.set("end", statement.range.end)?;
    value.set("range", range)?;
    let children = lua.create_table()?;
    for (index, child) in statement.children.iter().enumerate() {
        children.set(index + 1, statement_value(lua, child, source)?)?;
    }
    value.set("children", children)?;
    Ok(value)
}

fn parse_targets(value: mlua::Value) -> Result<Vec<Target>, Vec<String>> {
    if value.is_nil() {
        return Ok(Vec::new());
    }
    let Some(table) = value.as_table() else {
        return Err(vec![
            "normalize must return a table of targets or nil".to_string(),
        ]);
    };
    if table.raw_len() > TARGET_CAP {
        return Err(vec![format!(
            "script returned more than {TARGET_CAP} targets"
        )]);
    }
    let bad = |what: &str| vec![what.to_string()];
    let mut targets = Vec::new();
    for entry in table.sequence_values::<mlua::Table>() {
        let entry = entry.map_err(|error| vec![error.to_string()])?;
        if let Ok(nodeid) = entry.get::<String>("nodeid") {
            targets.push(Target::NodeId(nodeid));
            continue;
        }
        let scope: String = entry
            .get("scope")
            .map_err(|_| bad("selector target needs a scope"))?;
        let steps_table: mlua::Table = entry
            .get("steps")
            .map_err(|_| bad("selector target needs steps"))?;
        let mut steps = Vec::new();
        for step in steps_table.sequence_values::<mlua::Table>() {
            let step = step.map_err(|error| vec![error.to_string()])?;
            if let Ok(name) = step.get::<String>("name") {
                steps.push(Step::Name(name));
            } else if let Ok(keyword) = step.get::<String>("keyword") {
                let index: i64 = step.get("index").unwrap_or(0);
                steps.push(Step::Keyword {
                    keyword,
                    index: index.max(0) as usize,
                });
            } else {
                return Err(bad("step needs a name or a keyword"));
            }
        }
        targets.push(Target::Selector { scope, steps });
    }
    Ok(targets)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = r#"
local function normalize(ctx: any): any
    return {
        { scope = "if", steps = { { name = "interfaces" }, { name = "interface" } } },
    }
end

return { version = 1, normalize = normalize }
"#;

    #[test]
    fn compiles_a_teal_script_to_lua() {
        let code = compile(SCRIPT).expect("compiles");
        assert!(code.contains("function"), "{code}");
        assert!(code.contains("version"), "{code}");
        assert!(
            !code.contains("normalize(ctx: any)"),
            "types are gone: {code}"
        );
    }

    #[test]
    fn reports_a_type_error() {
        let errors = compile("local x: number = \"nope\"\nreturn x").expect_err("type error");
        assert!(!errors.is_empty(), "{errors:?}");
        assert!(errors.iter().any(|e| !e.message.is_empty()), "{errors:?}");
    }

    #[test]
    fn reports_a_syntax_error() {
        let errors = compile("local x = ").expect_err("syntax error");
        assert!(!errors.is_empty(), "{errors:?}");
    }

    /// The annotated extension statement and the document that holds it.
    fn annotated() -> (String, Statement) {
        let source = "module m { namespace \"urn:m\"; prefix m; vnd:annotate \"2\"; }";
        let mut repo = yrepo::Repository::new();
        repo.upsert("/m.yang", source);
        let _ = repo.compile();
        let root = repo.statement("/m.yang").expect("root");
        let extension = root
            .children
            .iter()
            .find(|child| {
                child
                    .keyword
                    .as_ref()
                    .map(|range| &source[range.clone()])
                    .is_some_and(|keyword| keyword.contains(':'))
            })
            .expect("extension statement")
            .clone();
        (source.to_string(), extension)
    }

    #[test]
    fn normalize_runs_a_script_and_parses_targets() {
        let (source, statement) = annotated();
        let script = r#"
local function normalize(ctx: any): any
    return {
        { scope = "if", steps = { { name = "interfaces" }, { keyword = "must", index = 1 } } },
        { nodeid = "/sys:system/sys:user" },
    }
end

return { version = 1, normalize = normalize }
"#;
        let targets = normalize(script, &statement, "m", &source).expect("runs");
        assert_eq!(
            targets,
            vec![
                Target::Selector {
                    scope: "if".to_string(),
                    steps: vec![
                        Step::Name("interfaces".to_string()),
                        Step::Keyword {
                            keyword: "must".to_string(),
                            index: 1
                        },
                    ],
                },
                Target::NodeId("/sys:system/sys:user".to_string()),
            ]
        );
    }

    #[test]
    fn normalize_accepts_a_nil_result() {
        let (source, statement) = annotated();
        let script = "return { version = 1, normalize = function(ctx: any): any return nil end }";
        assert!(
            normalize(script, &statement, "m", &source)
                .expect("runs")
                .is_empty()
        );
    }

    #[test]
    fn normalize_caps_the_target_count() {
        let (source, statement) = annotated();
        let script = r#"
local function normalize(ctx: any): any
    local targets: {any} = {}
    for i = 1, 65 do
        targets[i] = { scope = "if", steps = {} }
    end
    return targets
end

return { version = 1, normalize = normalize }
"#;
        let errors = normalize(script, &statement, "m", &source).expect_err("over the cap");
        assert!(
            errors.iter().any(|error| error.contains("more than 64")),
            "{errors:?}"
        );
    }

    /// The `d:annotate` statement in an example module, parsed at `url`.
    fn example_statement(source: &str, url: &str) -> Statement {
        let mut repo = yrepo::Repository::new();
        repo.upsert(url, source);
        let _ = repo.compile();
        let root = repo.statement(url).expect("root");
        root.preorder()
            .find(|child| {
                child.keyword.as_ref().map(|range| &source[range.clone()]) == Some("d:annotate")
            })
            .expect("example statement")
            .clone()
    }

    #[test]
    fn example_path_script_normalizes_a_one_based_path() {
        let source =
            include_str!("../examples/015_vendor_script_path/example-script-path.yang").to_string();
        let statement = example_statement(&source, "/example-script-path.yang");
        let script = include_str!("../examples/015_vendor_script_path/example-script-path.tl");
        let targets = normalize(script, &statement, "example-script-path", &source).expect("runs");
        assert_eq!(
            targets,
            vec![Target::Selector {
                scope: "if".to_string(),
                steps: vec![
                    Step::Name("interfaces".to_string()),
                    Step::Name("interface".to_string()),
                    Step::Name("name".to_string()),
                    Step::Keyword {
                        keyword: "type".to_string(),
                        index: 0
                    },
                ],
            }]
        );
    }

    #[test]
    fn example_map_script_normalizes_a_structural_spelling() {
        let source =
            include_str!("../examples/016_vendor_script_map/example-script-map.yang").to_string();
        let statement = example_statement(&source, "/example-script-map.yang");
        let script = include_str!("../examples/016_vendor_script_map/example-script-map.tl");
        let targets = normalize(script, &statement, "example-script-map", &source).expect("runs");
        assert_eq!(
            targets,
            vec![Target::Selector {
                scope: "if".to_string(),
                steps: vec![
                    Step::Name("interfaces".to_string()),
                    Step::Name("interface".to_string()),
                    Step::Name("name".to_string()),
                    Step::Keyword {
                        keyword: "type".to_string(),
                        index: 0
                    },
                ],
            }]
        );
    }

    #[test]
    fn normalize_stops_a_looping_script() {
        let (source, statement) = annotated();
        let script = r#"
local function normalize(ctx: any): any
    while true do end
end

return { version = 1, normalize = normalize }
"#;
        let errors = normalize(script, &statement, "m", &source).expect_err("budget stops it");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("instruction budget")),
            "{errors:?}"
        );
    }
}
