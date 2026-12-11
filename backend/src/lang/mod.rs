pub mod csharp;
pub mod go;
pub mod python;
pub mod rust;

use crate::ir::Program;
use crate::project::Project;
use tree_sitter::Node;

pub fn analyze(project: &Project, out: &mut Program) {
    python::analyze(project, out);
    go::analyze(project, out);
    csharp::analyze(project, out);
    rust::analyze(project, out);
}

pub fn named<'a>(n: Node<'a>) -> Vec<Node<'a>> {
    let mut c = n.walk();
    n.named_children(&mut c).filter(|x| x.kind() != "comment").collect()
}

/// Source on one line, cut to a readable length.
pub fn one_line(src: &str) -> String {
    let t: String = src.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() > 180 { t.chars().take(179).chain(['…']).collect() } else { t }
}

/// Method names too common to guess a target from the name alone.
pub const GENERIC: &[&str] = &[
    "get", "set", "add", "update", "delete", "remove", "list", "all", "first", "filter", "save",
    "find", "execute", "run", "close", "open", "read", "write", "send", "append", "extend", "pop",
    "keys", "values", "items", "copy", "dict", "json", "format", "join", "split", "strip", "encode",
    "decode", "start", "stop", "commit", "rollback", "refresh", "count", "index", "insert", "sort",
    "exists", "query", "connect", "disconnect", "info", "debug", "error", "warning", "exception",
    "log", "process", "handle", "validate", "replace", "clear", "flush", "submit", "result", "wait",
    "string", "marshal", "unmarshal", "reset", "create", "print", "printf", "println",
];
