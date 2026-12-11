//! Rust front end: Axum, Actix Web and Rocket routes; SQLx, Diesel, SeaORM, and
//! the mongodb and redis crates.

mod db;
mod index;
mod infer;
mod macros;
mod routes;
#[cfg(test)]
mod tests;

use crate::ir::*;
use crate::lang::{GENERIC, one_line};
use crate::project::{Project, is_test_path};
use index::*;
use infer::*;
use std::collections::HashMap;
use tree_sitter::Node;

struct Analyzer<'a> {
    t: Infer<'a>,
    services: Vec<String>,
    /// Struct -> table, for Diesel and SeaORM models.
    tables: HashMap<usize, String>,
    sql_files: Vec<(String, String)>,
}

#[derive(Default)]
struct Facts {
    calls: Vec<Call>,
    db: Vec<DbAccess>,
    http: Vec<HttpCall>,
}

/// Extractors that carry what the caller sent, rather than the app's own state.
const INPUTS: &[&str] = &["Json", "Query", "Path", "Form", "Multipart", "TypedHeader", "Lenient"];

pub fn analyze(project: &Project, out: &mut Program) {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into()).expect("rust grammar");
    let mut files = Vec::new();
    for (path, src) in &project.files {
        if !path.ends_with(".rs") || is_test_path(path) || path.ends_with("/tests.rs") {
            continue;
        }
        let Some(tree) = parser.parse(src, None) else { continue };
        let mut macros = Vec::new();
        macros::parse(&mut parser, src, tree.root_node(), &mut macros);
        files.push(RsFile { path: path.clone(), src: src.clone(), tree, macros });
    }
    if files.is_empty() {
        return;
    }
    let mut crates: Vec<(String, String)> = project
        .files
        .iter()
        .filter(|(p, _)| *p == "Cargo.toml" || p.ends_with("/Cargo.toml"))
        .filter_map(|(p, src)| {
            let dir = p.strip_suffix("Cargo.toml")?.trim_end_matches('/').to_string();
            let package = src.split("[package]").nth(1)?;
            let name = package.lines().find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == "name").then(|| v.trim().trim_matches('"').to_string())
            })?;
            Some((dir, name))
        })
        .collect();
    crates.sort_by_key(|(d, _)| std::cmp::Reverse(d.len()));
    let t = Infer::new(Index::build(&files, &crates));
    let tables = tables(&t);
    let a = Analyzer {
        t,
        services: files.iter().map(|f| project.service_of(&f.path)).collect(),
        tables,
        sql_files: project
            .files
            .iter()
            .filter(|(p, _)| p.ends_with(".sql"))
            .map(|(p, s)| (p.clone(), s.clone()))
            .collect(),
    };
    a.run(out);
    for s in &a.services {
        out.engines.entry(s.clone()).or_insert_with(|| project.sql_engine(s));
    }
}

fn tables(t: &Infer) -> HashMap<usize, String> {
    let mut out = HashMap::new();
    for (i, info) in t.ix.types.iter().enumerate() {
        let f = &t.ix.files[info.file];
        for a in &info.attrs {
            let args = attr_args(f, *a);
            let found = match attr_name(f, *a) {
                "diesel" | "sea_orm" => attr_value(args, "table_name"),
                // older Diesel: #[table_name = "users"]
                "table_name" => {
                    let text = f.text(*a);
                    text.split('"').nth(1).map(str::to_string)
                }
                _ => None,
            };
            if let Some(name) = found {
                out.insert(i, name);
            }
        }
    }
    out
}

impl<'a> Analyzer<'a> {
    fn run(&self, out: &mut Program) {
        let ix = &self.t.ix;
        for i in 0..ix.funcs.len() {
            out.functions.push(self.function(i));
        }
        for i in 0..ix.types.len() {
            out.classes.push(self.class(i));
        }
        for r in routes::find(&self.t) {
            let f = &ix.funcs[r.handler];
            let mut extra: Vec<Call> = r
                .mws
                .iter()
                .map(|m| Call {
                    target: ix.funcs[m.func].id.clone(),
                    certain: true,
                    line: m.line,
                    text: m.text.clone(),
                })
                .collect();
            extra.extend(self.extractors(r.handler));
            let (request, response) = self.contract(r.handler);
            out.endpoints.push(Endpoint {
                method: r.method,
                path: r.path,
                handler: f.id.clone(),
                service: self.services[f.file].clone(),
                request,
                response,
                extra_calls: extra,
            });
        }
    }

    fn snippet(&self, file: usize, n: Node<'a>) -> String {
        one_line(self.t.text(file, n))
    }

    fn type_ref(&self, n: Node<'a>, env: &Env) -> TypeRef {
        let mut models = Vec::new();
        self.t.ty(n, env, &mut models);
        TypeRef {
            text: self.snippet(env.file, n),
            models: models.iter().map(|t| self.t.ix.types[*t].id.clone()).collect(),
        }
    }

    // ---- functions ---------------------------------------------------------

    fn function(&self, i: usize) -> Function {
        let ix = &self.t.ix;
        let f = &ix.funcs[i];
        let mut facts = Facts::default();
        let mut env = self.t.fn_env(i);
        let params = f
            .params
            .iter()
            .map(|(p, ty)| Param {
                name: self.param_name(f.file, *p),
                ty: self.type_ref(*ty, &env),
                default: None,
            })
            .collect();
        let returns = f.ret.map(|r| self.type_ref(r, &env)).unwrap_or_default();
        if let Some(b) = field(f.node, "body") {
            self.walk(b, &mut env, &mut facts);
        }
        Function {
            id: f.id.clone(),
            label: f.label.clone(),
            file: ix.files[f.file].path.clone(),
            line: f.node.start_position().row + 1,
            end_line: f.node.end_position().row + 1,
            hash: self.fingerprint(i),
            service: self.services[f.file].clone(),
            params,
            returns,
            calls: facts.calls,
            db: facts.db,
            http: facts.http,
        }
    }

    /// Of a function and its attributes, where Actix and Rocket keep routes.
    fn fingerprint(&self, i: usize) -> u64 {
        let f = &self.t.ix.funcs[i];
        let mut text: String =
            f.attrs.iter().map(|a| self.t.text(f.file, *a)).collect::<Vec<_>>().join("\n");
        text.push('\n');
        text.push_str(self.t.text(f.file, f.node));
        fingerprint(&text)
    }

    /// `body` in `Json(body): Json<Request>`.
    fn param_name(&self, file: usize, p: Node<'a>) -> String {
        match p.kind() {
            "identifier" => self.t.text(file, p).to_string(),
            "tuple_struct_pattern" => named(p)
                .into_iter()
                .next_back()
                .map(|x| self.param_name(file, x))
                .unwrap_or_default(),
            _ => self.snippet(file, p),
        }
    }

    fn call_edge(&self, out: &mut Facts, id: usize, certain: bool, n: Node<'a>, env: &Env) {
        out.calls.push(Call {
            target: self.t.ix.funcs[id].id.clone(),
            certain,
            line: n.start_position().row + 1,
            text: self.snippet(env.file, n),
        });
    }

    fn walk(&self, n: Node<'a>, env: &mut Env, out: &mut Facts) {
        match n.kind() {
            "function_item" | "use_declaration" | "attribute_item" | "impl_item" => return,
            "macro_invocation" => {
                self.sql_macro(n, env, out);
                for t in self.t.macro_trees(env.file, n) {
                    if let Some(b) = macros::body(t) {
                        let mut inner = env.clone();
                        self.walk(b, &mut inner, out);
                    }
                }
                return;
            }
            "closure_expression" => {
                let given = self.closure_given(n, env);
                let mut inner = env.clone();
                self.t.bind_closure(n, &given, &mut inner);
                if let Some(b) = field(n, "body") {
                    self.walk(b, &mut inner, out);
                }
                return;
            }
            "call_expression" => self.call(n, env, out),
            "identifier" | "scoped_identifier" => {
                self.table_path(n, env, out);
                self.reference(n, env, out);
                return;
            }
            _ => {}
        }
        match n.kind() {
            // Bind a clause before the code it scopes over.
            "for_expression" => {
                if let Some(v) = field(n, "value") {
                    self.walk(v, env, out);
                }
                self.t.bind(n, env);
                if let Some(b) = field(n, "body") {
                    self.walk(b, env, out);
                }
            }
            "let_declaration" | "let_condition" => {
                if let Some(v) = field(n, "value") {
                    self.walk(v, env, out);
                }
                self.t.bind(n, env);
                if let Some(e) = field(n, "alternative") {
                    self.walk(e, env, out);
                }
            }
            "match_expression" => {
                let Some(v) = field(n, "value") else { return };
                self.walk(v, env, out);
                let t = self.t.infer(v, env);
                for arm in field(n, "body").map(named).unwrap_or_default() {
                    let mut inner = env.clone();
                    if let Some(p) = field(arm, "pattern") {
                        self.t.bind_pattern(p, &t, &mut inner);
                    }
                    if let Some(x) = field(arm, "value") {
                        self.walk(x, &mut inner, out);
                    }
                }
            }
            "field_expression" => {
                if let Some(v) = field(n, "value") {
                    self.walk(v, env, out);
                }
            }
            "generic_function" => {
                if let Some(v) = field(n, "function") {
                    self.walk(v, env, out);
                }
            }
            "struct_expression" => {
                if let Some(b) = field(n, "body") {
                    self.walk(b, env, out);
                }
            }
            "field_initializer" => {
                if let Some(v) = field(n, "value") {
                    self.walk(v, env, out);
                }
            }
            _ => {
                for c in named(n) {
                    self.walk(c, env, out);
                }
            }
        }
    }

    /// What a closure passed to a method is called with: `users.iter().map(|u| ...)`.
    fn closure_given(&self, c: Node<'a>, env: &Env) -> Ty {
        let call = c.parent().filter(|p| p.kind() == "arguments").and_then(|p| p.parent());
        let f = call.and_then(|c| field(c, "function"));
        match f.map(|f| self.t.infer(f, env)) {
            Some(Ty::ExtMethod { on, .. }) => on.args.last().cloned().unwrap_or(Ty::Unknown),
            _ => Ty::Unknown,
        }
    }

    /// A function handed on without being called: `.map(Folder::to_json)`.
    fn reference(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let Some(p) = n.parent() else { return };
        if !matches!(p.kind(), "arguments" | "array_expression" | "tuple_expression" | "field_initializer") {
            return;
        }
        if let Ty::Func { ids, certain, .. } = self.t.infer(n, env) {
            let site = p.parent().unwrap_or(p);
            for id in ids {
                self.call_edge(out, id, certain, site, env);
            }
        }
    }

    fn call(&self, n: Node<'a>, env: &Env, out: &mut Facts) {
        let Some(f) = field(n, "function") else { return };
        let ft = self.t.infer(f, env);
        let inner = if f.kind() == "generic_function" { field(f, "function").unwrap_or(f) } else { f };
        let method = (inner.kind() == "field_expression")
            .then(|| field(inner, "field").map(|x| self.t.text(env.file, x)))
            .flatten()
            .unwrap_or("");
        match &ft {
            Ty::Func { ids, certain, .. } => {
                for id in ids {
                    self.call_edge(out, *id, *certain, n, env);
                }
            }
            // application::Entity::secure_find(...): the repo's own addition
            Ty::Sea { table, name } if f.kind() != "field_expression" => {
                let segs = path(&self.t.ix.files[env.file], f);
                self.sea_method(table, name, segs.last().map_or("", |s| s.as_str()), n, env, out);
            }
            Ty::Unknown if !method.is_empty() => {
                let on = field(inner, "value").map(|v| self.t.infer(v, env)).unwrap_or(Ty::Unknown);
                match &on {
                    Ty::Sea { table, name } => self.sea_method(table, name, method, n, env, out),
                    Ty::Unknown => self.guess(method, n, env, out),
                    _ => {}
                }
            }
            _ => {}
        }
        // request.guard::<Auth>(), parts.extract::<Auth>()
        if matches!(method, "guard" | "extract")
            && let Some(t) = field(f, "type_arguments").and_then(|t| t.named_child(0))
            && let Ty::Named { t, .. } = self.t.ty(t, env, &mut Vec::new())
        {
            for id in self.extractor_of(t) {
                self.call_edge(out, id, true, n, env);
            }
        }
        self.data_access(n, f, &ft, env, out);
    }

    fn sea_method(
        &self,
        table: &str,
        kind: &str,
        name: &str,
        n: Node<'a>,
        env: &Env,
        out: &mut Facts,
    ) {
        for (f, of) in self.t.ix.extensions.get(name).into_iter().flatten() {
            let home = self.t.ix.funcs[*f].module;
            if of == kind && self.t.ix.modules[home].sea.as_deref() == Some(table) {
                self.call_edge(out, *f, true, n, env);
            }
        }
    }

    /// Nothing known about the receiver: match on the method name alone.
    fn guess(&self, method: &str, n: Node<'a>, env: &Env, out: &mut Facts) {
        const COMMON: &[&str] = &[
            "clone", "default", "build", "finish", "parse", "contains", "iter", "is_empty", "deref",
            "serialize", "deserialize", "fetch", "fetch_one", "fetch_all", "fetch_optional", "with",
            "filter", "select", "limit", "offset", "order", "order_by", "group_by", "values",
            "inner_join", "left_join", "load", "returning", "context", "check", "apply", "begin",
            "into_iter", "iter_mut", "from_iter", "as_str", "as_ref", "as_bytes", "to_string", "to_owned", "into_inner", "is_some", "is_none",
            "unwrap", "expect", "map_err", "collect", "extend", "insert", "entry", "split", "starts_with",
        ];
        if method.len() < 5 || GENERIC.contains(&method) || COMMON.contains(&method) {
            return;
        }
        let service = &self.services[env.file];
        let same: Vec<usize> = self
            .t
            .ix
            .methods_by_name
            .get(method)
            .into_iter()
            .flatten()
            .copied()
            .filter(|i| {
                let f = &self.t.ix.funcs[*i];
                f.has_body && self.services[f.file] == *service
            })
            .collect();
        if (1..=3).contains(&same.len()) {
            for id in same {
                self.call_edge(out, id, false, n, env);
            }
        }
    }

    // ---- extractors --------------------------------------------------------

    /// The code that builds a handler parameter of the repo's own type.
    fn extractor_of(&self, t: usize) -> Vec<usize> {
        let info = &self.t.ix.types[t];
        ["FromRequestParts", "FromRequest", "OptionalFromRequestParts", "FromParam", "FromData", "FromForm"]
            .iter()
            .filter_map(|k| info.ext_traits.get(*k))
            .flatten()
            .copied()
            .filter(|f| {
                matches!(
                    self.t.ix.funcs[*f].name.as_str(),
                    "from_request_parts" | "from_request" | "from_param" | "from_data" | "extract"
                )
            })
            .collect()
    }

    fn named_types(&self, ty: &Ty, out: &mut Vec<usize>) {
        match ty {
            Ty::Named { t, args } => {
                out.push(*t);
                args.iter().for_each(|a| self.named_types(a, out));
            }
            Ty::Ext(e) => e.args.iter().for_each(|a| self.named_types(a, out)),
            Ty::Tuple(v) => v.iter().for_each(|a| self.named_types(a, out)),
            _ => {}
        }
    }

    fn extractors(&self, handler: usize) -> Vec<Call> {
        let f = &self.t.ix.funcs[handler];
        let env = self.t.fn_env(handler);
        let mut out = Vec::new();
        for (p, ty) in &f.params {
            let mut types = Vec::new();
            self.named_types(&self.t.ty(*ty, &env, &mut Vec::new()), &mut types);
            for t in types {
                for id in self.extractor_of(t) {
                    out.push(Call {
                        target: self.t.ix.funcs[id].id.clone(),
                        certain: true,
                        line: p.start_position().row + 1,
                        text: format!("{}: {}", self.snippet(f.file, *p), self.snippet(f.file, *ty)),
                    });
                }
            }
        }
        out
    }

    // ---- contracts ---------------------------------------------------------

    /// What a handler's caller sends, and what it gets back.
    fn contract(&self, handler: usize) -> (Vec<Param>, Vec<TypeRef>) {
        let f = &self.t.ix.funcs[handler];
        let env = self.t.fn_env(handler);
        let file = &self.t.ix.files[f.file];
        let rocket = f.attrs.iter().any(|a| attr_args(file, *a).contains('<'));
        let mut request = Vec::new();
        for (p, ty) in &f.params {
            let outer = path(file, *ty).pop().unwrap_or_default();
            let named_input = INPUTS.iter().any(|i| outer.contains(i));
            let wraps = match self.t.ix.resolve(f.module, &path(file, *ty)) {
                // the repo's own: ValidatedJson<T>, or a struct deriving its extraction
                Def::Type(t) => {
                    let derives = self.t.ix.types[t].attrs.iter().any(|a| {
                        let args = attr_args(file_of(&self.t, t), *a);
                        args.contains("FromRequestParts") || args.contains("FromForm")
                    });
                    (ty.kind() == "generic_type" && named_input) || derives
                }
                _ => named_input,
            };
            // Rocket names its path, query and body parameters in the attribute
            let name = self.param_name(f.file, *p);
            let in_route = rocket
                && f.attrs.iter().any(|a| {
                    let args = attr_args(file, *a);
                    args.contains(&format!("<{name}>")) || args.contains(&format!("<{name}..>"))
                });
            if !(wraps || in_route) {
                continue;
            }
            // Json<Body> -> Body
            let inner = if named_input {
                field(*ty, "type_arguments").and_then(|a| {
                    named(a).into_iter().find(|x| x.kind() != "lifetime")
                })
            } else {
                None
            };
            request.push(Param {
                name,
                ty: self.type_ref(inner.unwrap_or(*ty), &env),
                default: None,
            });
        }

        let mut response = Vec::new();
        if let Some(r) = f.ret {
            self.responses(r, &env, &mut response);
        }
        if response.is_empty()
            && let Some(b) = field(f.node, "body")
        {
            let env = self.t.body_env(handler);
            self.sent(b, &env, &mut response);
        }
        (request, response)
    }

    /// `Result<(StatusCode, Json<User>), Error>` -> `User`
    fn responses(&self, n: Node<'a>, env: &Env, out: &mut Vec<TypeRef>) {
        let file = &self.t.ix.files[env.file];
        match n.kind() {
            "tuple_type" => named(n).into_iter().for_each(|c| self.responses(c, env, out)),
            "generic_type" => {
                let name = path(file, n).pop().unwrap_or_default();
                let args: Vec<Node<'a>> = field(n, "type_arguments")
                    .map(named)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.kind() != "lifetime")
                    .collect();
                if is_wrapper(&name) || name == "Json" {
                    if let Some(a) = args.first() {
                        self.responses(*a, env, out);
                    }
                } else {
                    out.push(self.type_ref(n, env));
                }
            }
            "type_identifier" | "scoped_type_identifier" => {
                let name = path(file, n).pop().unwrap_or_default();
                let plain = ["HttpResponse", "Response", "StatusCode", "HeaderMap", "Value", "Redirect"];
                if plain.contains(&name.as_str()) || name.ends_with("Result") {
                    // the repo's own alias: JsonResult = Result<Json<X>, E>
                    if let Def::Type(t) = self.t.ix.resolve(env.module, &path(file, n)) {
                        let info = &self.t.ix.types[t];
                        if info.shape == Shape::Alias
                            && let Some((file, x)) = info.target
                        {
                            let home = Env { file, module: info.module, ..Default::default() };
                            self.responses(x, &home, out);
                        }
                    }
                    return;
                }
                out.push(self.type_ref(n, env));
            }
            "reference_type" => {
                if let Some(t) = field(n, "type") {
                    self.responses(t, env, out);
                }
            }
            _ => {}
        }
    }

    /// `HttpResponse::Ok().json(user)`, `Json(user)`
    fn sent(&self, n: Node<'a>, env: &Env, out: &mut Vec<TypeRef>) {
        if n.kind() == "call_expression"
            && let Some(f) = field(n, "function")
        {
            let name = match f.kind() {
                "field_expression" => field(f, "field").map(|x| self.t.text(env.file, x)).unwrap_or(""),
                _ => self.t.text(env.file, f).rsplit("::").next().unwrap_or(""),
            };
            if matches!(name, "json" | "Json")
                && let Some(x) = args(n).first()
            {
                let t = self.t.infer(*x, env);
                let (t, list) = match &t {
                    Ty::Ext(e) if e.name() == "Vec" => (self.t.elem(&t), true),
                    _ => (t, false),
                };
                if let Ty::Named { t, .. } = t {
                    let c = &self.t.ix.types[t];
                    let text = if list { format!("Vec<{}>", c.name) } else { c.name.clone() };
                    let r = TypeRef { text, models: vec![c.id.clone()] };
                    if !out.contains(&r) {
                        out.push(r);
                    }
                }
            }
        }
        for c in named(n) {
            self.sent(c, env, out);
        }
    }

    // ---- types -------------------------------------------------------------

    fn class(&self, i: usize) -> Class {
        let ix = &self.t.ix;
        let t = &ix.types[i];
        let env = Env { file: t.file, module: t.module, owner: Some(i), ..Default::default() };
        let mut fields: Vec<Field> = t
            .fields
            .iter()
            .map(|(name, ty)| Field { name: name.clone(), ty: self.type_ref(*ty, &env) })
            .collect();
        for (name, types) in &t.variants {
            let mut ty = TypeRef::default();
            for x in types {
                let r = self.type_ref(*x, &env);
                if !ty.text.is_empty() {
                    ty.text.push_str(", ");
                }
                ty.text.push_str(&r.text);
                ty.models.extend(r.models);
            }
            fields.push(Field { name: name.clone(), ty });
        }
        match t.shape {
            Shape::Trait => {
                let mut ms: Vec<usize> = t.methods.values().flatten().copied().collect();
                ms.sort();
                for m in ms {
                    let f = &ix.funcs[m];
                    let params = field(f.node, "parameters").map(|p| self.snippet(f.file, p));
                    let ret = f.ret.map(|r| format!(" -> {}", self.snippet(f.file, r)));
                    let text = format!("{}{}", params.unwrap_or_default(), ret.unwrap_or_default());
                    fields.push(Field {
                        name: f.name.clone(),
                        ty: TypeRef { text, models: Vec::new() },
                    });
                }
            }
            Shape::Alias => {
                if let Some((_, x)) = t.target {
                    fields.push(Field { name: "stands for".into(), ty: self.type_ref(x, &env) });
                }
            }
            _ => {}
        }
        let kind = match t.shape {
            Shape::Trait => ClassKind::Interface,
            Shape::Enum => ClassKind::Enum,
            _ if t.methods.is_empty() => ClassKind::Model,
            _ => ClassKind::Class,
        };
        Class {
            id: t.id.clone(),
            name: t.name.clone(),
            kind,
            file: ix.files[t.file].path.clone(),
            line: t.node.start_position().row + 1,
            service: self.services[t.file].clone(),
            fields,
            table: self.tables.get(&i).cloned(),
        }
    }
}

fn file_of<'x>(t: &'x Infer, i: usize) -> &'x RsFile {
    &t.ix.files[t.ix.types[i].file]
}
