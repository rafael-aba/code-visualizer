//! Recognizes calls that leave the process: databases and other HTTP services.

use super::index::*;
use super::infer::*;
use super::{Analyzer, Facts};
use crate::ir::*;
use crate::sql;
use tree_sitter::Node;

const EXEC: &[&str] = &[
    "Query", "QueryRow", "QueryContext", "QueryRowContext", "Exec", "ExecContext", "Prepare",
    "PrepareContext", "Get", "GetContext", "Select", "SelectContext", "NamedExec",
    "NamedExecContext", "NamedQuery", "NamedQueryContext", "Queryx", "QueryxContext", "QueryRowx",
    "QueryRowxContext", "MustExec", "MustExecContext", "Preparex", "PrepareNamed", "Queue", "Raw",
];
const GORM_READ: &[&str] = &[
    "First", "Find", "Take", "Last", "Count", "Scan", "Pluck", "Rows", "Row", "FirstOrInit",
    "FindInBatches", "ScanRows",
];
const GORM_WRITE: &[&str] = &[
    "Create", "Save", "Delete", "Update", "Updates", "UpdateColumn", "UpdateColumns",
    "FirstOrCreate", "CreateInBatches",
];
const MONGO_READ: &[&str] = &[
    "Find", "FindOne", "Aggregate", "CountDocuments", "EstimatedDocumentCount", "Distinct", "Watch",
];
const MONGO_WRITE: &[&str] = &[
    "InsertOne", "InsertMany", "UpdateOne", "UpdateMany", "UpdateByID", "DeleteOne", "DeleteMany",
    "ReplaceOne", "FindOneAndUpdate", "FindOneAndDelete", "FindOneAndReplace", "BulkWrite", "Drop",
];

impl<'a> Analyzer<'a> {
    pub(super) fn data_access(&self, n: Node<'a>, ft: &Ty, env: &Env, out: &mut Facts) {
        let name = field(n, "function")
            .and_then(|f| field(f, "field"))
            .map(|x| self.t.text(env.file, x))
            .unwrap_or("");
        let ext = match ft {
            Ty::Ext(e) => Some(e),
            _ => None,
        };
        match ext {
            Some(e) if e.is_gorm() => self.gorm(n, name, e, env, out),
            Some(e) if e.is_mongo() => self.mongo(n, name, e, env, out),
            Some(e) if e.pkg == "net/http" || e.pkg.contains("go-resty/resty") => {
                self.http(n, name, e, env, out)
            }
            _ => {
                self.raw_sql(n, name, ext, env, out);
                self.wrapped_mongo(n, name, ft, env, out);
            }
        }
    }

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

    fn sql(&self, s: &str, engine: Option<Engine>, n: Node<'a>, env: &Env, out: &mut Facts) {
        let t = sql::tables(s);
        if t.is_empty() {
            self.access(out, engine, None, Op::Read, true, n, env);
        }
        for (t, op) in t {
            self.access(out, engine, Some(t), op, true, n, env);
        }
    }

    fn raw_sql(&self, n: Node<'a>, name: &str, ext: Option<&Ext>, env: &Env, out: &mut Facts) {
        if !EXEC.contains(&name) {
            return;
        }
        let engine = match ext {
            Some(e) if e.pkg.contains("jackc/pgx") || e.pkg.contains("lib/pq") => {
                Some(Engine::Postgresql)
            }
            _ => None,
        };
        let found = args(n).into_iter().find_map(|a| match self.t.infer(a, env) {
            Ty::Str(s) if sql::looks_like_sql(&s) => Some(s),
            _ => None,
        });
        if let Some(s) = found {
            return self.sql(&s, engine, n, env, out);
        }
        let Some(e) = ext else { return };
        // A statement prepared from SQL we have already seen.
        if !e.is_sql() || e.path.contains("Prepare") || e.owner().starts_with("Stmt") {
            return;
        }
        // Statements passed in by the caller are recorded there.
        let passed_in = args(n).iter().any(|a| {
            let f = env.func.map(|f| &self.t.ix.funcs[f]);
            a.kind() == "identifier"
                && f.is_some_and(|f| {
                    f.params.iter().any(|(p, ty)| {
                        p == self.t.text(env.file, *a) && self.t.text(f.file, *ty) == "string"
                    })
                })
        });
        let runs = !matches!(name, "Get" | "Select") || e.pkg.contains("sqlx");
        if runs && !passed_in {
            self.access(out, engine, None, Op::Unknown, true, n, env);
        }
    }

    fn gorm(&self, n: Node<'a>, name: &str, e: &Ext, env: &Env, out: &mut Facts) {
        let a = args(n);
        if matches!(name, "Exec" | "Raw") {
            if let Some(Ty::Str(s)) = a.first().map(|x| self.t.infer(*x, env)) {
                if sql::looks_like_sql(&s) {
                    return self.sql(&s, None, n, env, out);
                }
            }
            return self.access(out, None, None, Op::Unknown, true, n, env);
        }
        // Raw(...).Scan(&x): the SQL said which table
        if e.path.contains("Raw()") || e.path.contains("Association()") {
            return;
        }
        if name == "Preload" || name == "Joins" {
            let Some(Ty::Str(s)) = a.first().map(|x| self.t.infer(*x, env)) else { return };
            if s.contains(' ') {
                for (t, _) in sql::tables(&format!("SELECT 1 {s}")) {
                    self.access(out, None, Some(t), Op::Read, true, n, env);
                }
                return;
            }
            // a relation: the model it belongs to comes at the end of the chain
            if let Some(m) = self.chain_model(n, env).or(e.model) {
                let first = s.split('.').next().unwrap_or("");
                if let Some((file, ty)) = self.t.ix.find_field(m, first, 0)
                    && let Some(r) = self.t.model_of(&self.t.ty(file, ty, &mut Vec::new()))
                {
                    let t = self.gorm_table(r);
                    self.access(out, None, Some(t), Op::Read, true, n, env);
                }
            }
            return;
        }
        let op = if GORM_READ.contains(&name) {
            Op::Read
        } else if GORM_WRITE.contains(&name) {
            Op::Write
        } else {
            return;
        };
        let model = e.model.or_else(|| {
            a.iter().find_map(|x| self.t.model_of(&self.t.infer(*x, env)))
        });
        let table = e.table.clone().or_else(|| model.map(|m| self.gorm_table(m)));
        // `rows.Scan` and friends on something that is not a query
        if table.is_none() && name == "Scan" {
            return;
        }
        self.access(out, None, table, op, true, n, env);
    }

    fn gorm_table(&self, t: usize) -> String {
        let name = self.t.table_name(t);
        self.tables.borrow_mut().insert(t, name.clone());
        name
    }

    /// In `db.Preload("X").Find(&user)`, the model at the end.
    fn chain_model(&self, n: Node<'a>, env: &Env) -> Option<usize> {
        let mut cur = n;
        while let Some(call) = cur.parent().filter(|p| p.kind() == "selector_expression") {
            cur = call.parent().filter(|p| p.kind() == "call_expression")?;
            let m = args(cur).into_iter().find_map(|x| self.t.model_of(&self.t.infer(x, env)));
            if m.is_some() {
                return m;
            }
        }
        None
    }

    fn mongo_op(name: &str) -> Option<Op> {
        if MONGO_READ.contains(&name) {
            Some(Op::Read)
        } else if MONGO_WRITE.contains(&name) {
            Some(Op::Write)
        } else {
            None
        }
    }

    fn mongo(&self, n: Node<'a>, name: &str, e: &Ext, env: &Env, out: &mut Facts) {
        let Some(op) = Self::mongo_op(name) else { return };
        // only on a collection: not options.Find(), not cursor methods
        let on_collection = matches!(e.owner(), "Collection" | "Collection()");
        if !e.pkg.ends_with("/mongo") || !on_collection {
            return;
        }
        let table = e.table.clone();
        let table = match table {
            Some(t) if t.starts_with('{') => {
                let names = self.collection_names(n, env);
                if !names.is_empty() {
                    let certain = names.len() == 1;
                    for t in names {
                        self.access(out, Some(Engine::Mongodb), Some(t), op, certain, n, env);
                    }
                    return;
                }
                None
            }
            t => t,
        };
        self.access(out, Some(Engine::Mongodb), table, op, true, n, env);
    }

    /// The name in `x.Collection(name)`, for the object a method is called on.
    fn collection_names(&self, n: Node<'a>, env: &Env) -> Vec<String> {
        let Some(mut o) = field(n, "function").and_then(|f| field(f, "operand")) else {
            return Vec::new();
        };
        o = bare(o);
        if o.kind() == "identifier"
            && let Some(f) = env.func
        {
            let mut set = Vec::new();
            self.t.assigned(self.t.ix.funcs[f].node, self.t.text(env.file, o), env.file, &mut set);
            if let [one] = set[..] {
                o = bare(one);
            }
        }
        let is_collection = o.kind() == "call_expression"
            && field(o, "function")
                .and_then(|f| field(f, "field"))
                .is_some_and(|x| self.t.text(env.file, x) == "Collection");
        match args(o).first() {
            Some(x) if is_collection => self.t.strings(*x, env, 0),
            _ => Vec::new(),
        }
    }

    /// Mongo behind the repo's own interfaces, as is common for testing.
    fn wrapped_mongo(&self, n: Node<'a>, name: &str, ft: &Ty, env: &Env, out: &mut Facts) {
        let telling = name.ends_with("One") || name.ends_with("Many") || name == "Find" || name == "Aggregate";
        if !self.uses_mongo || !telling || !matches!(ft, Ty::Func { .. } | Ty::Unknown) {
            return;
        }
        let Some(op) = Self::mongo_op(name) else { return };
        let names = self.collection_names(n, env);
        let certain = names.len() == 1;
        if names.len() <= 4 {
            for t in names {
                self.access(out, Some(Engine::Mongodb), Some(t), op, certain, n, env);
            }
        }
    }

    fn http(&self, n: Node<'a>, name: &str, e: &Ext, env: &Env, out: &mut Facts) {
        let a = args(n);
        let (method, url) = if e.pkg == "net/http" {
            match (e.path.as_str(), e.owner()) {
                ("NewRequest", _) => (a.first(), a.get(1)),
                ("NewRequestWithContext", _) => (a.get(1), a.get(2)),
                (p, o) if o.is_empty() || o.contains("Client") => match name {
                    "Get" | "Head" | "Post" | "PostForm" => {
                        // not `http.Header.Get`
                        if !o.is_empty() && !p.contains("Client") {
                            return;
                        }
                        (None, a.first())
                    }
                    _ => return,
                },
                _ => return,
            }
        } else {
            match name {
                "Get" | "Post" | "Put" | "Patch" | "Delete" | "Head" if e.path.contains("R()") => {
                    (None, a.first())
                }
                _ => return,
            }
        };
        let Some(url) = url else { return };
        let method = match method {
            Some(m) => {
                let t = self.t.text(env.file, *m);
                match t.rsplit_once("http.Method") {
                    Some((_, m)) => m.to_uppercase(),
                    None => self.t.string(*m, env).to_uppercase(),
                }
            }
            None if name == "PostForm" => "POST".into(),
            None => name.to_uppercase(),
        };
        out.http.push(HttpCall {
            method,
            url: self.t.string(*url, env),
            line: n.start_position().row + 1,
            text: self.snippet(env.file, n),
        });
    }
}
