//! Recognizes calls that leave the process: databases and other HTTP services.

use super::index::*;
use super::infer::*;
use super::macros;
use super::{Analyzer, Facts};
use crate::ir::*;
use crate::sql;
use tree_sitter::Node;

/// Functions and methods that are given SQL.
const SQL: &[&str] = &[
    "query", "query_as", "query_scalar", "query_with", "query_as_with", "raw_sql", "sql_query",
    "from_string", "from_sql_and_values", "new", "execute", "execute_unprepared", "batch_execute",
    "prepare", "prepare_cached", "query_one", "query_opt", "query_raw", "query_row", "query_map",
    "push", "simple_query", "fetch_one", "fetch_all", "fetch_optional",
];
const MONGO_READ: &[&str] = &[
    "find", "find_one", "aggregate", "count_documents", "estimated_document_count", "distinct",
    "watch",
];
const MONGO_WRITE: &[&str] = &[
    "insert_one", "insert_many", "update_one", "update_many", "delete_one", "delete_many",
    "replace_one", "find_one_and_update", "find_one_and_delete", "find_one_and_replace",
    "bulk_write", "drop",
];
const REDIS_READ: &[&str] = &[
    "get", "mget", "exists", "ttl", "hget", "hgetall", "hmget", "hkeys", "hvals", "hexists",
    "lrange", "llen", "lindex", "smembers", "sismember", "scard", "zrange", "zrevrange", "zscore",
    "zrank", "zcard", "keys", "scan", "scan_match", "xread", "xrange", "strlen",
];
const REDIS_WRITE: &[&str] = &[
    "set", "set_ex", "pset_ex", "set_nx", "mset", "del", "unlink", "expire", "expire_at", "incr",
    "decr", "getset", "get_del", "append", "hset", "hset_multiple", "hdel", "hincr", "lpush",
    "rpush", "lpop", "rpop", "lrem", "ltrim", "sadd", "srem", "spop", "zadd", "zrem", "zincr",
    "xadd", "xack", "publish", "persist", "rename", "blpop", "brpop", "set_options",
];

impl<'a> Analyzer<'a> {
    #[allow(clippy::too_many_arguments)]
    fn access(
        &self,
        out: &mut Facts,
        engine: Option<Engine>,
        table: Option<String>,
        op: Op,
        certain: bool,
        n: Node<'a>,
        env: &Env,
    ) {
        let line = n.start_position().row + 1;
        let dup = out
            .db
            .iter()
            .any(|a| a.engine == engine && a.table == table && a.op == op && a.line == line);
        if !dup {
            let text = self.snippet(env.file, n);
            out.db.push(DbAccess { engine, table, op, certain, line, text });
        }
    }

    fn sql(&self, s: &str, n: Node<'a>, env: &Env, out: &mut Facts) {
        let t = sql::tables(s);
        if t.is_empty() {
            self.access(out, None, None, Op::Read, true, n, env);
        }
        for (t, op) in t {
            self.access(out, None, Some(t), op, true, n, env);
        }
    }

    /// `sqlx::query!("SELECT ...")` and its relatives.
    pub(super) fn sql_macro(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let name = macros::name(&self.t.ix.files[env.file].src, n);
        if !name.starts_with("query") {
            return;
        }
        let Some(tt) = macros::tokens(n) else { return };
        // the SQL may be a constant, or pieces joined with `+`
        let mut text = String::new();
        for c in named(tt) {
            match c.kind() {
                "string_literal" | "raw_string_literal" => {
                    if let Ty::Str(s) = self.t.infer(c, env) {
                        text.push_str(&s);
                        text.push(' ');
                    }
                }
                "identifier" if text.is_empty() => {
                    if let Ty::Str(s) = self.t.infer(c, env) {
                        text = s;
                    }
                }
                _ => {}
            }
        }
        if name.starts_with("query_file") {
            let want = text.trim().to_string();
            let found = self.sql_files.iter().find(|(p, _)| p.ends_with(&format!("/{want}")) || *p == want);
            if let Some((_, s)) = found {
                self.sql(s, n, env, out);
            }
        } else if sql::looks_like_sql(&text) {
            self.sql(&text, n, env, out);
        }
    }

    pub(super) fn data_access(&self, n: Node<'a>, f: Node<'a>, ft: &Ty, env: &Env, out: &mut Facts) {
        let file = &self.t.ix.files[env.file];
        let name = match f.kind() {
            "field_expression" => field(f, "field").map(|x| file.text(x)).unwrap_or("").to_string(),
            "generic_function" => {
                let inner = field(f, "function");
                match inner {
                    Some(x) if x.kind() == "field_expression" => {
                        field(x, "field").map(|x| file.text(x)).unwrap_or("").to_string()
                    }
                    Some(x) => path(file, x).pop().unwrap_or_default(),
                    None => String::new(),
                }
            }
            _ => path(file, f).pop().unwrap_or_default(),
        };
        let a = args(n);
        let repo = matches!(ft, Ty::Func { .. });

        if SQL.contains(&name.as_str()) {
            for x in &a {
                if let Ty::Str(s) = self.t.infer(*x, env)
                    && sql::looks_like_sql(&s)
                {
                    self.sql(&s, n, env, out);
                    return;
                }
            }
        }
        // diesel::update(&user), diesel::insert_into(...).values(&new_user)
        if !repo && matches!(name.as_str(), "update" | "delete" | "save_changes") {
            for x in &a {
                if let Ty::Named { t, .. } = self.t.infer(*x, env)
                    && let Some(table) = self.tables.get(&t)
                {
                    self.access(out, None, Some(table.clone()), Op::Write, true, n, env);
                }
            }
        }
        if name == "belonging_to" {
            let mut p = path(file, f);
            p.pop();
            if let Ty::Named { t, .. } = self.t.path_ty(&p, env)
                && let Some(table) = self.tables.get(&t)
            {
                self.access(out, None, Some(table.clone()), Op::Read, true, n, env);
            }
        }
        // active_model.insert(db)
        if f.kind() == "field_expression"
            && matches!(name.as_str(), "insert" | "update" | "save" | "delete" | "upsert")
            && let Some(on) = field(f, "value")
        {
            let t = self.t.infer(on, env);
            if let Ty::Sea { table, name: kind } = &t
                && kind == "ActiveModel"
            {
                self.access(out, None, Some(table.clone()), Op::Write, true, n, env);
            }
            if let Ty::Named { t, .. } = &t
                && self.t.ix.types[*t].name == "Model"
                && !repo
                && let Some(table) = self.tables.get(t)
            {
                self.access(out, None, Some(table.clone()), Op::Write, true, n, env);
            }
        }
        if let Ty::ExtMethod { on, name } = ft {
            self.mongo(n, on, name, env, out);
            self.redis(n, on, name, env, out);
            self.http(n, on, name, env, out);
        }
        if let Ty::Ext(e) = ft {
            if e.path == "reqwest::get" && let Some(u) = a.first() {
                self.request(n, "GET".into(), *u, env, out);
            }
            if e.path.ends_with("redis::cmd") || e.path == "cmd" {
                self.redis_command(n, &a, env, out);
            }
        }
    }

    /// A mention of a Diesel table or a SeaORM entity is a use of it.
    pub(super) fn table_path(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let file = &self.t.ix.files[env.file];
        if n.kind() == "identifier" {
            let name = file.text(n);
            let is_table = self.t.ix.tables.contains_key(name) && !env.vars.contains_key(name);
            // a field or method called like the table is not it
            let plain = n.parent().is_some_and(|p| {
                !matches!(p.kind(), "scoped_identifier" | "field_expression" | "field_initializer")
                    || (p.kind() == "field_expression" && field(p, "value") == Some(n))
            });
            if is_table && plain && let Ty::Table(t) = self.t.path_ty(&[name.to_string()], env) {
                let op = self.written(n, env);
                self.access(out, None, Some(t), op, true, n, env);
            }
            // SeaORM entity under another name: find_also_related(Fruit)
            if plain && name.starts_with(char::is_uppercase)
                && let Ty::Sea { table, name } = self.t.path_ty(&[name.to_string()], env)
                && name == "Entity"
            {
                self.access(out, None, Some(table), Op::Read, true, n, env);
            }
            return;
        }
        let p = path(file, n);
        let last = p.last().map(String::as_str).unwrap_or("");
        match self.t.path_ty(&p, env) {
            Ty::Table(t) if last == "table" => {
                let op = self.written(n, env);
                self.access(out, None, Some(t), op, true, n, env);
            }
            Ty::Sea { table, name } if name == "Entity" => {
                let writes = ["insert", "update", "delete", "upsert"];
                let op = if writes.iter().any(|w| last.starts_with(w)) { Op::Write } else { Op::Read };
                self.access(out, None, Some(table), op, true, n, env);
            }
            _ => {}
        }
    }

    /// Is a table the target of `insert_into(...)`, `update(...)` or `delete(...)`?
    fn written(&self, n: Node<'a>, env: &Env) -> Op {
        let file = &self.t.ix.files[env.file];
        let mut cur = n;
        while let Some(p) = cur.parent() {
            match p.kind() {
                // users::table.filter(...): still about the same table
                "field_expression" if field(p, "value") == Some(cur) => {}
                "call_expression" if field(p, "function") == Some(cur) => {}
                "reference_expression" => {}
                "arguments" => {
                    let Some(call) = p.parent() else { break };
                    // only the first argument is the target
                    if p.named_child(0) != Some(cur) {
                        break;
                    }
                    let f = field(call, "function").map(|f| path(file, f)).unwrap_or_default();
                    let name = f.last().map(String::as_str).unwrap_or("");
                    return match name {
                        "insert_into" | "insert_or_ignore_into" | "replace_into" | "update"
                        | "delete" | "copy_from" => Op::Write,
                        _ => Op::Read,
                    };
                }
                _ => break,
            }
            cur = p;
        }
        Op::Read
    }

    fn mongo(&self, n: Node<'a>, on: &Ext, name: &str, env: &Env, out: &mut Facts) {
        if on.name() != "Collection" || !on.path.contains("mongodb") {
            return;
        }
        let op = if MONGO_READ.contains(&name) {
            Op::Read
        } else if MONGO_WRITE.contains(&name) {
            Op::Write
        } else {
            return;
        };
        // an unnamed collection of Book is at least known to hold books
        let table = on.table.clone().filter(|t| !t.starts_with('{')).or_else(|| {
            match on.args.first() {
                Some(Ty::Named { t, .. }) => Some(self.t.ix.types[*t].name.clone()),
                _ => None,
            }
        });
        self.access(out, Some(Engine::Mongodb), table, op, true, n, env);
    }

    fn redis(&self, n: Node<'a>, on: &Ext, name: &str, env: &Env, out: &mut Facts) {
        let lib = matches!(on.krate(), "redis" | "deadpool_redis" | "bb8_redis" | "fred");
        // a connection, not the reply to a command
        if !lib || on.path.contains("cmd()") || on.path.contains("pipe()") {
            return;
        }
        let op = if REDIS_READ.contains(&name) {
            Op::Read
        } else if REDIS_WRITE.contains(&name) {
            Op::Write
        } else {
            return;
        };
        // pool.get() hands out a connection
        if name == "get" && (on.name() == "Pool" || args(n).is_empty()) {
            return;
        }
        let key = args(n).first().map(|x| self.t.string(*x, env));
        self.access(out, Some(Engine::Redis), key, op, true, n, env);
    }

    /// `redis::cmd("SET").arg(key).arg(value)`
    fn redis_command(&self, n: Node<'a>, a: &[Node<'a>], env: &Env, out: &mut Facts) {
        let Some(Ty::Str(cmd)) = a.first().map(|x| self.t.infer(*x, env)) else { return };
        let cmd = cmd.to_lowercase();
        let op = if REDIS_READ.contains(&cmd.as_str()) {
            Op::Read
        } else if REDIS_WRITE.contains(&cmd.as_str()) || cmd == "eval" || cmd == "setex" {
            Op::Write
        } else {
            return;
        };
        let key = n
            .parent()
            .filter(|p| p.kind() == "field_expression")
            .and_then(|p| p.parent())
            .and_then(|c| args(c).first().copied())
            .map(|x| self.t.string(x, env));
        self.access(out, Some(Engine::Redis), key, op, true, n, env);
    }

    fn http(&self, n: Node<'a>, on: &Ext, name: &str, env: &Env, out: &mut Facts) {
        let lib = matches!(on.krate(), "reqwest" | "reqwest_middleware");
        let sent = ["get()", "post()", "put()", "patch()", "delete()", "head()", "request()", "send()"];
        if !lib || sent.iter().any(|s| on.path.contains(s)) {
            return;
        }
        let a = args(n);
        match name {
            "get" | "post" | "put" | "patch" | "delete" | "head" => {
                if let Some(u) = a.first() {
                    self.request(n, name.to_uppercase(), *u, env, out);
                }
            }
            "request" if a.len() == 2 => {
                let m = self.t.text(env.file, a[0]);
                let method = match m.rsplit_once("Method::") {
                    Some((_, m)) => m.to_string(),
                    None => "ANY".into(),
                };
                self.request(n, method, a[1], env, out);
            }
            _ => {}
        }
    }

    fn request(&self, n: Node<'a>, method: String, url: Node<'a>, env: &Env, out: &mut Facts) {
        out.http.push(HttpCall {
            method,
            url: self.t.string(url, env),
            line: n.start_position().row + 1,
            text: self.snippet(env.file, n),
        });
    }
}
