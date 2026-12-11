//! Recognizes calls that leave the process: databases and other HTTP services.

use super::index::*;
use super::infer::*;
use super::{Analyzer, Facts};
use crate::ir::*;
use crate::sql;
use tree_sitter::Node;

const EF_WRITE: &[&str] = &[
    "Add", "AddRange", "Update", "UpdateRange", "Remove", "RemoveRange", "Attach", "AttachRange",
    "ExecuteDelete", "ExecuteUpdate",
];
const SQL: &[&str] = &[
    "Query", "QueryFirst", "QueryFirstOrDefault", "QuerySingle", "QuerySingleOrDefault",
    "QueryMultiple", "QueryUnbuffered", "Execute", "ExecuteScalar", "ExecuteReader",
    "ExecuteSqlRaw", "ExecuteSqlInterpolated", "ExecuteSql", "FromSqlRaw", "FromSqlInterpolated",
    "FromSql", "SqlQuery", "SqlQueryRaw",
];
const MONGO_READ: &[&str] = &[
    "Find", "FindSync", "Aggregate", "CountDocuments", "EstimatedDocumentCount", "Distinct", "Watch",
    "AsQueryable",
];
const MONGO_WRITE: &[&str] = &[
    "InsertOne", "InsertMany", "UpdateOne", "UpdateMany", "DeleteOne", "DeleteMany", "ReplaceOne",
    "FindOneAndUpdate", "FindOneAndDelete", "FindOneAndReplace", "BulkWrite",
];
const HTTP: &[(&str, &str)] = &[
    ("Get", "GET"),
    ("GetString", "GET"),
    ("GetStream", "GET"),
    ("GetByteArray", "GET"),
    ("GetFromJson", "GET"),
    ("GetFromJsonAsAsyncEnumerable", "GET"),
    ("Post", "POST"),
    ("PostAsJson", "POST"),
    ("Put", "PUT"),
    ("PutAsJson", "PUT"),
    ("Patch", "PATCH"),
    ("PatchAsJson", "PATCH"),
    ("Delete", "DELETE"),
    ("DeleteFromJson", "DELETE"),
];

pub fn connection_engine(name: &str) -> Option<Engine> {
    Some(match name {
        "SqlConnection" | "SqlCommand" => Engine::Sqlserver,
        "NpgsqlConnection" | "NpgsqlCommand" | "NpgsqlDataSource" => Engine::Postgresql,
        "MySqlConnection" | "MySqlCommand" => Engine::Mysql,
        "SqliteConnection" | "SqliteCommand" | "SQLiteConnection" | "SQLiteCommand" => Engine::Sqlite,
        "OracleConnection" | "OracleCommand" => Engine::Oracle,
        _ => return None,
    })
}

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

    /// Tables of an entity type; several when it is a type parameter.
    fn tables_of(&self, t: &Ty, env: &Env) -> Vec<String> {
        match t {
            Ty::Named { t, .. } => vec![self.table_name(*t)],
            Ty::Param(p) => {
                let Some(c) = env.class else { return Vec::new() };
                let mut v: Vec<String> =
                    self.t.arguments_for(c, p).into_iter().map(|t| self.table_name(t)).collect();
                v.sort();
                v.dedup();
                v
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn table_name(&self, t: usize) -> String {
        self.tables.get(&t).cloned().unwrap_or_else(|| self.t.ix.types[t].name.clone())
    }

    fn entity(&self, t: &Ty, op: Op, n: Node<'a>, env: &Env, out: &mut Facts) {
        let tables = self.tables_of(t, env);
        let certain = tables.len() <= 1;
        if tables.is_empty() {
            return self.access(out, None, None, op, true, n, env);
        }
        for t in tables {
            self.access(out, None, Some(t), op, certain, n, env);
        }
    }

    /// `context.Users`, `_context.Set<T>()`: touching a DbSet is using its table.
    pub(super) fn db_set(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let name = match n.kind() {
            "identifier" => self.t.text(env.file, n),
            "member_access_expression" => {
                field(n, "name").map(|x| simple_name(&self.t.ix.files[env.file], x)).unwrap_or("")
            }
            "invocation_expression" => match field(n, "function").and_then(|f| field(f, "name")) {
                Some(x) if simple_name(&self.t.ix.files[env.file], x) == "Set" => "Set",
                _ => return,
            },
            _ => return,
        };
        // the function part of a call is not itself a value
        if n.parent().is_some_and(|p| field(p, "function") == Some(n)) {
            return;
        }
        // a DbSet handed in as a parameter counts as well
        let local = matches!(env.vars.get(name), Some(Ty::Ext(e)) if e.name == "DbSet");
        if name != "Set" && !local && !self.db_sets.contains(name) {
            return;
        }
        let Ty::Ext(e) = self.t.infer(n, env) else { return };
        if e.name != "DbSet" {
            return;
        }
        let Some(of) = e.args.first() else { return };
        // `_set = context.Set<T>()` in a constructor only keeps it for later
        if n.parent().is_some_and(|p| p.kind() == "assignment_expression") {
            return;
        }
        self.entity(of, self.chain_op(n, env), n, env, out);
        self.includes(n, of, env, out);
    }

    /// Does the chain of calls on a DbSet end up writing?
    fn chain_op(&self, n: Node<'a>, env: &Env) -> Op {
        let mut cur = n;
        while let Some(p) = cur.parent() {
            match p.kind() {
                "member_access_expression" if field(p, "expression") == Some(cur) => {
                    let name = field(p, "name").map(|x| simple_name(&self.t.ix.files[env.file], x));
                    let name = name.unwrap_or("");
                    if EF_WRITE.contains(&name.strip_suffix("Async").unwrap_or(name)) {
                        return Op::Write;
                    }
                    cur = p;
                }
                "invocation_expression" if field(p, "function") == Some(cur) => cur = p,
                _ => break,
            }
        }
        Op::Read
    }

    /// `.Include(x => x.Author).ThenInclude(a => a.Posts)` reads more tables.
    fn includes(&self, n: Node<'a>, of: &Ty, env: &Env, out: &mut Facts) {
        let (mut cur, mut last) = (n, of.clone());
        while let Some(call) = cur
            .parent()
            .filter(|p| p.kind() == "member_access_expression" && field(*p, "expression") == Some(cur))
            .and_then(|p| p.parent())
            .filter(|p| p.kind() == "invocation_expression")
        {
            let name = field(call, "function")
                .and_then(|f| field(f, "name"))
                .map(|x| simple_name(&self.t.ix.files[env.file], x))
                .unwrap_or("");
            if matches!(name, "Include" | "ThenInclude") {
                let from = if name == "Include" { of.clone() } else { last.clone() };
                if let Some(v) = arguments(call).first().and_then(|a| value_of(*a)) {
                    let t = match v.kind() {
                        "lambda_expression" => {
                            let mut inner = env.clone();
                            self.t.lambda_params(v, &[from], &mut inner);
                            // x => x.Posts.Where(...): the property is what matters
                            let prop = field(v, "body").and_then(|b| first_member(b));
                            prop.map(|p| self.t.infer(p, &inner)).unwrap_or(Ty::Unknown)
                        }
                        _ => {
                            let s = self.t.string(v, env);
                            let mut t = from;
                            for part in s.split('.') {
                                t = self.t.member(&t, part, Vec::new());
                                if let Ty::Ext(e) = &t && e.is_collection() {
                                    t = elem(&t);
                                }
                            }
                            t
                        }
                    };
                    let t = match &t {
                        Ty::Ext(e) if e.is_collection() => elem(&t),
                        _ => t,
                    };
                    if let Ty::Named { .. } = &t {
                        self.entity(&t, Op::Read, call, env, out);
                        last = t;
                    }
                }
            }
            cur = call;
        }
    }

    pub(super) fn data_access(&self, n: Node<'a>, ft: &Ty, name: &str, env: &Env, out: &mut Facts) {
        let base = name.strip_suffix("Async").unwrap_or(name);
        let on = match ft {
            Ty::ExtMethod { on, .. } => Some(on),
            _ => None,
        };
        if let Some(e) = on {
            // context.Add(user), context.Remove(user), context.Find<User>(id)
            if DB_CONTEXTS.contains(&e.name.as_str()) {
                if EF_WRITE.contains(&base) || base == "Entry" {
                    for a in arguments(n) {
                        let t = value_of(a).map(|v| self.t.infer(v, env)).unwrap_or(Ty::Unknown);
                        let t = match &t {
                            Ty::Ext(x) if x.is_collection() => elem(&t),
                            _ => t,
                        };
                        if matches!(t, Ty::Named { .. } | Ty::Param(_)) {
                            self.entity(&t, Op::Write, n, env, out);
                        }
                    }
                } else if base == "Find"
                    && let Ty::ExtMethod { targs, .. } = ft
                    && let Some(t) = targs.first()
                {
                    self.entity(t, Op::Read, n, env, out);
                }
            }
            if e.name == "IMongoCollection" {
                let op = if MONGO_READ.contains(&base) {
                    Some(Op::Read)
                } else if MONGO_WRITE.contains(&base) {
                    Some(Op::Write)
                } else {
                    None
                };
                if let Some(op) = op {
                    let mut names: Vec<String> = match (&e.table, e.args.first()) {
                        (Some(t), _) => vec![t.clone()],
                        (None, Some(Ty::Named { t, .. })) => vec![self.t.ix.types[*t].name.clone()],
                        (None, Some(Ty::Param(p))) => env
                            .class
                            .map(|c| self.t.arguments_for(c, p))
                            .unwrap_or_default()
                            .into_iter()
                            .map(|t| self.t.ix.types[t].name.clone())
                            .collect(),
                        _ => Vec::new(),
                    };
                    names.sort();
                    if names.is_empty() {
                        self.access(out, Some(Engine::Mongodb), None, op, true, n, env);
                    }
                    let certain = names.len() == 1;
                    for t in names {
                        self.access(out, Some(Engine::Mongodb), Some(t), op, certain, n, env);
                    }
                }
                return;
            }
            if e.name.ends_with("HttpClient") {
                self.http(n, base, env, out);
                return;
            }
        }
        if SQL.contains(&base) {
            let engine = on.and_then(|e| connection_engine(&e.name));
            self.raw_sql(n, engine, on.is_some(), env, out);
        }
    }

    fn raw_sql(
        &self,
        n: Node<'a>,
        engine: Option<Engine>,
        library: bool,
        env: &Env,
        out: &mut Facts,
    ) {
        let args = arguments(n);
        for a in &args {
            let Some(v) = value_of(*a) else { continue };
            // FormattableString and CommandDefinition are still strings in the source
            let Ty::Str(s) = self.t.infer(v, env) else { continue };
            if sql::looks_like_sql(&s) {
                let t = sql::tables(&s);
                if t.is_empty() {
                    self.access(out, engine, None, Op::Read, true, n, env);
                }
                for (t, op) in t {
                    self.access(out, engine, Some(bare(&t)), op, true, n, env);
                }
                return;
            }
            // a stored procedure the repo defines
            if let Some(t) = self.procedures.get(&proc_name(&s)) {
                for (t, op) in t {
                    self.access(out, engine, Some(bare(t)), *op, true, n, env);
                }
                return;
            }
        }
        let text = self.t.text(env.file, n);
        if library && (engine.is_some() || text.contains("StoredProcedure")) {
            // Statements passed in by the caller are recorded there.
            let passed_in = args.first().and_then(|a| value_of(*a)).is_some_and(|v| {
                v.kind() == "identifier"
                    && env.func.is_some_and(|f| {
                        let name = self.t.text(env.file, v);
                        self.t.ix.funcs[f].params.iter().any(|p| p.name == name)
                    })
            });
            if !passed_in {
                self.access(out, engine, None, Op::Unknown, true, n, env);
            }
        }
    }

    /// `new SqlCommand("SELECT ...", connection)`, `new HttpRequestMessage(...)`
    pub(super) fn creation(&self, n: Node<'a>, t: &Ty, env: &Env, out: &mut Facts) {
        let Ty::Ext(e) = t else { return };
        if e.name.ends_with("Command") || e.name == "CommandDefinition" {
            let engine = connection_engine(&e.name);
            if engine.is_some() || e.name == "CommandDefinition" {
                let has_sql = arguments(n).first().and_then(|a| value_of(*a)).is_some_and(|v| {
                    matches!(self.t.infer(v, env), Ty::Str(_))
                });
                if has_sql {
                    self.raw_sql(n, engine, false, env, out);
                }
            }
        }
        if e.name == "HttpRequestMessage" {
            let a = arguments(n);
            if let [m, u, ..] = a[..]
                && let (Some(m), Some(u)) = (value_of(m), value_of(u))
            {
                let m = self.t.text(env.file, m);
                let method = match m.rsplit_once('.') {
                    Some(("HttpMethod", v)) => v.to_uppercase(),
                    _ => "ANY".into(),
                };
                self.request(n, method, u, env, out);
            }
        }
    }

    /// `command.CommandText = "SELECT ..."`
    pub(super) fn command_text(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let (Some(l), Some(r)) = (field(n, "left"), field(n, "right")) else { return };
        if !self.t.text(env.file, l).ends_with("CommandText") {
            return;
        }
        if let Ty::Str(s) = self.t.infer(r, env)
            && sql::looks_like_sql(&s)
        {
            for (t, op) in sql::tables(&s) {
                self.access(out, None, Some(bare(&t)), op, true, n, env);
            }
        }
    }

    fn http(&self, n: Node<'a>, base: &str, env: &Env, out: &mut Facts) {
        let Some((_, verb)) = HTTP.iter().find(|h| h.0 == base) else { return };
        let Some(u) = arguments(n).first().and_then(|a| value_of(*a)) else { return };
        self.request(n, verb.to_string(), u, env, out);
    }

    fn request(&self, n: Node<'a>, method: String, url: Node<'a>, env: &Env, out: &mut Facts) {
        // new Uri("...")
        let url = match url.kind() {
            "object_creation_expression" => {
                arguments(url).first().and_then(|a| value_of(*a)).unwrap_or(url)
            }
            _ => url,
        };
        let mut s = self.t.string(url, env);
        let relative = !s.contains("://") && !s.starts_with('{');
        if relative
            && let Some(c) = env.class
            && let Some(b) = self.base_urls.get(&c)
        {
            s = format!("{}/{}", b.trim_end_matches('/'), s.trim_start_matches('/'));
        }
        out.http.push(HttpCall {
            method,
            url: s,
            line: n.start_position().row + 1,
            text: self.snippet(env.file, n),
        });
    }
}

pub const DB_CONTEXTS: &[&str] =
    &["DbContext", "IdentityDbContext", "IdentityUserContext", "ApiAuthorizationDbContext"];

/// `[dbo].[User]` and `dbo.User` as `User`; other schemas keep their name.
fn bare(t: &str) -> String {
    t.strip_prefix("dbo.").unwrap_or(t).to_string()
}

/// `[dbo].[User_Read]` -> `user_read`
pub fn proc_name(s: &str) -> String {
    let s = s.trim().rsplit('.').next().unwrap_or("");
    s.trim_matches(['[', ']', '"']).to_lowercase()
}

fn first_member(n: Node) -> Option<Node> {
    match n.kind() {
        "member_access_expression" => {
            let e = n.child_by_field_name("expression")?;
            if e.kind() == "identifier" { Some(n) } else { first_member(e) }
        }
        "invocation_expression" => first_member(n.child_by_field_name("function")?),
        "parenthesized_expression" | "postfix_unary_expression" => first_member(n.named_child(0)?),
        _ => None,
    }
}
