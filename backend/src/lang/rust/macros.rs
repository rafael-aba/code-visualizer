//! Code inside macros. The grammar sees `join!(a(), b())` as loose tokens, so
//! its contents are parsed again as ordinary code. Each gets a copy of the file
//! that is blank apart from the macro, so positions come out the same.

use crate::lang::named;
use tree_sitter::{Node, Parser, Tree};

/// Contents that are not expressions, or not worth reading.
const SKIP: &[&str] = &[
    "matches", "assert_matches", "info", "debug", "warn", "error", "trace", "event", "span",
    "info_span", "debug_span", "table", "joinable", "allow_tables_to_appear_in_same_query", "cfg",
    "cfg_if", "macro_rules", "lazy_static", "thread_local", "concat", "include_str", "env",
    "stringify", "select", "bitflags", "quote", "html", "println", "eprintln", "assert",
    "assert_eq", "assert_ne", "debug_assert", "todo", "unimplemented", "unreachable",
];

pub fn name<'s>(src: &'s str, n: Node) -> &'s str {
    let m = n.child_by_field_name("macro");
    let t = m.and_then(|m| m.utf8_text(src.as_bytes()).ok()).unwrap_or("");
    t.rsplit("::").next().unwrap_or(t)
}

pub fn tokens<'a>(n: Node<'a>) -> Option<Node<'a>> {
    named(n).into_iter().find(|c| c.kind() == "token_tree")
}

/// Parsed contents of every macro in a tree, by where its tokens start.
pub fn parse(parser: &mut Parser, src: &str, root: Node, out: &mut Vec<(usize, Tree)>) {
    if src.len() > 400_000 {
        return;
    }
    visit(parser, src, root, out, 0);
}

fn visit(parser: &mut Parser, src: &str, n: Node, out: &mut Vec<(usize, Tree)>, depth: usize) {
    if n.kind() == "macro_invocation" {
        let name = name(src, n);
        let Some(tt) = tokens(n) else { return };
        if !SKIP.contains(&name) && depth < 4 {
            for t in contents(parser, src, tt, name == "json") {
                visit(parser, src, t.root_node(), out, depth + 1);
                out.push((tt.start_byte(), t));
            }
        }
        return;
    }
    for c in named(n) {
        visit(parser, src, c, out, depth);
    }
}

fn contents(parser: &mut Parser, src: &str, tt: Node, json: bool) -> Vec<Tree> {
    let range = tt.byte_range();
    if let Some(t) = attempt(parser, src, range.clone(), json) {
        return vec![t];
    }
    // `db_run! { conn: mysql { ... } postgres { ... } }`: blocks with labels
    let blocks = named(tt).into_iter().filter(|c| {
        c.kind() == "token_tree" && src.as_bytes().get(c.start_byte()) == Some(&b'{')
    });
    blocks.filter_map(|b| attempt(parser, src, b.byte_range(), false)).collect()
}

fn attempt(parser: &mut Parser, src: &str, range: std::ops::Range<usize>, json: bool) -> Option<Tree> {
    let bytes = src.as_bytes();
    let open = *bytes.get(range.start)?;
    let mut buf: Vec<u8> =
        bytes[..range.end].iter().map(|b| if *b == b'\n' { b'\n' } else { b' ' }).collect();
    buf[range.clone()].copy_from_slice(&bytes[range.clone()]);
    let head: &[u8] = if open == b'{' { b"fn m()" } else { b"fn m(){x" };
    if open == b'[' {
        buf[range.start] = b'(';
        buf[range.end - 1] = b')';
    }
    if json {
        json_to_tuples(&mut buf[range.start + 1..range.end - 1]);
    }
    // Put the wrapper on some line before it that is long enough.
    let at = (0..range.start.checked_sub(head.len())? + 1)
        .rev()
        .find(|i| buf[*i..*i + head.len()].iter().all(|b| *b == b' '))?;
    buf[at..at + head.len()].copy_from_slice(head);
    if open != b'{' {
        buf.push(b'}');
    }
    let text = String::from_utf8(buf).ok()?;
    let t = parser.parse(&text, None)?;
    (!t.root_node().has_error()).then_some(t)
}

/// `{ "a": f(x) }` -> `( "a", f(x) )`
fn json_to_tuples(b: &mut [u8]) {
    let (mut in_str, mut after_str) = (false, false);
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' if in_str => i += 1,
            b'"' => {
                in_str = !in_str;
                after_str = !in_str;
            }
            _ if in_str => {}
            b'{' => b[i] = b'(',
            b'}' => b[i] = b')',
            b':' if after_str && b.get(i + 1) != Some(&b':') => {
                b[i] = b',';
                after_str = false;
            }
            c if c.is_ascii_whitespace() => {}
            _ => after_str = false,
        }
        i += 1;
    }
}

/// The body of a tree made by `attempt`.
pub fn body<'a>(t: &'a Tree) -> Option<Node<'a>> {
    t.root_node().named_child(0)?.child_by_field_name("body")
}

/// The expressions between a macro's parentheses.
pub fn arguments<'a>(t: &'a Tree) -> Vec<Node<'a>> {
    let call = body(t).and_then(|b| b.named_child(0));
    let call = call.and_then(|c| if c.kind() == "expression_statement" { c.named_child(0) } else { Some(c) });
    call.filter(|c| c.kind() == "call_expression")
        .and_then(|c| c.child_by_field_name("arguments"))
        .map(named)
        .unwrap_or_default()
}
