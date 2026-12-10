//! Recognizes calls that leave the process: databases and other HTTP services.

use super::*;
use crate::sql;

const EXEC: &[&str] = &[
    "execute", "executemany", "executescript", "exec_driver_sql", "fetch", "fetchrow", "fetchval",
    "fetch_all", "fetch_one", "fetch_val", "iterate", "exec", "scalar", "scalars", "read_sql",
    "read_sql_query", "cursor", "stream",
];
const ORM_READ: &[&str] = &[
    "select", "query", "get", "get_one", "exists", "join", "outerjoin", "select_from", "scalar",
    "scalars", "aliased",
];
const ORM_WRITE: &[&str] = &[
    "insert", "update", "delete", "add", "add_all", "merge", "bulk_save_objects",
    "bulk_insert_mappings", "bulk_update_mappings",
];
const MONGO_READ: &[&str] = &[
    "find", "find_one", "aggregate", "count_documents", "estimated_document_count", "distinct",
    "watch",
];
const MONGO_WRITE: &[&str] = &[
    "insert_one", "insert_many", "update_one", "update_many", "delete_one", "delete_many",
    "replace_one", "find_one_and_update", "find_one_and_delete", "find_one_and_replace",
    "bulk_write", "create_index", "drop",
];
/// Mongo operations whose names nothing else uses.
fn mongo_distinctive(m: &str) -> bool {
    matches!(m, "find_one" | "count_documents")
        || (MONGO_WRITE.contains(&m) && !matches!(m, "drop" | "create_index" | "bulk_write"))
}
const REDIS_READ: &[&str] = &[
    "get", "mget", "exists", "ttl", "hget", "hgetall", "hmget", "hkeys", "hvals", "hexists", "lrange",
    "llen", "lindex", "smembers", "sismember", "scard", "zrange", "zrevrange", "zscore", "zrank",
    "zcard", "keys", "scan", "scan_iter", "xread", "xrange", "type", "strlen", "getbit",
];
const REDIS_WRITE: &[&str] = &[
    "set", "setex", "psetex", "setnx", "mset", "delete", "unlink", "expire", "expireat", "incr",
    "incrby", "decr", "decrby", "getset", "getdel", "append", "hset", "hmset", "hdel", "hincrby",
    "lpush", "rpush", "lpop", "rpop", "lrem", "ltrim", "sadd", "srem", "spop", "zadd", "zrem",
    "zincrby", "xadd", "xack", "publish", "persist", "rename", "setbit", "blpop", "brpop",
];
const HTTP: &[&str] = &[
    "get", "post", "put", "patch", "delete", "head", "options", "request", "stream", "urlopen",
    "ws_connect", "urlretrieve",
];

fn driver_engine(s: &str) -> Option<Engine> {
    let head = s.split(['.', '(']).next().unwrap_or("");
    Some(match head {
        "asyncpg" | "psycopg" | "psycopg2" | "aiopg" | "psycopg_pool" => Engine::Postgresql,
        "sqlite3" | "aiosqlite" => Engine::Sqlite,
        "pymysql" | "aiomysql" | "MySQLdb" | "mysql" | "asyncmy" => Engine::Mysql,
        _ => return None,
    })
}

/// What a method is called on: `b()` in `a.b().c`.
fn owner(s: &str) -> Option<&str> {
    let (rest, _) = s.rsplit_once('.')?;
    Some(last_seg(rest))
}

/// Is `a.b.get` a request, rather than something done to a response?
/// `httpx.get` and `httpx.Client().get` are; `httpx.get().headers.get` is not.
fn is_client(s: &str) -> bool {
    match owner(s) {
        Some(o) if o.ends_with("()") => matches!(
            o,
            "Session()" | "session()" | "Client()" | "AsyncClient()" | "ClientSession()"
                | "PoolManager()"
        ),
        Some(o) => matches!(o, "requests" | "httpx" | "aiohttp" | "request" | "urllib3" | "api"),
        None => false,
    }
}

/// Something that came back from a query, not the connection itself.
fn is_result(s: &str) -> bool {
    s.split('.').any(|x| {
        x.strip_suffix("()").is_some_and(|m| EXEC.contains(&m) && m != "cursor")
            || matches!(x, "query()" | "first()" | "all()" | "mappings()")
    })
}

fn is_sql_lib(s: &str) -> bool {
    driver_engine(s).is_some() || is_sqlalchemy(s) || s.starts_with("databases.")
}

impl<'a> Analyzer<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn data_access(
        &self,
        n: Node<'a>,
        f: Node<'a>,
        method: &str,
        ft: &Ty,
        recv: &Ty,
        env: &Env,
        out: &mut Facts,
    ) {
        // A repo's own function is never itself the database call.
        if matches!(ft, Ty::Func { .. } | Ty::Cls(_)) {
            return;
        }
        let ext = match ft {
            Ty::Ext(s) => Some(s.as_str()),
            _ => None,
        };
        let name = match ext {
            Some(s) => last_seg(s),
            None if f.kind() == "identifier" => self.t.text(env.file, f),
            None => method,
        };
        self.orm(n, f, name, ext, recv, env, out);
        self.raw_sql(n, name, ext, env, out);
        self.mongo(n, f, name, ext, recv, env, out);
        if let Some(s) = ext {
            self.redis(n, name, s, env, out);
            self.http(n, name, s, env, out);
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

    fn values(&self, n: Node<'a>) -> Vec<Node<'a>> {
        args(n)
            .into_iter()
            .filter_map(|a| {
                if a.kind() == "keyword_argument" { a.child_by_field_name("value") } else { Some(a) }
            })
            .collect()
    }

    fn enclosing_class(&self, env: &Env) -> Option<usize> {
        let mut f = env.func;
        while let Some(i) = f {
            if let Some(c) = self.t.ix.funcs[i].class {
                return Some(c);
            }
            f = self.t.ix.funcs[i].parent;
        }
        None
    }

    fn generic(&self, env: &Env, out: &mut Vec<(String, bool)>) -> bool {
        let Some(c) = self.enclosing_class(env) else { return false };
        let t = self.t.generic_tables(c);
        let certain = t.len() == 1;
        let any = !t.is_empty();
        out.extend(t.into_iter().map(|t| (t, certain)));
        any
    }

    /// Tables named anywhere in an expression: `User`, `User.id`, `func.count(Item.id)`.
    fn tables_in(&self, n: Node<'a>, env: &Env, out: &mut Vec<(String, bool)>) {
        match n.kind() {
            "identifier" | "attribute" => {
                if let Some(c) = self.t.orm_class(n, env) {
                    out.extend(self.t.ix.classes[c].table.clone().map(|t| (t, true)));
                    return;
                }
                let t = self.t.infer(n, env);
                for v in t.variants() {
                    match v {
                        Ty::Table(t) => out.push((t.clone(), true)),
                        Ty::TypeVar => {
                            self.generic(env, out);
                        }
                        _ => {}
                    }
                }
                // `self.model.id` in a generic repository
                if n.kind() == "attribute" && !t.known() {
                    let obj = n.child_by_field_name("object");
                    match obj {
                        Some(o) if o.kind() == "attribute" || o.kind() == "identifier" => {
                            if self.t.text(env.file, o) == "self" {
                                self.generic(env, out);
                            } else {
                                self.tables_in(o, env, out);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "string" | "lambda" => {}
            _ => {
                for c in named(n) {
                    self.tables_in(c, env, out);
                }
            }
        }
    }

    /// Tables of the mapped objects an expression evaluates to.
    fn tables_of(&self, n: Node<'a>, env: &Env, out: &mut Vec<(String, bool)>) {
        fn visit<'a>(a: &Analyzer<'a>, t: &Ty, env: &Env, out: &mut Vec<(String, bool)>) {
            match t {
                Ty::Inst { class, .. } => {
                    out.extend(a.t.ix.classes[*class].table.clone().map(|t| (t, true)));
                }
                Ty::List(e) => visit(a, e, env, out),
                Ty::Union(v) | Ty::Tuple(v) => v.iter().for_each(|t| visit(a, t, env, out)),
                Ty::TypeVar => {
                    a.generic(env, out);
                }
                _ => {}
            }
        }
        visit(self, &self.t.infer(n, env), env, out);
    }

    #[allow(clippy::too_many_arguments)]
    fn orm(
        &self,
        n: Node<'a>,
        f: Node<'a>,
        name: &str,
        ext: Option<&str>,
        recv: &Ty,
        env: &Env,
        out: &mut Facts,
    ) {
        // notes.insert() / select / update / delete on a Core table
        if let Ty::Table(t) = recv {
            let op = match name {
                "select" | "join" | "count" => Op::Read,
                "insert" | "update" | "delete" => Op::Write,
                _ => return,
            };
            return self.access(out, None, Some(t.clone()), op, true, n, env);
        }
        // db.query(User).delete()
        if let Ty::Query(Some(c)) = recv
            && matches!(name, "delete" | "update")
        {
            let t = self.t.ix.classes[*c].table.clone();
            return self.access(out, None, t, Op::Write, true, n, env);
        }
        let op = if ORM_READ.contains(&name) {
            Op::Read
        } else if ORM_WRITE.contains(&name) {
            Op::Write
        } else {
            return;
        };
        let lib = ext.is_some_and(is_sqlalchemy);
        let session_like = || {
            let t = f
                .child_by_field_name("object")
                .map(|o| self.t.text(env.file, o).to_lowercase())
                .unwrap_or_default();
            let t = last_seg(&t);
            ["session", "db", "conn", "tx", "uow"].iter().any(|k| t.contains(k))
        };
        let ok = lib
            || matches!(recv, Ty::Query(_))
            || (ext.is_none() && !recv.known() && f.kind() == "attribute" && session_like());
        if !ok {
            return;
        }
        let mut found = Vec::new();
        for v in self.values(n) {
            if matches!(name, "add" | "add_all" | "merge" | "delete" | "bulk_save_objects") {
                self.tables_of(v, env, &mut found);
            }
            self.tables_in(v, env, &mut found);
        }
        found.sort();
        found.dedup();
        for (t, certain) in &found {
            self.access(out, None, Some(t.clone()), op, *certain, n, env);
        }
        // A session call whose model we could not work out still hits the database.
        if found.is_empty()
            && lib
            && ext.is_some_and(|s| s.contains("ession") && !is_result(s))
            && matches!(name, "add" | "add_all" | "merge" | "delete" | "query" | "get")
        {
            let mut g = Vec::new();
            if self.generic(env, &mut g) {
                for (t, certain) in g {
                    self.access(out, None, Some(t), op, certain, n, env);
                }
            } else {
                self.access(out, None, None, op, true, n, env);
            }
        }
    }

    fn file_driver(&self, file: usize) -> Option<Engine> {
        self.t.ix.syms[file].values().find_map(|s| match s {
            Sym::ImportModule { path, .. } | Sym::ImportName { path, .. } if path.level == 0 => {
                driver_engine(path.parts.first()?)
            }
            _ => None,
        })
    }

    fn raw_sql(&self, n: Node<'a>, name: &str, ext: Option<&str>, env: &Env, out: &mut Facts) {
        if !EXEC.contains(&name) {
            return;
        }
        let arg = args(n).into_iter().find(|a| a.kind() != "keyword_argument").or_else(|| {
            ["query", "sql", "statement", "stmt"]
                .iter()
                .find_map(|k| self.keyword(n, env.file, k))
        });
        let Some(arg) = arg else { return };
        // SQLAlchemy sits on the service's database, whatever else is imported.
        let engine = match ext {
            Some(s) if is_sql_lib(s) => driver_engine(s),
            _ => self.file_driver(env.file),
        };
        match self.t.infer(arg, env) {
            Ty::Str(s) if sql::looks_like_sql(&s) => {
                let t = sql::tables(&s);
                if t.is_empty() {
                    self.access(out, engine, None, Op::Read, true, n, env);
                }
                for (t, op) in t {
                    self.access(out, engine, Some(t), op, true, n, env);
                }
            }
            // Already recorded where the statement was built.
            Ty::Query(_) | Ty::Table(_) => {}
            _ => {
                let run = matches!(
                    name,
                    "execute" | "executemany" | "fetch" | "fetchrow" | "fetchval" | "fetch_all"
                        | "fetch_one" | "fetch_val"
                );
                // Skip when the statement was built by a SQLAlchemy helper here.
                let built = out.db.iter().any(|a| a.engine.is_none());
                if run && ext.is_some_and(|s| is_sql_lib(s) && !is_result(s)) && !built {
                    self.access(out, engine, None, Op::Unknown, true, n, env);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn mongo(
        &self,
        n: Node<'a>,
        f: Node<'a>,
        name: &str,
        ext: Option<&str>,
        recv: &Ty,
        env: &Env,
        out: &mut Facts,
    ) {
        let op = if MONGO_READ.contains(&name) {
            Op::Read
        } else if MONGO_WRITE.contains(&name) {
            Op::Write
        } else {
            return;
        };
        if let Some(s) = ext {
            let segs: Vec<&str> = s.split('.').collect();
            let lib = s.starts_with("pymongo") || s.starts_with("motor");
            // What is left after the client / database / collection object.
            let skip = segs.iter().enumerate().find_map(|(i, x)| match *x {
                "MongoClient()" | "AsyncIOMotorClient()" | "AsyncMongoClient()" => Some((i, 2)),
                "AsyncIOMotorDatabase()" | "Database()" | "AsyncDatabase()" if lib => Some((i, 1)),
                "AsyncIOMotorCollection()" | "Collection()" | "AsyncCollection()" if lib => {
                    Some((i, 0))
                }
                _ => None,
            });
            if let Some((i, depth)) = skip {
                let rest = &segs[i + 1..];
                // an intermediate call means this is a cursor, not a collection
                if rest.iter().any(|x| x.ends_with("()")) {
                    return;
                }
                let coll = match depth {
                    0 => None,
                    d if rest.len() > d => {
                        Some(rest[d - 1..rest.len() - 1].join(".").replace('·', "."))
                    }
                    _ => return,
                };
                return self.access(out, Some(Engine::Mongodb), coll, op, true, n, env);
            }
        }
        let guess = self.mongo_used
            && mongo_distinctive(name)
            && f.kind() == "attribute"
            && matches!(recv, Ty::Unknown | Ty::Ext(_));
        if !guess {
            return;
        }
        let coll = f.child_by_field_name("object").map(|o| match o.kind() {
            "subscript" => o
                .child_by_field_name("subscript")
                .map(|k| self.t.const_str(k, env))
                .unwrap_or_default(),
            "attribute" => o
                .child_by_field_name("attribute")
                .map(|a| self.t.text(env.file, a).to_string())
                .unwrap_or_default(),
            _ => self.t.text(env.file, o).to_string(),
        });
        self.access(out, Some(Engine::Mongodb), coll, op, true, n, env);
    }

    fn redis(&self, n: Node<'a>, name: &str, s: &str, env: &Env, out: &mut Facts) {
        let lib = s.starts_with("redis.") || s.starts_with("aioredis.");
        // Only on a connection: `cache.hgetall(k).keys()` reads a result.
        let on_client = owner(s).is_some_and(|o| {
            o.ends_with("Redis()") || matches!(o, "from_url()" | "pipeline()" | "RedisCluster()")
        });
        if !lib || !on_client {
            return;
        }
        let op = if REDIS_READ.contains(&name) {
            Op::Read
        } else if REDIS_WRITE.contains(&name) {
            Op::Write
        } else {
            return;
        };
        let key = args(n)
            .into_iter()
            .find(|a| a.kind() != "keyword_argument")
            .or_else(|| self.keyword(n, env.file, "name"))
            .map(|a| self.t.const_str(a, env));
        self.access(out, Some(Engine::Redis), key, op, true, n, env);
    }

    fn http(&self, n: Node<'a>, name: &str, s: &str, env: &Env, out: &mut Facts) {
        let lib = ["requests.", "httpx.", "aiohttp.", "urllib.request.", "urllib3."]
            .iter()
            .any(|p| s.starts_with(p));
        if !lib || !HTTP.contains(&name) || !is_client(s) {
            return;
        }
        let pos: Vec<Node<'a>> =
            args(n)
                .into_iter()
                .filter(|a| !a.kind().ends_with("_splat") && a.kind() != "keyword_argument")
                .collect();
        let has_method = matches!(name, "request" | "stream");
        let method = if has_method {
            pos.first()
                .copied()
                .or_else(|| self.keyword(n, env.file, "method"))
                .map(|m| self.t.const_str(m, env).to_uppercase())
                .unwrap_or_else(|| "ANY".into())
        } else if name.starts_with("url") || name == "ws_connect" {
            "GET".into()
        } else {
            name.to_uppercase()
        };
        let url = pos
            .get(has_method as usize)
            .copied()
            .or_else(|| self.keyword(n, env.file, "url"))
            .map(|u| self.t.const_str(u, env))
            .unwrap_or_else(|| "unknown URL".into());
        out.http.push(HttpCall {
            method,
            url,
            line: n.start_position().row + 1,
            text: self.snippet(env.file, n),
        });
    }
}
