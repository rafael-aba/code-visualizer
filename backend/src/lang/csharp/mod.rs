//! C# front end: ASP.NET controllers; Entity Framework Core, Dapper, ADO.NET and
//! the MongoDB driver.

mod db;
mod index;
mod infer;
mod routes;
#[cfg(test)]
mod tests;

use crate::ir::*;
use crate::lang::one_line;
use crate::project::{Project, is_test_path};
use crate::sql;
use index::*;
use infer::*;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

struct Analyzer<'a> {
    t: Infer<'a>,
    services: Vec<String>,
    /// Entity type -> table.
    tables: HashMap<usize, String>,
    /// Names of properties that are DbSets.
    db_sets: HashSet<String>,
    /// Stored procedures defined in the repo's .sql files, and what they touch.
    procedures: HashMap<String, Vec<(String, Op)>>,
    /// Base address registered for a typed HttpClient.
    base_urls: HashMap<usize, String>,
}

#[derive(Default)]
struct Facts {
    calls: Vec<Call>,
    db: Vec<DbAccess>,
    http: Vec<HttpCall>,
}

pub fn analyze(project: &Project, out: &mut Program) {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&tree_sitter_c_sharp::LANGUAGE.into()).expect("c# grammar");
    let mut files = Vec::new();
    for (path, src) in &project.files {
        let generated =
            [".Designer.cs", ".g.cs", "ModelSnapshot.cs", ".generated.cs"].iter().any(|s| path.ends_with(s));
        if !path.ends_with(".cs") || is_test_path(path) || generated {
            continue;
        }
        // A byte order mark would shift every position on the first line.
        let src = src.trim_start_matches('\u{feff}').to_string();
        let Some(tree) = parser.parse(&src, None) else { continue };
        files.push(CsFile { path: path.clone(), src, tree });
    }
    if files.is_empty() {
        return;
    }
    let t = Infer::new(Index::build(&files));
    let services = files.iter().map(|f| project.service_of(&f.path)).collect();
    let (tables, db_sets) = entities(&t);
    let base_urls = base_urls(&t);
    let a = Analyzer { t, services, tables, db_sets, procedures: procedures(project), base_urls };
    a.run(out);
    for s in &a.services {
        out.engines.entry(s.clone()).or_insert_with(|| project.sql_engine(s));
    }
}

/// Which table each entity lives in: `ToTable`, then `[Table]`, then the name of
/// its DbSet.
fn entities(t: &Infer) -> (HashMap<usize, String>, HashSet<String>) {
    let (mut tables, mut names) = (HashMap::new(), HashSet::new());
    for (c, info) in t.ix.types.iter().enumerate() {
        let is_context = t.is_a(c, db::DB_CONTEXTS);
        for m in &info.members {
            let Some(ty) = m.ty else { continue };
            if let Ty::Ext(e) = t.ty(m.file, Some(c), ty, &Subst::new(), &mut Vec::new())
                && e.name == "DbSet"
            {
                names.insert(m.name.clone());
                if is_context && let Some(Ty::Named { t, .. }) = e.args.first() {
                    tables.entry(*t).or_insert(m.name.clone());
                }
            }
        }
    }
    for (c, info) in t.ix.types.iter().enumerate() {
        for (f, a) in &info.attrs {
            if attr_name(&t.ix.files[*f], *a) == "Table"
                && let Some((_, v)) = routes::attr_args(*a).first()
                && let Ty::Str(s) = t.infer(*v, &Env { file: *f, ..Default::default() })
            {
                tables.insert(c, s);
            }
        }
    }
    for (i, f) in t.ix.files.iter().enumerate() {
        if f.src.contains("ToTable") {
            to_tables(t, i, f.tree.root_node(), &mut tables);
        }
    }
    (tables, names)
}

fn to_tables<'a>(t: &Infer<'a>, file: usize, n: Node<'a>, tables: &mut HashMap<usize, String>) {
    if n.kind() == "invocation_expression"
        && let Some(f) = field(n, "function")
        && field(f, "name").is_some_and(|x| t.text(file, x) == "ToTable")
        && let Some(v) = arguments(n).first().and_then(|a| value_of(*a))
    {
        let class = t.class_at(file, n);
        let env = Env { file, class, ..Default::default() };
        let generic = |x: Node<'a>| {
            x.kind() == "generic_name" && simple_name(&t.ix.files[file], x) == "Entity"
        };
        // modelBuilder.Entity<User>().ToTable("x"), or inside Entity<User>(b => ...)
        let mut entity = field(f, "expression").and_then(|e| find(e, generic));
        let mut cur = n.parent();
        while entity.is_none() && let Some(p) = cur {
            if p.kind() == "invocation_expression"
                && let Some(x) = field(p, "function").and_then(|f| field(f, "name"))
                && generic(x)
            {
                entity = Some(x);
            }
            cur = p.parent();
        }
        let entity = entity.and_then(|g| type_args(g).into_iter().next()).map(|x| {
            t.ty(file, class, x, &Subst::new(), &mut Vec::new())
        });
        // class UserConfiguration : IEntityTypeConfiguration<User>
        let entity = entity.or_else(|| {
            t.ext_bases(class?, &[])
                .into_iter()
                .find(|e| e.name == "IEntityTypeConfiguration")
                .and_then(|e| e.args.into_iter().next())
        });
        if let (Some(Ty::Named { t: e, .. }), Ty::Str(s)) = (entity, t.infer(v, &env)) {
            tables.insert(e, s);
        }
    }
    for c in named(n) {
        to_tables(t, file, c, tables);
    }
}

/// `AddHttpClient<ICatalog, Catalog>(c => c.BaseAddress = new Uri(...))`
fn base_urls(t: &Infer) -> HashMap<usize, String> {
    fn visit<'a>(t: &Infer<'a>, file: usize, n: Node<'a>, out: &mut HashMap<usize, String>) {
        if n.kind() == "invocation_expression"
            && let Some(x) = field(n, "function").and_then(|f| field(f, "name"))
            && simple_name(&t.ix.files[file], x) == "AddHttpClient"
            && let Some(g) = type_args(x).into_iter().next_back()
        {
            let class = t.class_at(file, n);
            let env = Env { file, class, ..Default::default() };
            let set = find(n, |x| {
                x.kind() == "assignment_expression"
                    && field(x, "left").is_some_and(|l| t.text(file, l).ends_with("BaseAddress"))
            });
            if let Ty::Named { t: c, .. } = t.ty(file, class, g, &Subst::new(), &mut Vec::new())
                && let Some(r) = set.and_then(|s| field(s, "right"))
            {
                let url = arguments(r).first().and_then(|a| value_of(*a)).unwrap_or(r);
                out.insert(c, t.string(url, &env));
            }
        }
        for c in named(n) {
            visit(t, file, c, out);
        }
    }
    let mut out = HashMap::new();
    for (i, f) in t.ix.files.iter().enumerate() {
        if f.src.contains("AddHttpClient") {
            visit(t, i, f.tree.root_node(), &mut out);
        }
    }
    out
}

fn procedures(project: &Project) -> HashMap<String, Vec<(String, Op)>> {
    let mut out = HashMap::new();
    let name = regex::Regex::new(
        r"(?i)\bCREATE\s+(?:OR\s+(?:ALTER|REPLACE)\s+)?PROC(?:EDURE)?\s+([\w\[\].]+)",
    )
    .unwrap();
    for (p, src) in &project.files {
        if !p.ends_with(".sql") {
            continue;
        }
        for c in name.captures_iter(src) {
            let start = c.get(0).map(|m| m.end()).unwrap_or(0);
            let body = &src[start..];
            let end = name.find(body).map(|m| m.start()).unwrap_or(body.len());
            out.entry(db::proc_name(&c[1])).or_insert_with(|| sql::tables(&body[..end]));
        }
    }
    out
}

impl<'a> Analyzer<'a> {
    fn run(&self, out: &mut Program) {
        let ix = &self.t.ix;
        let start = out.functions.len();
        for i in 0..ix.funcs.len() {
            out.functions.push(self.function(i));
        }
        self.drop_trivial(&mut out.functions[start..]);

        for i in 0..ix.types.len() {
            out.classes.push(self.class(i));
        }
        let app = self.app_wide();
        for r in routes::find(&self.t) {
            let f = &ix.funcs[r.func];
            let service = self.services[ix.types[r.controller].file].clone();
            let (request, response) = self.contract(r.func);
            let mut extra = Vec::new();
            for (s, id, line, text) in &app {
                if *s == service {
                    extra.push(self.to_call(*id, true, *line, text.clone()));
                }
            }
            for (file, a) in routes::class_attrs(&self.t, r.controller)
                .into_iter()
                .chain(f.attrs.iter().map(|a| (f.file, *a)))
            {
                for id in self.filter_methods(file, f.class, a) {
                    let line = a.start_position().row + 1;
                    extra.push(self.to_call(id, true, line, self.snippet(file, a)));
                }
            }
            out.endpoints.push(Endpoint {
                method: r.method,
                path: r.path,
                handler: f.id.clone(),
                service,
                request,
                response,
                extra_calls: extra,
            });
        }
    }

    /// Property getters and constructors are only worth a block when they call
    /// something themselves.
    fn drop_trivial(&self, functions: &mut [Function]) {
        let ids: HashMap<String, usize> =
            functions.iter().enumerate().map(|(i, f)| (f.id.clone(), i)).collect();
        let minor: Vec<bool> =
            self.t.ix.funcs.iter().map(|f| f.role != Role::Method).collect();
        let mut dull = minor.clone();
        loop {
            let mut changed = false;
            for (i, f) in functions.iter().enumerate() {
                let busy = !f.db.is_empty()
                    || !f.http.is_empty()
                    || f.calls.iter().any(|c| ids.get(&c.target).is_none_or(|t| !dull[*t] && *t != i));
                if dull[i] && busy {
                    dull[i] = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for f in functions.iter_mut() {
            f.calls.retain(|c| ids.get(&c.target).is_none_or(|t| !dull[*t]));
        }
    }

    fn snippet(&self, file: usize, n: Node<'a>) -> String {
        one_line(self.t.text(file, n))
    }

    fn type_ref(&self, file: usize, class: usize, n: Node<'a>) -> TypeRef {
        let mut models = Vec::new();
        self.t.ty(file, Some(class), n, &Subst::new(), &mut models);
        TypeRef {
            text: self.snippet(file, n),
            models: models.iter().map(|t| self.t.ix.types[*t].id.clone()).collect(),
        }
    }

    // ---- functions ---------------------------------------------------------

    fn function(&self, i: usize) -> Function {
        let ix = &self.t.ix;
        let f = &ix.funcs[i];
        let mut facts = Facts::default();
        let mut env = self.t.param_env(i);
        // the body, plus `: base(...)`; not the attributes
        let parts = named(f.node).into_iter().filter(|c| {
            matches!(
                c.kind(),
                "block" | "arrow_expression_clause" | "constructor_initializer" | "accessor_list"
            )
        });
        for c in parts {
            if c.kind() == "accessor_list" {
                for a in named(c) {
                    let get = field(a, "name").is_some_and(|x| self.t.text(f.file, x) == "get");
                    if get && let Some(b) = field(a, "body") {
                        self.walk(b, &mut env, &mut facts);
                    }
                }
            } else {
                self.walk(c, &mut env, &mut facts);
            }
        }
        let params = f
            .params
            .iter()
            .map(|p| Param {
                name: p.name.clone(),
                ty: p.ty.map(|t| self.type_ref(f.file, f.class, t)).unwrap_or_default(),
                default: p.default.map(|d| self.snippet(f.file, d)),
            })
            .collect();
        Function {
            id: f.id.clone(),
            label: f.label.clone(),
            file: ix.files[f.file].path.clone(),
            line: field(f.node, "name").unwrap_or(f.node).start_position().row + 1,
            end_line: f.node.end_position().row + 1,
            hash: fingerprint(self.t.text(f.file, f.node)),
            service: self.services[f.file].clone(),
            params,
            returns: f.ret.map(|r| self.type_ref(f.file, f.class, r)).unwrap_or_default(),
            calls: facts.calls,
            db: facts.db,
            http: facts.http,
        }
    }

    fn to_call(&self, id: usize, certain: bool, line: usize, text: String) -> Call {
        Call { target: self.t.ix.funcs[id].id.clone(), certain, line, text }
    }

    fn call_edge(&self, out: &mut Facts, id: usize, certain: bool, n: Node<'a>, env: &Env) {
        let line = n.start_position().row + 1;
        out.calls.push(self.to_call(id, certain, line, self.snippet(env.file, n)));
    }

    fn walk(&self, n: Node<'a>, env: &mut Env, out: &mut Facts) {
        match n.kind() {
            "invocation_expression" => {
                self.call(n, env, out);
                self.db_set(n, env, out);
                if let Some(f) = field(n, "function") {
                    self.callee(f, env, out);
                }
                for (i, a) in arguments(n).into_iter().enumerate() {
                    match value_of(a) {
                        Some(l) if l.kind() == "lambda_expression" => {
                            let given = self.t.lambda_given(n, i, env);
                            let mut inner = env.clone();
                            self.t.lambda_params(l, &given, &mut inner);
                            if let Some(b) = field(l, "body") {
                                self.walk(b, &mut inner, out);
                            }
                        }
                        Some(v) => self.walk(v, env, out),
                        None => {}
                    }
                }
                // out var x
                for a in arguments(n) {
                    for c in named(a) {
                        self.t.bind(c, env);
                    }
                }
                return;
            }
            "lambda_expression" => {
                let mut inner = env.clone();
                self.t.lambda_params(n, &[], &mut inner);
                if let Some(b) = field(n, "body") {
                    self.walk(b, &mut inner, out);
                }
                return;
            }
            "object_creation_expression" => {
                let t = self.t.infer(n, env);
                self.construct(n, &t, env, out);
                self.creation(n, &t, env, out);
            }
            "implicit_object_creation_expression" => {
                // Foo x = new(...)
                let t = n
                    .parent()
                    .and_then(|v| v.parent())
                    .and_then(|d| field(d, "type"))
                    .map(|t| {
                        self.t.ty(env.file, env.class, t, &Subst::new(), &mut Vec::new())
                    })
                    .unwrap_or(Ty::Unknown);
                self.construct(n, &t, env, out);
            }
            "assignment_expression" => self.command_text(n, env, out),
            "constructor_initializer" => self.base_constructor(n, env, out),
            "member_access_expression" | "identifier" => {
                self.value(n, env, out);
                self.db_set(n, env, out);
            }
            "typeof_expression" | "attribute_list" => return,
            _ => {}
        }
        match n.kind() {
            // Bind a clause before the body it scopes over.
            "foreach_statement" => {
                if let Some(r) = field(n, "right") {
                    self.walk(r, env, out);
                }
                self.t.bind(n, env);
                if let Some(b) = field(n, "body") {
                    self.walk(b, env, out);
                }
            }
            // a.b: only `a` is an expression of its own
            "member_access_expression" => {
                if let Some(e) = field(n, "expression") {
                    self.walk(e, env, out);
                }
            }
            "variable_declaration" => {
                for v in named(n).into_iter().filter(|c| c.kind() == "variable_declarator") {
                    let name = field(v, "name").map(|x| x.id());
                    for c in named(v).into_iter().filter(|c| Some(c.id()) != name) {
                        self.walk(c, env, out);
                    }
                }
                self.t.bind(n, env);
            }
            "from_clause" | "declaration_pattern" | "declaration_expression" => {
                let name = field(n, "name").map(|x| x.id());
                for c in named(n).into_iter().filter(|c| Some(c.id()) != name) {
                    if n.kind() == "from_clause" {
                        self.walk(c, env, out);
                    }
                }
                self.t.bind(n, env);
            }
            "object_creation_expression" | "cast_expression" | "as_expression" => {
                let ty = field(n, "type").map(|x| x.id());
                for c in named(n).into_iter().filter(|c| Some(c.id()) != ty) {
                    self.walk(c, env, out);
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

    /// The part of a call before the parentheses: only what it is called on.
    fn callee(&self, f: Node<'a>, env: &mut Env, out: &mut Facts) {
        match f.kind() {
            "member_access_expression" => {
                if let Some(e) = field(f, "expression") {
                    self.walk(e, env, out);
                }
            }
            "conditional_access_expression" => {
                if let Some(c) = field(f, "condition") {
                    self.walk(c, env, out);
                }
            }
            _ => {}
        }
    }

    fn construct(&self, n: Node<'a>, t: &Ty, env: &Env, out: &mut Facts) {
        let Ty::Named { t, .. } = t else { return };
        let ctors = &self.t.ix.types[*t].ctors;
        if ctors.is_empty() {
            return;
        }
        let f = Func {
            ids: ctors.clone(),
            on: Ty::Unknown,
            targs: Vec::new(),
            exact: true,
            extension: false,
        };
        if let Some(id) = self.t.pick(&f, n, env) {
            self.call_edge(out, id, true, n, env);
        }
    }

    /// `: base(...)`
    fn base_constructor(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let Some(c) = env.class else { return };
        let is_this = self.t.text(env.file, n).contains("this(");
        let target = if is_this {
            Some(c)
        } else {
            self.t.base_tys[c].iter().find_map(|b| match b {
                Ty::Named { t, .. } if self.t.ix.types[*t].shape == Shape::Class => Some(*t),
                _ => None,
            })
        };
        if let Some(t) = target {
            self.construct(n, &Ty::Named { t, args: Vec::new() }, env, out);
        }
    }

    /// A property read, or a method passed around without being called.
    fn value(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let Some(p) = n.parent() else { return };
        if p.kind() == "assignment_expression" && field(p, "left") == Some(n) {
            return;
        }
        let file = &self.t.ix.files[env.file];
        let name = match n.kind() {
            "identifier" => file.text(n),
            _ => field(n, "name").map(|x| simple_name(file, x)).unwrap_or(""),
        };
        if self.t.ix.getters.contains(name) && !env.vars.contains_key(name) {
            let on = match n.kind() {
                "identifier" => env.class.map(|c| self.t.this(c)).unwrap_or(Ty::Unknown),
                _ => field(n, "expression").map(|e| self.t.infer(e, env)).unwrap_or(Ty::Unknown),
            };
            if let Ty::Named { t, args } | Ty::Cls { t, args } = &on
                && let Some((c, _, _)) = self.t.find_member(*t, args, name)
            {
                let (ids, certain) = match self.t.getter(c, name) {
                    Some(g) => (vec![g], true),
                    // declared in an interface: look at who implements it
                    None if self.t.ix.types[c].shape == Shape::Interface => {
                        let mut v: Vec<usize> = self.t.subs[c]
                            .iter()
                            .filter_map(|s| self.t.getter(*s, name))
                            .collect();
                        v.dedup();
                        let certain = v.len() == 1;
                        (if v.len() > 4 { Vec::new() } else { v }, certain)
                    }
                    None => (Vec::new(), false),
                };
                for id in ids {
                    self.call_edge(out, id, certain, n, env);
                }
            }
        }
        let passed = matches!(p.kind(), "argument" | "return_statement" | "arrow_expression_clause")
            || (p.kind() == "assignment_expression" && field(p, "right") == Some(n));
        if passed
            && let Ty::Func(f) = self.t.infer(n, env)
            && let [id] = f.ids[..]
        {
            self.call_edge(out, id, true, p, env);
        }
    }

    fn call(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let Some(f) = field(n, "function") else { return };
        let ft = self.t.infer(f, env);
        let name = called_name(&self.t.ix.files[env.file], f);
        match &ft {
            Ty::Func(func) => {
                let (ids, certain) = self.t.targets(func, n, env);
                for id in &ids {
                    self.call_edge(out, *id, certain, n, env);
                }
                // A module's own dispatcher: module.ExecuteAsync(new SomeCommand())
                if let Some(id) = self.t.pick(func, n, env) {
                    let g = &self.t.ix.funcs[id];
                    let skip = func.extension as usize;
                    for (i, a) in arguments(n).into_iter().enumerate() {
                        let Some(v) = value_of(a) else { continue };
                        let Ty::Named { t, .. } = self.t.infer(v, env) else { continue };
                        let exact = g.params.get(i + skip).and_then(|p| p.ty).is_some_and(|ty| {
                            matches!(
                                self.t.ty(g.file, Some(g.class), ty, &Subst::new(), &mut Vec::new()),
                                Ty::Named { t: x, .. } if x == t
                            )
                        });
                        if !exact && !g.name.starts_with("Handle") {
                            self.send(t, n, env, out);
                        }
                    }
                }
            }
            Ty::ExtMethod { .. } => {
                let base = name.strip_suffix("Async").unwrap_or(name);
                if matches!(base, "Send" | "Publish" | "Query" | "Command" | "Dispatch" | "Execute") {
                    for a in arguments(n).into_iter().take(1) {
                        if let Some(v) = value_of(a)
                            && let Ty::Named { t, .. } = self.t.infer(v, env)
                        {
                            self.send(t, n, env, out);
                        }
                    }
                }
            }
            _ => {}
        }
        self.data_access(n, &ft, name, env, out);
    }

    /// A MediatR-style message goes to whatever handles its type.
    fn send(&self, message: usize, n: Node<'a>, env: &Env, out: &mut Facts) {
        for id in self.t.handler_methods(message) {
            self.call_edge(out, id, true, n, env);
        }
    }

    // ---- filters and middleware --------------------------------------------

    fn entry_points(&self, t: usize) -> Vec<usize> {
        const NAMES: &[&str] = &[
            "Invoke", "InvokeAsync", "OnActionExecuting", "OnActionExecuted", "OnActionExecutionAsync",
            "OnAuthorization", "OnAuthorizationAsync", "OnResultExecuting", "OnResultExecutionAsync",
            "OnException", "OnExceptionAsync", "OnResourceExecuting", "OnResourceExecutionAsync",
        ];
        NAMES
            .iter()
            .flat_map(|n| self.t.methods(t, n))
            .filter(|m| self.t.ix.funcs[*m].has_body && !self.t.ix.funcs[*m].is_empty)
            .collect()
    }

    /// Filters an attribute stands for: itself, or the one it names.
    fn filter_methods(&self, file: usize, class: usize, a: Node<'a>) -> Vec<usize> {
        let f = &self.t.ix.files[file];
        let name = attr_name(f, a);
        let ty = |n: Node<'a>| match self.t.ty(file, Some(class), n, &Subst::new(), &mut Vec::new()) {
            Ty::Named { t, .. } => Some(t),
            _ => None,
        };
        let target = if matches!(name, "ServiceFilter" | "TypeFilter" | "MiddlewareFilter") {
            let generic = field(a, "name").and_then(|n| type_args(n).into_iter().next());
            generic
                .or_else(|| {
                    let v = routes::attr_args(a).first()?.1;
                    if v.kind() == "typeof_expression" { field(v, "type") } else { None }
                })
                .and_then(ty)
        } else {
            let find = |n: &str| self.t.ix.resolve(file, Some(class), &[n.to_string()], 0);
            find(&format!("{name}Attribute")).or_else(|| find(name))
        };
        target.map(|t| self.entry_points(t)).unwrap_or_default()
    }

    /// Middleware and global filters: (service, method, line, text).
    fn app_wide(&self) -> Vec<(String, usize, usize, String)> {
        let mut out = Vec::new();
        for (i, f) in self.t.ix.files.iter().enumerate() {
            if f.src.contains("UseMiddleware") || f.src.contains("Filters") {
                self.app_wide_in(i, f.tree.root_node(), &mut out);
            }
        }
        out
    }

    fn app_wide_in(
        &self,
        file: usize,
        n: Node<'a>,
        out: &mut Vec<(String, usize, usize, String)>,
    ) {
        if n.kind() == "invocation_expression"
            && let Some(f) = field(n, "function")
            && let Some(x) = field(f, "name")
        {
            let name = simple_name(&self.t.ix.files[file], x);
            let on = field(f, "expression").map(|e| self.t.text(file, e)).unwrap_or("");
            let class = self.t.class_at(file, n);
            let env = Env { file, class, ..Default::default() };
            let filter = name == "Add" && on.ends_with("Filters");
            if name == "UseMiddleware" || filter {
                let mut ty = type_args(x).into_iter().next();
                if ty.is_none()
                    && let Some(v) = arguments(n).first().and_then(|a| value_of(*a))
                    && matches!(v.kind(), "typeof_expression" | "object_creation_expression")
                {
                    ty = field(v, "type");
                }
                if let Some(ty) = ty
                    && let Ty::Named { t, .. } =
                        self.t.ty(file, env.class, ty, &Subst::new(), &mut Vec::new())
                {
                    for m in self.entry_points(t) {
                        let line = n.start_position().row + 1;
                        let text = self.snippet(file, n);
                        out.push((self.services[file].clone(), m, line, text));
                    }
                }
            }
        }
        for c in named(n) {
            self.app_wide_in(file, c, out);
        }
    }

    // ---- contracts ---------------------------------------------------------

    fn contract(&self, func: usize) -> (Vec<Param>, Vec<TypeRef>) {
        let f = &self.t.ix.funcs[func];
        let file = &self.t.ix.files[f.file];
        let request = f
            .params
            .iter()
            .filter(|p| !p.attrs.iter().any(|a| attr_name(file, *a) == "FromServices"))
            .filter(|p| {
                let t = p.ty.map(|t| simple_name(file, t)).unwrap_or("");
                !matches!(t, "CancellationToken" | "HttpContext" | "HttpRequest" | "HttpResponse")
            })
            .map(|p| Param {
                name: p.name.clone(),
                ty: p.ty.map(|t| self.type_ref(f.file, f.class, t)).unwrap_or_default(),
                default: p.default.map(|d| self.snippet(f.file, d)),
            })
            .collect();

        let mut response: Vec<TypeRef> = Vec::new();
        // Task<ActionResult<User>> -> User
        let mut ret = f.ret;
        while let Some(r) = ret {
            match (simple_name(file, r), type_args(r).first()) {
                ("Task" | "ValueTask" | "ActionResult", Some(a)) => ret = Some(*a),
                ("Task" | "ValueTask" | "ActionResult" | "IActionResult" | "IResult" | "void"
                | "JsonResult" | "ObjectResult", None) => ret = None,
                _ => {
                    response.push(self.type_ref(f.file, f.class, r));
                    break;
                }
            }
        }
        // [ProducesResponseType(typeof(User), 200)]
        for a in &f.attrs {
            if !matches!(attr_name(file, *a), "ProducesResponseType" | "SwaggerResponse" | "Produces") {
                continue;
            }
            let generic = field(*a, "name").and_then(|n| type_args(n).into_iter().next());
            let of = generic.or_else(|| {
                routes::attr_args(*a).into_iter().find_map(|(_, v)| {
                    if v.kind() == "typeof_expression" { field(v, "type") } else { None }
                })
            });
            if let Some(t) = of {
                response.push(self.type_ref(f.file, f.class, t));
            }
        }
        if response.is_empty() {
            response = self.returned(func);
        }
        let mut seen: Vec<TypeRef> = Vec::new();
        for t in response {
            if !seen.contains(&t) {
                seen.push(t);
            }
        }
        (request, seen)
    }

    /// What an action hands to `Ok(...)`, `Created(...)` and so on.
    fn returned(&self, func: usize) -> Vec<TypeRef> {
        fn visit<'a>(a: &Analyzer<'a>, n: Node<'a>, env: &Env, out: &mut Vec<TypeRef>) {
            if n.kind() == "lambda_expression" {
                return;
            }
            if n.kind() == "invocation_expression" && let Some(f) = field(n, "function") {
                let name = called_name(&a.t.ix.files[env.file], f);
                let i = match name {
                    "Ok" | "Json" | "Accepted" | "Created" | "CreatedAtAction" | "CreatedAtRoute"
                    | "StatusCode" | "BadRequest" | "NotFound" | "Conflict" | "ObjectResult" => {
                        arguments(n).len().checked_sub(1)
                    }
                    _ => None,
                };
                if let Some(v) = i.and_then(|i| value_of(arguments(n)[i])) {
                    let t = a.t.infer(v, env);
                    let (t, list) = match &t {
                        Ty::Ext(e) if e.is_collection() => (elem(&t), true),
                        _ => (t, false),
                    };
                    if let Ty::Named { t, .. } = t {
                        let c = &a.t.ix.types[t];
                        let text =
                            if list { format!("List<{}>", c.name) } else { c.name.clone() };
                        out.push(TypeRef { text, models: vec![c.id.clone()] });
                    }
                }
            }
            for c in named(n) {
                visit(a, c, env, out);
            }
        }
        let mut out = Vec::new();
        visit(self, self.t.ix.funcs[func].node, &self.t.fn_env(func), &mut out);
        out
    }

    // ---- types -------------------------------------------------------------

    fn class(&self, i: usize) -> Class {
        let ix = &self.t.ix;
        let t = &ix.types[i];
        let mut fields: Vec<Field> = Vec::new();
        for (name, v) in &t.values {
            let ty = TypeRef { text: v.clone(), models: Vec::new() };
            fields.push(Field { name: name.clone(), ty });
        }
        let mut bases = self.t.all_bases(i, &[]);
        bases.reverse();
        for (b, _) in bases {
            let info = &ix.types[b];
            if info.shape == Shape::Interface && t.shape != Shape::Interface {
                continue;
            }
            for m in info.members.iter().filter(|m| m.listed) {
                let ty = m.ty.map(|x| self.type_ref(m.file, b, x)).unwrap_or_default();
                let f = Field { name: m.name.clone(), ty };
                match fields.iter().position(|x| x.name == f.name) {
                    Some(p) => fields[p] = f,
                    None => fields.push(f),
                }
            }
            if info.shape == Shape::Interface {
                let mut ms: Vec<usize> = info.methods.values().flatten().copied().collect();
                ms.sort();
                for m in ms {
                    let f = &ix.funcs[m];
                    let params = field(f.node, "parameters").map(|p| self.snippet(f.file, p));
                    let ret = f.ret.map(|r| self.snippet(f.file, r)).unwrap_or_default();
                    let text = format!("{} {}", params.unwrap_or_default(), ret);
                    fields.push(Field {
                        name: f.name.clone(),
                        ty: TypeRef { text, models: Vec::new() },
                    });
                }
            }
        }
        let kind = match t.shape {
            Shape::Enum => ClassKind::Enum,
            Shape::Interface => ClassKind::Interface,
            Shape::Class if t.methods.is_empty() => ClassKind::Model,
            Shape::Class => ClassKind::Class,
        };
        Class {
            id: t.id.clone(),
            name: t.name.clone(),
            kind,
            file: ix.files[t.file].path.clone(),
            line: field(t.node, "name").unwrap_or(t.node).start_position().row + 1,
            service: self.services[t.file].clone(),
            fields,
            table: self.tables.get(&i).cloned(),
        }
    }
}

/// The method name in `a.b.Method<T>`.
fn called_name<'f>(f: &'f CsFile, n: Node) -> &'f str {
    match n.kind() {
        "identifier" | "generic_name" => simple_name(f, n),
        "member_access_expression" | "member_binding_expression" => {
            n.child_by_field_name("name").map(|x| simple_name(f, x)).unwrap_or("")
        }
        "conditional_access_expression" => {
            named(n).last().map(|x| called_name(f, *x)).unwrap_or("")
        }
        _ => "",
    }
}
