//! Document formatting (`textDocument/formatting`), full-document `TextEdit`.
//!
//! Strategy (D14): **regenerate from the statement tree + splice comments**.
//! Each statement is printed as `indent keyword [argument] ;` / block form;
//! comment spans come from `Repository::comments` and are re-inserted at the
//! indentation of the block they belong to (never deleted).
//!
//! Argument text is always taken from the **raw source** (`arg.range`), never
//! the dequoted `logical`, so quotes, `+`-concatenations and multi-line
//! strings are preserved verbatim (see `docs/architecture.md` §8.2).

use std::ops::Range;

use ropey::Rope;
use yrepo::{Comment, Statement};

fn indent_of(depth: usize, width: u32) -> String {
    if width == 0 {
        return String::new();
    }
    " ".repeat(depth * width as usize)
}

fn slice(rope: &Rope, range: Range<usize>) -> String {
    rope.get_byte_slice(range)
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// Emit one comment at `indent`.
///
/// `prev_end` is where the previously emitted item ends in the source. A
/// comment that shared a line with that item (a trailing `// note`) is appended
/// to the emitted line, so the reformat does not push it onto a line of its own
/// and the document keeps its line count.
fn emit_comment(
    out: &mut Vec<String>,
    rope: &Rope,
    comment: &Comment,
    indent: &str,
    prev_end: usize,
) {
    let inline = !out.is_empty()
        && prev_end > 0
        && rope.byte_to_line(prev_end) == rope.byte_to_line(comment.range.start);
    for (i, line) in comment.text.split('\n').enumerate() {
        if i > 0 {
            out.push(line.to_owned());
        } else if inline {
            if let Some(last) = out.last_mut() {
                if !last.is_empty() {
                    last.push(' ');
                }
                last.push_str(line);
            }
        } else {
            out.push(format!("{indent}{line}"));
        }
    }
}

/// How many blank source lines separate two offsets, each ending or starting an
/// item of its own.
///
/// The reformatter prints every statement on its own line, so the blank lines
/// that group statements are the only part of the author's layout left to keep.
/// Counting them keeps that grouping, and with it the document's line count.
fn blank_lines(rope: &Rope, prev_end: usize, next_start: usize) -> usize {
    if next_start <= prev_end || next_start > rope.len_bytes() {
        return 0;
    }
    let last = rope.byte_to_line(next_start);
    // Before the first item there is no line of content to exclude, so a blank
    // first line counts as part of the gap.
    let first = if prev_end == 0 {
        0
    } else {
        rope.byte_to_line(prev_end) + 1
    };
    if last <= first {
        return 0;
    }
    (first..last)
        .filter(|&line| rope.line(line).chars().all(char::is_whitespace))
        .count()
}

/// Push one empty line per blank source line between two items.
fn push_gap(out: &mut Vec<String>, rope: &Rope, prev_end: usize, next_start: usize) {
    for _ in 0..blank_lines(rope, prev_end, next_start) {
        out.push(String::new());
    }
}

/// Direct comments of `stmt`: start is inside its body but inside no child.
fn direct_comments<'c>(stmt: &Statement, comments: &'c [Comment]) -> Vec<&'c Comment> {
    let Some(body) = stmt.body() else {
        return vec![];
    };
    comments
        .iter()
        .filter(|c| {
            body.contains(&c.range.start)
                && !stmt
                    .children
                    .iter()
                    .any(|ch| ch.span().contains(&c.range.start))
        })
        .collect()
}

fn gen_stmt(
    out: &mut Vec<String>,
    rope: &Rope,
    stmt: &Statement,
    depth: usize,
    width: u32,
    comments: &[Comment],
) {
    let indent = indent_of(depth, width);
    let kw = stmt
        .keyword
        .as_ref()
        .map(|r| slice(rope, r.clone()))
        .unwrap_or_default();
    let arg_part = stmt
        .arg
        .as_ref()
        .map(|a| {
            let raw = slice(rope, a.range.clone());
            if raw.is_empty() {
                String::new()
            } else {
                format!(" {raw}")
            }
        })
        .unwrap_or_default();

    if !stmt.is_block() {
        out.push(format!("{indent}{kw}{arg_part};"));
        return;
    }

    let direct = direct_comments(stmt, comments);
    if stmt.children.is_empty() && direct.is_empty() {
        out.push(format!("{indent}{kw}{arg_part} {{ }}"));
        return;
    }

    out.push(format!("{indent}{kw}{arg_part} {{"));
    // The body's own bytes start after `{` and end before `}`: the gap before
    // the first child, between children and before the closing brace.
    let body = stmt.body().unwrap_or(0..0);
    let mut cursor = body.start;
    let mut ci = 0usize;
    let mut ki = 0usize;
    while ci < direct.len() || ki < stmt.children.len() {
        let cs = direct.get(ci).map(|c| c.range.start);
        let ks = stmt.children.get(ki).map(|c| c.span().start);
        match (cs, ks) {
            // Comment sits before the next child: emit it first.
            (Some(cs), Some(ks)) if cs < ks => {
                push_gap(out, rope, cursor, cs);
                emit_comment(out, rope, direct[ci], &indent_of(depth + 1, width), cursor);
                cursor = direct[ci].range.end;
                ci += 1;
            }
            // Child comes next.
            (_, Some(_)) => {
                let child = &stmt.children[ki];
                push_gap(out, rope, cursor, child.span().start);
                ki += 1;
                gen_stmt(out, rope, child, depth + 1, width, comments);
                cursor = child.span().end;
            }
            // Only comments left.
            (Some(_), None) => {
                push_gap(out, rope, cursor, direct[ci].range.start);
                emit_comment(out, rope, direct[ci], &indent_of(depth + 1, width), cursor);
                cursor = direct[ci].range.end;
                ci += 1;
            }
            (None, None) => break,
        }
    }
    push_gap(out, rope, cursor, body.end);
    out.push(format!("{indent}}}"));
}

pub(crate) fn handle(
    rope: &Rope,
    root: Option<&Statement>,
    comments: &[Comment],
    width: u32,
) -> Option<String> {
    let root = root?;
    let mut out = Vec::new();

    // Comments before the root module statement.
    let root_start = root.span().start;
    let mut cursor = 0usize;
    for c in comments.iter().filter(|c| c.range.end <= root_start) {
        push_gap(&mut out, rope, cursor, c.range.start);
        emit_comment(&mut out, rope, c, "", cursor);
        cursor = c.range.end;
    }
    push_gap(&mut out, rope, cursor, root_start);

    gen_stmt(&mut out, rope, root, 0, width, comments);

    // Comments after the root statement.
    let root_end = root.span().end;
    let mut cursor = root_end;
    for c in comments.iter().filter(|c| c.range.start >= root_end) {
        push_gap(&mut out, rope, cursor, c.range.start);
        emit_comment(&mut out, rope, c, "", cursor);
        cursor = c.range.end;
    }

    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    if out.is_empty() {
        return Some(String::new());
    }
    Some(format!("{}\n", out.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrepo::Repository;

    /// Format `source` at width 2.
    fn formatted(source: &str) -> String {
        let mut repo = Repository::new();
        repo.upsert("/f.yang", source.to_string());
        let root = repo.statement("/f.yang").expect("root");
        let comments = repo.comments("/f.yang").unwrap_or(&[]);
        handle(&Rope::from_str(source), Some(root), comments, 2).expect("formatted")
    }

    #[test]
    fn blank_lines_are_kept() {
        // Already canonical apart from the blank lines, which group the
        // statements: after the first two, two before `container`, and one at
        // the start, middle and end of the container body.
        const SPACED: &str = "module m {\n  namespace \"urn:m\";\n\n  prefix m;\n\n\n  container top {\n\n    leaf a {\n      type string;\n    }\n\n  }\n\n}\n";
        assert_eq!(formatted(SPACED), SPACED);
    }

    #[test]
    fn a_trailing_comment_stays_on_its_line() {
        let source = "module m {\n  namespace \"urn:m\";\n  prefix m;\n  leaf a { type string; } // note\n}\n";
        let out = formatted(source);
        assert!(out.contains("  } // note\n"), "{out}");
        // module, namespace, prefix, leaf {, type, } // note, }
        assert_eq!(out.lines().count(), 7, "{out}");
    }

    #[test]
    fn gaps_before_the_module_and_between_comments_are_kept() {
        const HEADED: &str =
            "\n// header\n\nmodule m {\n  namespace \"urn:m\";\n\n  prefix m;\n}\n";
        assert_eq!(formatted(HEADED), HEADED);
    }
}
