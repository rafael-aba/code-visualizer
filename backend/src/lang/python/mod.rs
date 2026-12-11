//! Python front end: FastAPI routes; SQLAlchemy/SQLModel, raw SQL drivers,
//! PyMongo/Motor and redis-py.

mod db;
mod index;
mod infer;
#[cfg(test)]
mod tests;

use crate::ir::*;
use crate::lang::{GENERIC, one_line};
use crate::project::{Project, is_test_path};
use index::*;
use infer::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

const VERBS: &[&str] = &["get", "post", "put", "patch", "delete", "head", "options", "trace"];

type RouterKey = (usize, usize);

#[derive(Default)]
struct Routing<'a> {
    includes: Vec<Include<'a>>,
    routes: Vec<Route<'a>>,
}

struct Include<'a> {
    parent: RouterKey,
    child: RouterKey,
    prefix: String,
    deps: Vec<(Node<'a>, usize)>,
}

struct Route<'a> {
    router: RouterKey,
    methods: Vec<String>,
    path: String,
    func: usize,
    response: Option<(Node<'a>, usize)>,
    deps: Vec<(Node<'a>, usize)>,
}

/// An app or router passed in as a parameter: we cannot tell which one.
const ANON: usize = usize::MAX;

struct Analyzer<'a> {
    t: Infer<'a>,
    routing: RefCell<Routing<'a>>,
    mongo_used: bool,
    services: Vec<String>,
}

pub fn analyze(project: &Project, out: &mut Program) {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .expect("python grammar");
    let mut files = Vec::new();
    for (path, src) in &project.files {
        if !path.ends_with(".py") || is_test_path(path) {
            continue;
        }
        let Some(tree) = parser.parse(src, None) else { continue };
        let mut parts: Vec<String> =
            path.trim_end_matches(".py").split('/').map(str::to_string).collect();
        let is_init = parts.last().is_some_and(|p| p == "__init__");
        if is_init {
            parts.pop();
        }
        files.push(PyFile { path: path.clone(), src: src.clone(), tree, parts, is_init });
    }
    if files.is_empty() {
        return;
    }
    let ix = link(Index::build(&files));
    let mongo_used = files
        .iter()
        .any(|f| f.src.contains("pymongo") || f.src.contains("motor.motor_asyncio"));
    let services = files.iter().map(|f| project.service_of(&f.path)).collect();
    let a = Analyzer {
        t: Infer::new(ix),
        routing: Default::default(),
        mongo_used,
        services,
    };
    a.run(out);
    for s in &a.services {
        out.engines.entry(s.clone()).or_insert_with(|| project.sql_engine(s));
    }
}

/// Connects classes to their bases and works out what each class is.
fn link(ix: Index) -> Index {
    let t = Infer::new(ix);
    let mut links = Vec::new();
    for c in &t.ix.classes {
        let env = Env { file: c.file, ..Default::default() };
        let (mut ids, mut ext) = (Vec::new(), Vec::new());
        for b in &c.bases {
            match t.infer(*b, &env) {
                Ty::Cls(i) => ids.push(i),
                Ty::Ext(s) => ext.push(s),
                _ => ext.push(t.text(c.file, *b).to_string()),
            }
        }
        links.push((ids, ext));
    }
    let mut ix = t.ix;
    for (i, (ids, ext)) in links.into_iter().enumerate() {
        for b in &ids {
            if *b != i {
                ix.classes[*b].subclasses.push(i);
            }
        }
        ix.classes[i].base_ids = ids;
        ix.classes[i].ext_bases = ext;
    }

    // Structural typing: anything with all of a Protocol's methods implements it.
    let protocols: Vec<usize> = (0..ix.classes.len())
        .filter(|i| {
            let c = &ix.classes[*i];
            !c.methods.is_empty() && c.ext_bases.iter().any(|b| b.contains("Protocol"))
        })
        .collect();
    for p in protocols {
        let names: Vec<String> = ix.classes[p].methods.keys().cloned().collect();
        for i in 0..ix.classes.len() {
            let is_protocol = ix.classes[i].ext_bases.iter().any(|b| b.contains("Protocol"));
            if i != p
                && !is_protocol
                && !ix.classes[p].subclasses.contains(&i)
                && names.iter().all(|n| ix.find_method(i, n).is_some())
            {
                ix.classes[p].subclasses.push(i);
            }
        }
    }

    for i in 0..ix.classes.len() {
        let table = table_name(&ix, i);
        ix.classes[i].table = table;
        let is_enum = ix.has_ext_base(i, |b| {
            matches!(last_seg(b), "Enum" | "StrEnum" | "IntEnum" | "Flag" | "IntFlag")
        });
        let c = &ix.classes[i];
        let is_model = c.table.is_some()
            || ix.has_ext_base(i, |b| {
                matches!(last_seg(b), "BaseModel" | "SQLModel" | "TypedDict" | "NamedTuple")
            })
            || c.decorators
                .iter()
                .any(|d| ix.files[c.file].text(*d).contains("dataclass"));
        ix.classes[i].kind = if is_enum {
            ClassKind::Enum
        } else if is_model {
            ClassKind::Model
        } else {
            ClassKind::Class
        };
    }
    ix
}

fn table_name(ix: &Index, i: usize) -> Option<String> {
    let c = &ix.classes[i];
    let f = &ix.files[c.file];
    let own = c.attrs.iter().find(|a| a.name == "__tablename__").and_then(|a| {
        let v = a.value?;
        (v.kind() == "string").then(|| f.text(v).trim_matches(['"', '\'']).to_string())
    });
    if own.is_some() {
        return own;
    }
    let table_kw = c.keywords.iter().any(|(k, v)| k == "table" && f.text(*v) == "True");
    if table_kw {
        return Some(c.name.to_lowercase());
    }
    let mapped = c.attrs.iter().any(|a| {
        a.value.is_some_and(|v| {
            let t = f.text(v);
            let t = t.split('(').next().unwrap_or("");
            matches!(last_seg(t), "Column" | "mapped_column")
        })
    });
    let is_abstract = c.attrs.iter().any(|a| a.name == "__abstract__");
    let is_orm = ix.has_ext_base(i, is_sqlalchemy);
    (mapped && is_orm && !is_abstract && !c.base_ids.is_empty()).then(|| c.name.to_lowercase())
}

/// Parameters FastAPI and Starlette supply, rather than the caller.
fn is_framework(s: &str) -> bool {
    (s.starts_with("fastapi") || s.starts_with("starlette"))
        && matches!(
            last_seg(s),
            "Request()" | "Response()" | "BackgroundTasks()" | "WebSocket()" | "HTTPConnection()"
        )
}

#[derive(Default)]
struct Facts {
    calls: Vec<Call>,
    db: Vec<DbAccess>,
    http: Vec<HttpCall>,
}

impl<'a> Analyzer<'a> {
    fn run(&self, out: &mut Program) {
        let ix = &self.t.ix;
        // Module level: only interesting for router wiring.
        for i in 0..ix.files.len() {
            let mut env = Env { file: i, ..Default::default() };
            self.walk(ix.files[i].tree.root_node(), &mut env, &mut Facts::default());
        }
        for i in 0..ix.funcs.len() {
            self.routes_of(i);
            let f = self.function(i);
            out.functions.push(f);
        }
        for i in 0..ix.classes.len() {
            out.classes.push(self.class(i));
        }
        self.endpoints(out);
    }

    fn snippet(&self, file: usize, n: Node<'a>) -> String {
        one_line(self.t.text(file, n))
    }

    /// Of a definition together with its decorators.
    fn fingerprint(&self, file: usize, n: Node<'a>) -> u64 {
        let whole = n.parent().filter(|p| p.kind() == "decorated_definition").unwrap_or(n);
        fingerprint(self.t.text(file, whole))
    }

    fn type_ref(&self, n: Node<'a>, file: usize) -> (TypeRef, AnnInfo<'a>) {
        let mut info = AnnInfo::default();
        self.t.ann(n, file, &mut info);
        let r = TypeRef {
            text: self.snippet(file, n),
            models: info.models.iter().map(|c| self.t.ix.classes[*c].id.clone()).collect(),
        };
        (r, info)
    }

    // ---- functions ---------------------------------------------------------

    fn function(&self, i: usize) -> Function {
        let ix = &self.t.ix;
        let f = &ix.funcs[i];
        let file = f.file;
        let mut facts = Facts::default();
        let mut env = self.t.param_env(i);
        let line = f.node.start_position().row + 1;
        let mut params = Vec::new();

        for (k, p) in f.params.iter().enumerate() {
            if k == 0 && f.class.is_some() && !f.is_static {
                continue;
            }
            if p.name == "*" || p.name == "/" {
                continue;
            }
            let mut ty = TypeRef::default();
            if let Some(a) = p.ann {
                let (r, info) = self.type_ref(a, file);
                for (d, dfile) in &info.depends {
                    self.dependency(*d, *dfile, a.start_position().row + 1, &mut facts);
                }
                ty = r;
            }
            if let Some(d) = p.default {
                if d.kind() == "call"
                    && d.child_by_field_name("function")
                        .is_some_and(|x| is_depends(self.t.text(file, x)))
                {
                    let target = self.t.depends_arg(d, file).or(p.ann);
                    if let Some(x) = target {
                        self.dependency(x, file, d.start_position().row + 1, &mut facts);
                    }
                }
            }
            params.push(Param {
                name: p.name.clone(),
                ty,
                default: p.default.map(|d| self.snippet(file, d)),
            });
        }

        let mut returns = TypeRef::default();
        if let Some(r) = f.node.child_by_field_name("return_type") {
            returns = self.type_ref(r, file).0;
        } else {
            // Not annotated: say what we worked out, if it was something.
            for t in self.t.return_ty(i).variants() {
                let (c, list) = match t {
                    Ty::Inst { class, .. } => (*class, false),
                    Ty::List(e) => match **e {
                        Ty::Inst { class, .. } => (class, true),
                        _ => continue,
                    },
                    _ => continue,
                };
                let cls = &ix.classes[c];
                let name = if list { format!("list[{}]", cls.name) } else { cls.name.clone() };
                if !returns.text.is_empty() {
                    returns.text.push_str(" | ");
                }
                returns.text.push_str(&name);
                returns.models.push(cls.id.clone());
            }
        }

        // A repo decorator wraps the function, so its code runs too.
        for d in &f.decorators {
            let target = if d.kind() == "call" { d.child_by_field_name("function") } else { Some(*d) };
            if let Some(x) = target {
                let env = Env { file, func: f.parent, ..Default::default() };
                if let Ty::Func { ids, .. } = self.t.infer(x, &env)
                    && !self.t.text(file, x).contains(".setter")
                {
                    for id in ids {
                        if id != i && !ix.funcs[id].is_property {
                            self.call_edge(&mut facts, id, true, d.start_position().row + 1, self.snippet(file, *d));
                        }
                    }
                }
            }
        }

        if let Some(b) = f.node.child_by_field_name("body") {
            self.walk(b, &mut env, &mut facts);
        }

        Function {
            id: f.id.clone(),
            label: match f.class {
                Some(c) => format!("{}.{}", ix.classes[c].name, f.name),
                None => f.name.clone(),
            },
            file: ix.files[file].path.clone(),
            line,
            end_line: f.node.end_position().row + 1,
            hash: self.fingerprint(file, f.node),
            service: self.services[file].clone(),
            params,
            returns,
            calls: facts.calls,
            db: facts.db,
            http: facts.http,
        }
    }

    fn call_edge(&self, out: &mut Facts, id: usize, certain: bool, line: usize, text: String) {
        out.calls.push(Call {
            target: self.t.ix.funcs[id].id.clone(),
            certain,
            line,
            text,
        });
    }

    /// `Depends(x)`: FastAPI calls x before the function runs.
    fn dependency(&self, x: Node<'a>, file: usize, line: usize, out: &mut Facts) {
        let mut env = Env { file, ..Default::default() };
        let text = format!("Depends({})", self.snippet(file, x));
        self.invoke(&self.t.infer(x, &env), true, line, &text, out);
        // Depends(make_dep(...)) runs the factory as well
        self.walk(x, &mut env, out);
    }

    /// Records a call to whatever `t` is.
    fn invoke(&self, t: &Ty, certain: bool, line: usize, text: &str, out: &mut Facts) {
        match t {
            Ty::Func { ids, certain: c } => {
                for id in ids {
                    self.call_edge(out, *id, certain && *c, line, text.to_string());
                }
            }
            Ty::Cls(c) => {
                for init in ["__init__", "__post_init__"] {
                    if let Some(m) = self.t.ix.find_method(*c, init) {
                        self.call_edge(out, m, certain, line, text.to_string());
                    }
                }
            }
            Ty::Inst { class, exact } => {
                if let Some(t) = self.t.dispatch(*class, *exact, "__call__") {
                    self.invoke(&t, certain, line, text, out);
                }
            }
            Ty::Union(v) => {
                let callable = v
                    .iter()
                    .filter(|t| matches!(t, Ty::Func { .. } | Ty::Cls(_) | Ty::Inst { .. }))
                    .count();
                for t in v {
                    self.invoke(t, certain && callable < 2, line, text, out);
                }
            }
            _ => {}
        }
    }

    fn walk(&self, n: Node<'a>, env: &mut Env, out: &mut Facts) {
        match n.kind() {
            "function_definition" | "class_definition" | "decorated_definition" => return,
            // The bindings come after the body in the source but before it in scope.
            "list_comprehension" | "set_comprehension" | "dictionary_comprehension"
            | "generator_expression" => {
                let mut inner = env.clone();
                let (clauses, rest): (Vec<_>, Vec<_>) = named(n)
                    .into_iter()
                    .partition(|c| matches!(c.kind(), "for_in_clause" | "if_clause"));
                for c in clauses.into_iter().chain(rest) {
                    self.walk(c, &mut inner, out);
                }
                return;
            }
            "call" => self.call(n, env, out),
            "attribute" => {
                let is_callee = n
                    .parent()
                    .is_some_and(|p| p.kind() == "call" && p.child_by_field_name("function") == Some(n));
                if !is_callee {
                    self.property(n, env, out);
                    self.reference(n, env, out);
                }
            }
            "identifier" => self.reference(n, env, out),
            _ => {}
        }
        // Bind after visiting the right-hand side, before visiting the body.
        match n.kind() {
            "for_statement" => {
                if let Some(r) = n.child_by_field_name("right") {
                    self.walk(r, env, out);
                }
                self.t.bind(n, env);
                for k in ["body", "alternative"] {
                    if let Some(b) = n.child_by_field_name(k) {
                        self.walk(b, env, out);
                    }
                }
            }
            _ => {
                for c in named(n) {
                    self.walk(c, env, out);
                }
                self.t.bind(n, env);
            }
        }
    }

    /// A function passed around as a value: handed to a background task,
    /// returned from a factory, picked by a conditional. Assume it gets called.
    fn reference(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let Some(p) = n.parent() else { return };
        let is_value = match p.kind() {
            "return_statement" | "conditional_expression" | "list" | "tuple" => true,
            "argument_list" => !p.parent().is_some_and(|c| {
                // Depends(f) is handled as a dependency
                c.child_by_field_name("function")
                    .is_some_and(|f| is_depends(self.t.text(env.file, f)))
            }),
            "keyword_argument" | "pair" => p.child_by_field_name("value") == Some(n),
            "assignment" => p.child_by_field_name("right") == Some(n),
            _ => false,
        };
        if !is_value {
            return;
        }
        if let Ty::Func { ids, certain } = self.t.infer(n, env)
            && !self.t.ix.funcs[ids[0]].is_property
        {
            let line = n.start_position().row + 1;
            for id in ids {
                self.call_edge(out, id, certain, line, self.snippet(env.file, p));
            }
        }
    }

    fn property(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let (Some(o), Some(a)) =
            (n.child_by_field_name("object"), n.child_by_field_name("attribute"))
        else {
            return;
        };
        if let Ty::Inst { class, exact } = self.t.infer(o, env)
            && let Some(Ty::Func { ids, certain }) =
                self.t.dispatch(class, exact, self.t.text(env.file, a))
            && self.t.ix.funcs[ids[0]].is_property
        {
            for id in ids {
                let line = n.start_position().row + 1;
                self.call_edge(out, id, certain, line, self.snippet(env.file, n));
            }
        }
    }

    fn call(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let Some(f) = n.child_by_field_name("function") else { return };
        let line = n.start_position().row + 1;
        let ft = self.t.infer(f, env);
        let text = self.snippet(env.file, n);
        let method = f
            .child_by_field_name("attribute")
            .map(|a| self.t.text(env.file, a))
            .unwrap_or("");
        let recv = f
            .child_by_field_name("object")
            .map(|o| self.t.infer(o, env))
            .unwrap_or(Ty::Unknown);

        self.invoke(&ft, true, line, &text, out);

        if matches!(method, "include_router" | "mount" | "add_api_route") {
            self.wire(n, method, &recv, env);
        }

        self.data_access(n, f, method, &ft, &recv, env, out);

        // Nothing known about the receiver: match on the method name alone.
        if !method.is_empty()
            && !ft.known()
            && !recv.known()
            && method.len() >= 5
            && (method == "create" || !GENERIC.contains(&method))
            && let Some(c) = self.t.ix.methods_by_name.get(method)
        {
            let service = &self.services[env.file];
            let c: Vec<usize> = c
                .iter()
                .copied()
                .filter(|i| {
                    let g = &self.t.ix.funcs[*i];
                    !g.is_abstract && !g.is_property && self.services[g.file] == *service
                })
                .collect();
            if (1..=4).contains(&c.len()) {
                for id in c {
                    self.call_edge(out, id, false, line, text.clone());
                }
            }
        }
    }

    // ---- routes ------------------------------------------------------------

    fn router_keys(&self, t: &Ty, file: usize) -> Vec<RouterKey> {
        t.variants()
            .into_iter()
            .filter_map(|t| match t {
                Ty::Router(f, b) => Some((*f, *b)),
                Ty::Ext(s) if is_router_ctor(s.trim_end_matches("()")) => Some((file, ANON)),
                Ty::List(e) => match **e {
                    Ty::Router(f, b) => Some((f, b)),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn keyword(&self, call: Node<'a>, file: usize, name: &str) -> Option<Node<'a>> {
        args(call).into_iter().find_map(|a| {
            if a.kind() == "keyword_argument"
                && self.t.text(file, a.child_by_field_name("name")?) == name
            {
                a.child_by_field_name("value")
            } else {
                None
            }
        })
    }

    /// The x of every `Depends(x)` in a `dependencies=[...]` argument.
    fn dep_list(&self, call: Node<'a>, file: usize) -> Vec<(Node<'a>, usize)> {
        let Some(l) = self.keyword(call, file, "dependencies") else { return Vec::new() };
        named(l)
            .into_iter()
            .filter(|c| c.kind() == "call")
            .filter_map(|c| self.t.depends_arg(c, file))
            .map(|d| (d, file))
            .collect()
    }

    fn wire(&self, n: Node<'a>, method: &str, recv: &Ty, env: &Env) {
        let parents = self.router_keys(recv, env.file);
        if parents.is_empty() {
            return;
        }
        let a: Vec<Node<'a>> =
            args(n).into_iter().filter(|x| x.kind() != "keyword_argument").collect();
        let kw = |k: &str| self.keyword(n, env.file, k);
        match method {
            "include_router" => {
                let Some(c) = a.first().copied().or(kw("router")) else { return };
                let prefix = kw("prefix").map(|p| self.t.const_str(p, env)).unwrap_or_default();
                for child in self.router_keys(&self.t.infer(c, env), env.file) {
                    for parent in &parents {
                        self.routing.borrow_mut().includes.push(Include {
                            parent: *parent,
                            child,
                            prefix: prefix.clone(),
                            deps: self.dep_list(n, env.file),
                        });
                    }
                }
            }
            "mount" => {
                let (Some(p), Some(c)) =
                    (a.first().copied().or(kw("path")), a.get(1).copied().or(kw("app")))
                else {
                    return;
                };
                let prefix = self.t.const_str(p, env);
                for child in self.router_keys(&self.t.infer(c, env), env.file) {
                    for parent in &parents {
                        self.routing.borrow_mut().includes.push(Include {
                            parent: *parent,
                            child,
                            prefix: prefix.clone(),
                            deps: Vec::new(),
                        });
                    }
                }
            }
            _ => {
                let (Some(p), Some(h)) =
                    (a.first().copied().or(kw("path")), a.get(1).copied().or(kw("endpoint")))
                else {
                    return;
                };
                let Ty::Func { ids, .. } = self.t.infer(h, env) else { return };
                for parent in parents {
                    let r = self.route(n, env, parent, &["get".into()], Some(p), ids[0]);
                    self.routing.borrow_mut().routes.push(r);
                }
            }
        }
    }

    fn route(
        &self,
        call: Node<'a>,
        env: &Env,
        router: RouterKey,
        default: &[String],
        path: Option<Node<'a>>,
        func: usize,
    ) -> Route<'a> {
        let methods = match self.keyword(call, env.file, "methods") {
            Some(l) => named(l).into_iter().map(|m| self.t.const_str(m, env)).collect(),
            None => default.to_vec(),
        };
        Route {
            router,
            methods: methods.into_iter().map(|m| m.to_uppercase()).collect(),
            path: path.map(|p| self.t.const_str(p, env)).unwrap_or_default(),
            func,
            response: self
                .keyword(call, env.file, "response_model")
                .filter(|r| r.kind() != "none")
                .map(|r| (r, env.file)),
            deps: self.dep_list(call, env.file),
        }
    }

    /// Route decorators on one function.
    fn routes_of(&self, i: usize) {
        let f = &self.t.ix.funcs[i];
        if f.decorators.is_empty() {
            return;
        }
        let mut env = match f.parent {
            Some(p) => self.t.fn_env(p),
            None => Env::default(),
        };
        env.file = f.file;
        for d in &f.decorators {
            if d.kind() != "call" {
                continue;
            }
            let Some(x) = d.child_by_field_name("function") else { continue };
            let (Some(o), Some(a)) =
                (x.child_by_field_name("object"), x.child_by_field_name("attribute"))
            else {
                continue;
            };
            let verb = self.t.text(f.file, a);
            let default: Vec<String> = match verb {
                v if VERBS.contains(&v) => vec![v.to_string()],
                "api_route" => vec!["get".to_string()],
                _ => continue,
            };
            let path = args(*d)
                .into_iter()
                .find(|x| x.kind() != "keyword_argument")
                .or_else(|| self.keyword(*d, f.file, "path"));
            for key in self.router_keys(&self.t.infer(o, &env), f.file) {
                let r = self.route(*d, &env, key, &default, path, i);
                self.routing.borrow_mut().routes.push(r);
            }
        }
    }

    /// The `APIRouter(...)` / `FastAPI(...)` call a key stands for.
    fn router_call(&self, k: RouterKey) -> Option<Node<'a>> {
        if k.1 == ANON {
            return None;
        }
        let root = self.t.ix.files[k.0].tree.root_node();
        let mut n = root.descendant_for_byte_range(k.1, k.1)?;
        while n.kind() != "call" {
            n = n.parent()?;
        }
        Some(n)
    }

    fn router_prefix(&self, k: RouterKey) -> String {
        let Some(c) = self.router_call(k) else { return String::new() };
        let env = Env { file: k.0, ..Default::default() };
        let is_app = c
            .child_by_field_name("function")
            .is_some_and(|f| last_seg(self.t.text(k.0, f)) == "FastAPI");
        if is_app {
            return String::new();
        }
        self.keyword(c, k.0, "prefix")
            .map(|p| self.t.const_str(p, &env))
            .unwrap_or_default()
    }

    /// Every (prefix, dependencies) a router is reachable under.
    fn mounts(
        &self,
        k: RouterKey,
        seen: &mut HashSet<RouterKey>,
    ) -> Vec<(String, Vec<(Node<'a>, usize)>)> {
        let own = self.router_prefix(k);
        let own_deps = self.router_call(k).map(|c| self.dep_list(c, k.0)).unwrap_or_default();
        if !seen.insert(k) {
            return Vec::new();
        }
        let parents: Vec<(RouterKey, String, Vec<(Node<'a>, usize)>)> = self
            .routing
            .borrow()
            .includes
            .iter()
            .filter(|i| i.child == k)
            .map(|i| (i.parent, i.prefix.clone(), i.deps.clone()))
            .collect();
        let mut out = Vec::new();
        for (p, prefix, deps) in parents {
            for (base, bdeps) in self.mounts(p, seen) {
                let mut d = bdeps;
                d.extend(deps.iter().cloned());
                d.extend(own_deps.iter().cloned());
                out.push((format!("{base}{prefix}{own}"), d));
            }
        }
        seen.remove(&k);
        if out.is_empty() {
            out.push((own, own_deps));
        }
        out
    }

    /// What a route's caller sends, and what it gets back.
    fn contract(&self, r: &Route<'a>, out: &Program) -> (Vec<Param>, Vec<TypeRef>) {
        let f = &self.t.ix.funcs[r.func];
        let mut request = Vec::new();
        for (i, p) in f.params.iter().enumerate() {
            let mut info = AnnInfo::default();
            let ty = match p.ann {
                Some(a) => self.t.ann(a, f.file, &mut info),
                None => Ty::Unknown,
            };
            let by_default = p.default.filter(|d| {
                d.kind() == "call"
                    && d.child_by_field_name("function")
                        .is_some_and(|x| is_depends(self.t.text(f.file, x)))
            });
            let dep = info.depends.first().copied().or_else(|| {
                Some((self.t.depends_arg(by_default?, f.file).or(p.ann)?, f.file))
            });
            // Depends(SomeModel) is a form or a set of query parameters.
            let is_input = |(n, file): (Node<'a>, usize)| {
                let n = if n.kind() == "type" { n.named_child(0).unwrap_or(n) } else { n };
                match self.t.infer(n, &Env { file, ..Default::default() }) {
                    Ty::Cls(c) => self.t.ix.classes[c].kind == ClassKind::Model,
                    Ty::Ext(s) => s.contains("RequestForm"),
                    _ => false,
                }
            };
            // FastAPI fills these in itself.
            let injected = dep.is_some_and(|d| !is_input(d))
                || p.name.starts_with('*')
                || matches!(p.name.as_str(), "self" | "cls" | "/")
                || matches!(&ty, Ty::Ext(s) if is_framework(s));
            if injected || (i == 0 && f.class.is_some() && !f.is_static) {
                continue;
            }
            request.push(Param {
                name: p.name.clone(),
                ty: p.ann.map(|a| self.type_ref(a, f.file).0).unwrap_or_default(),
                default: p.default.map(|d| self.snippet(f.file, d)),
            });
        }
        let response = match r.response {
            Some((n, file)) => Some(self.type_ref(n, file).0),
            None => out
                .functions
                .iter()
                .find(|x| x.id == f.id)
                .map(|x| x.returns.clone())
                .filter(|t| !t.text.is_empty() && t.text != "None"),
        };
        (request, response.into_iter().collect())
    }

    fn endpoints(&self, out: &mut Program) {
        let ix = &self.t.ix;
        let mut cache: HashMap<RouterKey, Vec<(String, Vec<(Node<'a>, usize)>)>> = HashMap::new();
        let mut seen = HashSet::new();
        let routing = self.routing.borrow();
        for r in &routing.routes {
            let mounts = cache
                .entry(r.router)
                .or_insert_with(|| self.mounts(r.router, &mut HashSet::new()))
                .clone();
            for (prefix, deps) in mounts {
                let mut path = format!("{prefix}{}", r.path);
                if path.is_empty() {
                    path = "/".into();
                }
                let f = &ix.funcs[r.func];
                let mut facts = Facts::default();
                for (d, file) in deps.iter().chain(&r.deps) {
                    self.dependency(*d, *file, d.start_position().row + 1, &mut facts);
                }
                for m in &r.methods {
                    if !seen.insert((m.clone(), path.clone(), r.func)) {
                        continue;
                    }
                    let (request, response) = self.contract(r, out);
                    out.endpoints.push(Endpoint {
                        method: m.clone(),
                        path: path.clone(),
                        handler: f.id.clone(),
                        service: self.services[f.file].clone(),
                        request,
                        response,
                        extra_calls: facts.calls.clone(),
                    });
                }
            }
        }
    }

    // ---- classes -----------------------------------------------------------

    fn class(&self, i: usize) -> Class {
        let ix = &self.t.ix;
        let c = &ix.classes[i];
        let mut fields: Vec<Field> = Vec::new();
        let mut chain = ix.mro(i);
        chain.reverse();
        for k in chain {
            let k = &ix.classes[k];
            for a in k.attrs.iter().chain(&k.self_attrs) {
                if a.name.starts_with("__") || matches!(a.name.as_str(), "model_config" | "metadata") {
                    continue;
                }
                let ty = match (a.ann, a.value) {
                    (Some(n), _) => self.type_ref(n, k.file).0,
                    (None, Some(v)) if c.kind == ClassKind::Enum => {
                        TypeRef { text: self.snippet(k.file, v), models: vec![] }
                    }
                    (None, Some(v)) if a.func.is_none() && v.kind() == "call" => {
                        // Column(Integer, ...) -> Integer; relationship(...) -> itself
                        let fname = v
                            .child_by_field_name("function")
                            .map(|f| last_seg(self.t.text(k.file, f)))
                            .unwrap_or("");
                        let first = args(v)
                            .into_iter()
                            .find(|x| !matches!(x.kind(), "keyword_argument" | "string"));
                        match first {
                            Some(x) if matches!(fname, "Column" | "mapped_column") => {
                                TypeRef { text: self.snippet(k.file, x), models: vec![] }
                            }
                            _ => TypeRef { text: self.snippet(k.file, v), models: vec![] },
                        }
                    }
                    _ => match self.t.class_attr(i, &a.name) {
                        Ty::Inst { class, .. } => TypeRef {
                            text: ix.classes[class].name.clone(),
                            models: vec![ix.classes[class].id.clone()],
                        },
                        _ => TypeRef::default(),
                    },
                };
                let field = Field { name: a.name.clone(), ty };
                match fields.iter().position(|f| f.name == field.name) {
                    Some(p) => fields[p] = field,
                    None => fields.push(field),
                }
            }
        }
        Class {
            id: c.id.clone(),
            name: c.name.clone(),
            kind: c.kind,
            file: ix.files[c.file].path.clone(),
            line: c.node.start_position().row + 1,
            service: self.services[c.file].clone(),
            fields,
            table: c.table.clone(),
        }
    }
}
