//! Pulls table names out of SQL text. Deliberately a tolerant tokenizer rather
//! than a real parser: the strings come out of application code and are full of
//! placeholders, interpolation and dialect quirks.

use crate::ir::Op;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    /// Quoted identifier: never a keyword.
    Quoted(String),
    Sym(char),
}

fn tokenize(sql: &str) -> Vec<Tok> {
    let c: Vec<char> = sql.chars().collect();
    let (mut i, mut out) = (0, Vec::new());
    while i < c.len() {
        match c[i] {
            '-' if c.get(i + 1) == Some(&'-') => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
            '/' if c.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < c.len() && !(c[i] == '*' && c[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
            }
            '\'' => {
                i += 1;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                i += 1;
                out.push(Tok::Sym('\''));
            }
            q @ ('"' | '`' | '[') => {
                let close = if q == '[' { ']' } else { q };
                let start = i + 1;
                i = start;
                while i < c.len() && c[i] != close {
                    i += 1;
                }
                out.push(Tok::Quoted(c[start..i.min(c.len())].iter().collect()));
                i += 1;
            }
            // An interpolated value; may stand where an identifier would.
            '{' => {
                let start = i;
                let mut depth = 0;
                while i < c.len() {
                    match c[i] {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                    if depth == 0 {
                        break;
                    }
                }
                out.push(Tok::Quoted(c[start..i].iter().collect()));
            }
            ch if ch.is_alphanumeric() || ch == '_' || ch == '$' || ch == '#' || ch == '@' => {
                let start = i;
                while i < c.len() && (c[i].is_alphanumeric() || "_$#@".contains(c[i])) {
                    i += 1;
                }
                out.push(Tok::Word(c[start..i].iter().collect()));
            }
            ch if ch.is_whitespace() => i += 1,
            ch => {
                out.push(Tok::Sym(ch));
                i += 1;
            }
        }
    }
    out
}

pub fn looks_like_sql(s: &str) -> bool {
    let toks = tokenize(s);
    let word = |i: usize| match toks.get(i) {
        Some(Tok::Word(w)) => w.to_ascii_uppercase(),
        _ => String::new(),
    };
    let has = |k: &str| {
        toks.iter()
            .any(|t| matches!(t, Tok::Word(w) if w.eq_ignore_ascii_case(k)))
    };
    let first = match toks.first() {
        Some(Tok::Sym('(')) => word(1),
        _ => word(0),
    };
    match first.as_str() {
        "SELECT" => toks.len() > 1,
        "WITH" => has("AS") && (has("SELECT") || has("INSERT") || has("UPDATE") || has("DELETE")),
        "INSERT" | "REPLACE" | "MERGE" => has("INTO"),
        "UPDATE" => has("SET"),
        "DELETE" => has("FROM"),
        "TRUNCATE" => toks.len() > 1,
        _ => false,
    }
}

const STOP: &[&str] = &[
    "SELECT", "WHERE", "SET", "VALUES", "ON", "USING", "LATERAL", "ONLY", "UNNEST", "DUAL", "AS",
    "JOIN", "LEFT", "RIGHT", "INNER", "OUTER", "CROSS", "FULL", "NATURAL", "GROUP", "ORDER", "LIMIT",
    "RETURNING", "HAVING", "UNION", "EXCEPT", "INTERSECT", "DISTINCT", "SKIP", "NOWAIT", "OF", "FOR",
    "WINDOW", "OFFSET", "FETCH", "DEFAULT", "CASCADE", "CURRENT",
];

/// Reads a possibly schema-qualified name at `i`. Returns it and the next index.
fn read_name(t: &[Tok], mut i: usize) -> Option<(String, usize)> {
    let mut parts = Vec::new();
    loop {
        match t.get(i) {
            Some(Tok::Quoted(q)) => parts.push(q.clone()),
            Some(Tok::Word(w)) => {
                if parts.is_empty() && STOP.contains(&w.to_ascii_uppercase().as_str()) {
                    return None;
                }
                parts.push(w.clone());
            }
            _ => return None,
        }
        i += 1;
        if t.get(i) == Some(&Tok::Sym('.')) {
            i += 1;
        } else {
            break;
        }
    }
    Some((parts.join("."), i))
}

pub fn tables(sql: &str) -> Vec<(String, Op)> {
    let t = tokenize(sql);
    let kw = |i: usize| match t.get(i) {
        Some(Tok::Word(w)) => w.to_ascii_uppercase(),
        _ => String::new(),
    };

    // `name AS (` / `name (cols) AS (` after WITH or a comma: a CTE, not a table.
    let mut ctes = HashSet::new();
    if t.iter()
        .any(|x| matches!(x, Tok::Word(w) if w.eq_ignore_ascii_case("WITH")))
    {
        for i in 0..t.len() {
            if kw(i) != "AS" || i == 0 {
                continue;
            }
            let opens = t.get(i + 1) == Some(&Tok::Sym('('))
                || (kw(i + 1).ends_with("MATERIALIZED")
                    || (kw(i + 1) == "NOT" && kw(i + 2) == "MATERIALIZED"));
            if !opens {
                continue;
            }
            let mut j = i - 1;
            if t[j] == Tok::Sym(')') {
                while j > 0 && t[j] != Tok::Sym('(') {
                    j -= 1;
                }
                j = j.saturating_sub(1);
            }
            if let Tok::Word(w) | Tok::Quoted(w) = &t[j] {
                ctes.insert(w.to_lowercase());
            }
        }
    }

    // T-SQL writes through an alias: UPDATE u SET ... FROM Users u
    let mut aliases: Vec<(String, String)> = Vec::new();
    let mut out: Vec<(String, Op)> = Vec::new();
    let mut add = |name: String, op: Op| {
        let lower = name.to_lowercase();
        // temporary tables and table variables live only inside the statement
        let local = lower.starts_with('#') || lower.starts_with('@');
        let system = local || ["information_schema.", "pg_catalog.", "sys."].iter().any(|s| lower.starts_with(s))
            || matches!(lower.as_str(), "sqlite_master" | "sqlite_schema");
        if system || ctes.contains(&lower) || name.chars().all(|c| c.is_ascii_digit()) {
            return;
        }
        if !out.iter().any(|(n, o)| *n == name && *o == op) {
            out.push((name, op));
        }
    };

    // Depth at which a function such as EXTRACT( or TRIM( opened: FROM inside is
    // an argument separator.
    let mut fn_from: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < t.len() {
        match &t[i] {
            Tok::Sym('(') => {
                let f = if i > 0 { kw(i - 1) } else { String::new() };
                fn_from.push(matches!(
                    f.as_str(),
                    "EXTRACT" | "TRIM" | "SUBSTRING" | "OVERLAY" | "POSITION"
                ));
            }
            Tok::Sym(')') => {
                fn_from.pop();
            }
            Tok::Word(_) => {
                let k = kw(i);
                match k.as_str() {
                    "FROM" if fn_from.last() != Some(&true) => {
                        let prev = if i > 0 { kw(i - 1) } else { String::new() };
                        // IS DISTINCT FROM x
                        if prev == "DISTINCT" && i > 1 && matches!(kw(i - 2).as_str(), "IS" | "NOT")
                        {
                            i += 1;
                            continue;
                        }
                        let op = if prev == "DELETE" { Op::Write } else { Op::Read };
                        let mut j = i + 1;
                        loop {
                            while matches!(kw(j).as_str(), "ONLY" | "LATERAL") {
                                j += 1;
                            }
                            let Some((name, next)) = read_name(&t, j) else { break };
                            // a set-returning function, not a table
                            if t.get(next) != Some(&Tok::Sym('(')) {
                                add(name.clone(), op);
                            }
                            // skip alias, look for a comma
                            j = next;
                            if kw(j) == "AS" {
                                j += 1;
                            }
                            if let Some((a, after)) = alias(&t, j) {
                                aliases.push((a, name));
                                j = after;
                            }
                            if t.get(j) == Some(&Tok::Sym(',')) {
                                j += 1;
                            } else {
                                break;
                            }
                        }
                    }
                    "JOIN" => {
                        let mut j = i + 1;
                        while kw(j) == "LATERAL" {
                            j += 1;
                        }
                        if let Some((name, next)) = read_name(&t, j)
                            && t.get(next) != Some(&Tok::Sym('('))
                        {
                            add(name.clone(), Op::Read);
                            let at = if kw(next) == "AS" { next + 1 } else { next };
                            if let Some((a, _)) = alias(&t, at) {
                                aliases.push((a, name));
                            }
                        }
                    }
                    // DELETE u FROM Users u
                    "DELETE" if kw(i + 1) != "FROM" => {
                        if let Some((name, next)) = read_name(&t, i + 1)
                            && kw(next) == "FROM"
                        {
                            add(name, Op::Write);
                        }
                    }
                    "INTO" => {
                        let prev = if i > 0 { kw(i - 1) } else { String::new() };
                        if matches!(prev.as_str(), "INSERT" | "REPLACE" | "MERGE" | "IGNORE" | "OVERWRITE")
                            && let Some((name, _)) = read_name(&t, i + 1)
                        {
                            add(name, Op::Write);
                        }
                    }
                    "UPDATE" => {
                        let prev = if i > 0 { kw(i - 1) } else { String::new() };
                        // FOR UPDATE, ON CONFLICT DO UPDATE, ON UPDATE
                        if !matches!(prev.as_str(), "FOR" | "DO" | "ON" | "KEY" | "THEN") {
                            let mut j = i + 1;
                            while kw(j) == "ONLY" {
                                j += 1;
                            }
                            if let Some((name, _)) = read_name(&t, j) {
                                add(name, Op::Write);
                            }
                        }
                    }
                    "TRUNCATE" => {
                        let j = if kw(i + 1) == "TABLE" { i + 2 } else { i + 1 };
                        if let Some((name, _)) = read_name(&t, j) {
                            add(name, Op::Write);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        i += 1;
    }
    for (name, op) in &mut out {
        if *op == Op::Write
            && let Some((_, table)) = aliases.iter().find(|(a, _)| a.eq_ignore_ascii_case(name))
        {
            *name = table.clone();
        }
    }
    let mut seen: Vec<(String, Op)> = Vec::new();
    for x in out {
        let local = x.0.starts_with(['#', '@']);
        if !local && !seen.contains(&x) {
            seen.push(x);
        }
    }
    seen
}

/// A table's alias at `i`, and the index after it.
fn alias(t: &[Tok], i: usize) -> Option<(String, usize)> {
    match t.get(i)? {
        Tok::Word(w) if !STOP.contains(&w.to_ascii_uppercase().as_str()) => Some((w.clone(), i + 1)),
        Tok::Quoted(q) if !q.starts_with('{') => Some((q.clone(), i + 1)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Vec<String> {
        tables(s)
            .into_iter()
            .map(|(n, o)| format!("{n}:{o:?}"))
            .collect()
    }

    #[test]
    fn basic_statements() {
        assert_eq!(t("SELECT * FROM users WHERE id = $1"), ["users:Read"]);
        assert_eq!(t("INSERT INTO app.users (a) VALUES (%s)"), ["app.users:Write"]);
        assert_eq!(t("UPDATE \"Users\" SET a = 1"), ["Users:Write"]);
        assert_eq!(t("DELETE FROM users"), ["users:Write"]);
        assert_eq!(
            t("SELECT 1 FROM a x, b AS y LEFT JOIN c ON c.id = x.id"),
            ["a:Read", "b:Read", "c:Read"]
        );
    }

    #[test]
    fn not_tables() {
        assert_eq!(t("WITH x AS (SELECT * FROM a) SELECT * FROM x"), ["a:Read"]);
        assert_eq!(t("SELECT EXTRACT(YEAR FROM created) FROM a"), ["a:Read"]);
        assert_eq!(t("SELECT * FROM generate_series(1, 2)"), Vec::<String>::new());
        assert_eq!(t("SELECT * FROM (SELECT * FROM b) q"), ["b:Read"]);
        assert_eq!(t("SELECT * FROM a FOR UPDATE SKIP LOCKED"), ["a:Read"]);
        assert_eq!(
            t("INSERT INTO a (x) VALUES (1) ON CONFLICT (x) DO UPDATE SET x = 2"),
            ["a:Write"]
        );
        assert_eq!(t("SELECT 'copied FROM nowhere' FROM a"), ["a:Read"]);
    }

    #[test]
    fn t_sql() {
        assert_eq!(t("SELECT * FROM @Ids i JOIN #Temp t ON 1=1 JOIN [dbo].[User] u ON 1=1"), ["dbo.User:Read"]);
        assert_eq!(t("UPDATE U SET a = 1 FROM [Users] U WHERE 1=1"), ["Users:Write", "Users:Read"]);
        assert_eq!(t("DELETE d FROM Device AS d INNER JOIN Other o ON 1=1"), ["Device:Write", "Device:Read", "Other:Read"]);
    }

    #[test]
    fn sniffing() {
        assert!(looks_like_sql("  select 1"));
        assert!(!looks_like_sql("Select"));
        assert!(!looks_like_sql("Update your profile"));
        assert!(!looks_like_sql("Delete failed"));
        assert!(!looks_like_sql("hello"));
    }
}
