//! Finds routes by following routers through the code that builds them. Axum,
//! Actix and Rocket all do it with chains of calls on a value, spread over
//! functions; Actix and Rocket also put routes in attributes on handlers.

use super::index::*;
use super::infer::*;
use super::macros;
use crate::lang::one_line;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

const VERBS: &[&str] = &["get", "post", "put", "patch", "delete", "head", "options", "trace"];

#[derive(Debug, Clone, PartialEq)]
pub struct Mw {
    pub func: usize,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Route {
    pub method: String,
    pub path: String,
    pub handler: usize,
    pub mws: Vec<Mw>,
}

/// A router, scope, resource or list of routes under construction.
#[derive(Debug, Clone, Default)]
struct Val {
    routes: Vec<Route>,
    prefix: String,
    resource: bool,
    /// Actix and Rocket middleware, which covers routes added later as well.
    wraps: Vec<Mw>,
}

impl Val {
    fn flat(mut self) -> Vec<Route> {
        let wraps = std::mem::take(&mut self.wraps);
        self.wrap(&wraps);
        let p = self.prefix;
        self.routes
            .into_iter()
            .map(|r| Route { path: join(&p, &r.path), ..r })
            .collect()
    }
    fn wrap(&mut self, mws: &[Mw]) {
        for r in &mut self.routes {
            for m in mws {
                if !r.mws.contains(m) {
                    r.mws.push(m.clone());
                }
            }
        }
    }
}

struct Walk<'t, 'a> {
    t: &'t Infer<'a>,
    memo: HashMap<usize, Vec<Route>>,
    /// Functions whose routes were picked up by another.
    entered: HashSet<usize>,
    stack: Vec<usize>,
    literal: Regex,
}

/// One run of one function.
struct Frame {
    env: Env,
    vars: HashMap<String, Val>,
    used: HashSet<String>,
    /// Actix's `cfg: &mut web::ServiceConfig`.
    config: Option<String>,
    out: Vec<Route>,
}

pub fn find(t: &Infer) -> Vec<Route> {
    let mut w = Walk {
        t,
        memo: HashMap::new(),
        entered: HashSet::new(),
        stack: Vec::new(),
        literal: Regex::new(r#""([^"]*)""#).unwrap(),
    };
    let candidates: Vec<usize> = (0..t.ix.funcs.len()).filter(|i| w.mentions_routes(*i)).collect();
    for i in &candidates {
        w.function(*i);
    }
    let mut out: Vec<Route> = Vec::new();
    let add = |r: Route, out: &mut Vec<Route>| {
        let r = Route { path: clean(&r.path), ..r };
        let dup = out
            .iter()
            .any(|o| o.method == r.method && o.path == r.path && o.handler == r.handler);
        if !dup {
            out.push(r);
        }
    };
    for i in candidates {
        if !w.entered.contains(&i) {
            for r in w.memo.get(&i).cloned().unwrap_or_default() {
                add(r, &mut out);
            }
        }
    }
    // Handlers with a route of their own that nothing was seen mounting.
    let reached: HashSet<usize> = out.iter().map(|r| r.handler).collect();
    for i in 0..t.ix.funcs.len() {
        if !reached.contains(&i) {
            for r in w.attribute_routes(i, false) {
                add(r, &mut out);
            }
        }
    }
    out
}

impl<'t, 'a> Walk<'t, 'a> {
    fn mentions_routes(&self, i: usize) -> bool {
        let f = &self.t.ix.funcs[i];
        let Some(b) = field(f.node, "body") else { return false };
        let s = self.t.text(f.file, b);
        ["Router", "outes", ".route", "scope(", "mount(", ".service(", "resource(", "configure("]
            .iter()
            .any(|k| s.contains(k))
    }

    fn function(&mut self, i: usize) -> Vec<Route> {
        if let Some(r) = self.memo.get(&i) {
            return r.clone();
        }
        if self.stack.contains(&i) || self.stack.len() > 40 {
            return Vec::new();
        }
        let f = &self.t.ix.funcs[i];
        let Some(b) = field(f.node, "body") else { return Vec::new() };
        self.stack.push(i);
        let config = f.params.iter().find_map(|(p, ty)| {
            let is = self.t.text(f.file, *ty).contains("ServiceConfig");
            is.then(|| self.t.text(f.file, *p).trim_start_matches("mut ").to_string())
        });
        let mut frame = Frame {
            env: self.t.body_env(i),
            vars: HashMap::new(),
            used: HashSet::new(),
            config,
            out: Vec::new(),
        };
        let v = self.block(b, &mut frame);
        let mut out = std::mem::take(&mut frame.out);
        out.extend(v.flat());
        for (name, v) in std::mem::take(&mut frame.vars) {
            if !frame.used.contains(&name) {
                out.extend(v.flat());
            }
        }
        self.stack.pop();
        self.memo.insert(i, out.clone());
        out
    }

    /// Statements in order; gives back what the block evaluates to.
    fn block(&mut self, b: Node<'a>, f: &mut Frame) -> Val {
        let list = named(b);
        let n = list.len();
        let mut last = Val::default();
        for (i, c) in list.into_iter().enumerate() {
            last = Val::default();
            match c.kind() {
                "let_declaration" => {
                    let (Some(p), Some(v)) = (field(c, "pattern"), field(c, "value")) else {
                        continue;
                    };
                    let v = self.eval(v, f);
                    // `let (router, api) = ...`
                    let p = if p.kind() == "tuple_pattern" { p.named_child(0).unwrap_or(p) } else { p };
                    let name = self.t.text(f.env.file, p).trim_start_matches("mut ").to_string();
                    f.used.remove(&name);
                    f.vars.insert(name, v);
                }
                "expression_statement" => {
                    let Some(x) = c.named_child(0) else { continue };
                    let v = self.statement(x, f);
                    if i + 1 == n && !self.t.text(f.env.file, c).ends_with(';') {
                        last = v;
                    } else {
                        f.out.extend(v.flat());
                    }
                }
                "function_item" | "use_declaration" | "line_comment" | "block_comment" => {}
                _ => {
                    let v = self.statement(c, f);
                    if i + 1 == n { last = v } else { f.out.extend(v.flat()) }
                }
            }
        }
        last
    }

    fn statement(&mut self, x: Node<'a>, f: &mut Frame) -> Val {
        match x.kind() {
            "assignment_expression" => {
                let (Some(l), Some(r)) = (field(x, "left"), field(x, "right")) else {
                    return Val::default();
                };
                let v = self.eval(r, f);
                let name = self.t.text(f.env.file, l).to_string();
                f.used.remove(&name);
                f.vars.insert(name, v);
                Val::default()
            }
            "call_expression" => {
                // routes.append(&mut other::routes())
                let func = field(x, "function").filter(|g| g.kind() == "field_expression");
                if let Some(g) = func
                    && let (Some(on), Some(m)) = (field(g, "value"), field(g, "field"))
                    && matches!(self.t.text(f.env.file, m), "append" | "extend" | "push")
                    && on.kind() == "identifier"
                {
                    let name = self.t.text(f.env.file, on).to_string();
                    let more: Vec<Route> =
                        args(x).into_iter().flat_map(|a| self.eval(a, f).flat()).collect();
                    f.vars.entry(name).or_default().routes.extend(more);
                    return Val::default();
                }
                self.eval(x, f)
            }
            _ => self.eval(x, f),
        }
    }

    fn eval(&mut self, n: Node<'a>, f: &mut Frame) -> Val {
        let union = |w: &mut Self, list: Vec<Node<'a>>, f: &mut Frame| {
            let routes = list.into_iter().flat_map(|c| w.eval(c, f).flat()).collect();
            Val { routes, ..Default::default() }
        };
        match n.kind() {
            "identifier" => {
                let name = self.t.text(f.env.file, n);
                match f.vars.get(name).cloned() {
                    Some(v) => {
                        f.used.insert(name.to_string());
                        v
                    }
                    None => Val::default(),
                }
            }
            "call_expression" => self.call(n, f),
            "macro_invocation" => {
                let a = self.t.macro_args(f.env.file, n);
                if macros::name(&self.t.ix.files[f.env.file].src, n) == "routes" {
                    let mut v = Val::default();
                    for x in a {
                        if let Some(h) = self.handler(x, &f.env) {
                            v.routes.extend(self.attribute_routes(h, true));
                        }
                    }
                    return v;
                }
                union(self, a, f)
            }
            "block" | "unsafe_block" => self.block(n, f),
            "closure_expression" => match field(n, "body") {
                Some(b) => self.eval(b, f),
                None => Val::default(),
            },
            "if_expression" => {
                let mut v = Val::default();
                for k in ["consequence", "alternative"] {
                    if let Some(x) = field(n, k) {
                        v.routes.extend(self.eval(x, f).flat());
                    }
                }
                v
            }
            "match_expression" => {
                let arms = field(n, "body").map(named).unwrap_or_default();
                union(self, arms.into_iter().filter_map(|a| field(a, "value")).collect(), f)
            }
            "reference_expression" => match field(n, "value") {
                Some(x) => self.eval(x, f),
                None => Val::default(),
            },
            "await_expression" | "try_expression" | "parenthesized_expression"
            | "expression_statement" | "return_expression" | "else_clause" | "async_block" => {
                match named(n).into_iter().next_back() {
                    Some(x) => self.eval(x, f),
                    None => Val::default(),
                }
            }
            "array_expression" | "tuple_expression" => union(self, named(n), f),
            _ => Val::default(),
        }
    }

    fn call(&mut self, n: Node<'a>, f: &mut Frame) -> Val {
        let Some(mut func) = field(n, "function") else { return Val::default() };
        if func.kind() == "generic_function"
            && let Some(g) = field(func, "function")
        {
            func = g;
        }
        let a = args(n);
        if func.kind() != "field_expression" {
            return self.path_call(n, func, &a, f);
        }
        let (Some(on), Some(m)) = (field(func, "value"), field(func, "field")) else {
            return Val::default();
        };
        let name = self.t.text(f.env.file, m);
        // cfg.service(...): the routes belong to whoever called this function
        let mut v = self.eval(on, f);
        match name {
            "route" | "api_route" | "api_route_with" | "route_service" | "route_with_tsr" => {
                let (path, spec) = match a[..] {
                    [spec] => (String::new(), spec),
                    [path, spec, ..] => (self.t.string(path, &f.env), spec),
                    _ => return v,
                };
                for (method, handler, mws) in self.methods(spec, f) {
                    v.routes.push(Route { method, path: path.clone(), handler, mws });
                }
                v
            }
            "nest" | "nest_api_service" | "nest_service" | "mount" if a.len() >= 2 => {
                let path = self.prefix(a[0], f);
                let inner = self.eval(a[1], f).flat();
                v.routes.extend(
                    inner.into_iter().map(|r| Route { path: join(&path, &r.path), ..r }),
                );
                v
            }
            "merge" | "routes" | "service" | "register_routes" => {
                for x in a {
                    v.routes.extend(self.service(x, f));
                }
                v
            }
            "configure" => {
                if let Some(x) = a.first() {
                    v.routes.extend(self.service(*x, f));
                }
                v
            }
            "layer" | "route_layer" | "wrap" | "attach" => {
                let mws: Vec<Mw> = a.iter().flat_map(|x| self.middleware(*x, f)).collect();
                if matches!(name, "wrap" | "attach") {
                    v.wraps.extend(mws);
                } else {
                    v.wrap(&mws);
                }
                v
            }
            // web::resource("/x").get(handler), .to(handler)
            x if v.resource && (VERBS.contains(&x) || x == "to") => {
                if let Some(h) = a.first().and_then(|x| self.handler(*x, &f.env)) {
                    let method = if x == "to" { "ANY".into() } else { x.to_uppercase() };
                    v.routes.push(Route { method, path: String::new(), handler: h, mws: vec![] });
                }
                v
            }
            "append" | "extend" | "chain" => {
                for x in a {
                    v.routes.extend(self.eval(x, f).flat());
                }
                v
            }
            // HttpServer::new(|| App::new()...).bind(...): keep what we have
            _ => v,
        }
    }

    fn path_call(&mut self, n: Node<'a>, func: Node<'a>, a: &[Node<'a>], f: &mut Frame) -> Val {
        let segs = path(&self.t.ix.files[f.env.file], func);
        let last = segs.last().map(String::as_str).unwrap_or("");
        if matches!(last, "scope" | "resource")
            && let Some(p) = a.first()
        {
            return Val {
                prefix: self.t.string(*p, &f.env),
                resource: last == "resource",
                ..Default::default()
            };
        }
        if let Ty::Func { ids, .. } = self.t.infer(func, &f.env)
            && let Some(i) = ids.first()
        {
            let g = &self.t.ix.funcs[*i];
            let ret = g.ret.map(|r| self.t.text(g.file, r)).unwrap_or("");
            let gives = ["Router", "Route", "Scope", "Rocket", "App<", "ServiceFactory", "Resource"];
            let again = self.stack.contains(i);
            if !again && (gives.iter().any(|k| ret.contains(k)) || ret == "_") {
                self.entered.insert(*i);
                let routes = self.function(*i);
                return Val { routes, ..Default::default() };
            }
        }
        let _ = n;
        let mut v = Val::default();
        for x in a {
            v.routes.extend(self.eval(*x, f).flat());
        }
        v
    }

    /// What is handed to `.service(...)`, `.merge(...)` or `.configure(...)`.
    fn service(&mut self, x: Node<'a>, f: &mut Frame) -> Vec<Route> {
        if matches!(x.kind(), "tuple_expression" | "array_expression") {
            return named(x).into_iter().flat_map(|c| self.service(c, f)).collect();
        }
        if matches!(x.kind(), "identifier" | "scoped_identifier")
            && let Some(h) = self.handler(x, &f.env)
        {
            let own = self.attribute_routes(h, false);
            if !own.is_empty() {
                return own;
            }
            // .configure(users::config)
            self.entered.insert(h);
            return self.function(h);
        }
        if x.kind() == "closure_expression" {
            // .configure(|cfg| { cfg.service(...); })
            let param = field(x, "parameters").and_then(|p| p.named_child(0));
            let old = f.config.take();
            f.config = param.map(|p| self.t.text(f.env.file, p).to_string());
            let before = f.out.len();
            let mut v = self.eval(x, f).flat();
            v.extend(f.out.split_off(before));
            f.config = old;
            return v;
        }
        self.eval(x, f).flat()
    }

    /// `get(list).post(create)`, `web::get().to(list)`
    fn methods(&mut self, n: Node<'a>, f: &mut Frame) -> Vec<(String, usize, Vec<Mw>)> {
        if n.kind() != "call_expression" {
            return Vec::new();
        }
        let Some(func) = field(n, "function") else { return Vec::new() };
        let a = args(n);
        let verb = |s: &str| -> Option<String> {
            let s = s.strip_suffix("_with").unwrap_or(s);
            let s = s.strip_suffix("_service").unwrap_or(s);
            if VERBS.contains(&s) {
                Some(s.to_uppercase())
            } else if s == "any" || s == "route" {
                Some("ANY".into())
            } else {
                None
            }
        };
        if func.kind() == "field_expression" {
            let (Some(on), Some(m)) = (field(func, "value"), field(func, "field")) else {
                return Vec::new();
            };
            let name = self.t.text(f.env.file, m);
            if name == "to" {
                // web::get().guard(...).to(handler)
                let mut root = on;
                while let Some(g) = field(root, "function").filter(|g| g.kind() == "field_expression") {
                    let Some(v) = field(g, "value") else { break };
                    root = v;
                }
                let segs = field(root, "function")
                    .map(|x| path(&self.t.ix.files[f.env.file], x))
                    .unwrap_or_default();
                let method = segs.last().and_then(|s| verb(s)).unwrap_or_else(|| "ANY".into());
                let h = a.first().and_then(|x| self.handler(*x, &f.env));
                return h.map(|h| vec![(method, h, Vec::new())]).unwrap_or_default();
            }
            let mut out = self.methods(on, f);
            if let Some(v) = verb(name) {
                if let Some(h) = a.first().and_then(|x| self.handler(*x, &f.env)) {
                    out.push((v, h, Vec::new()));
                }
            } else if matches!(name, "layer" | "route_layer" | "wrap") {
                let mws: Vec<Mw> = a.iter().flat_map(|x| self.middleware(*x, f)).collect();
                for o in &mut out {
                    o.2.extend(mws.clone());
                }
            }
            return out;
        }
        let segs = path(&self.t.ix.files[f.env.file], func);
        let last = segs.last().map(String::as_str).unwrap_or("");
        if last == "on" && a.len() == 2 {
            let filter = self.t.text(f.env.file, a[0]);
            let method = filter.rsplit("::").next().unwrap_or("ANY").to_string();
            let h = self.handler(a[1], &f.env);
            return h.map(|h| vec![(method, h, Vec::new())]).unwrap_or_default();
        }
        match (verb(last), a.first().and_then(|x| self.handler(*x, &f.env))) {
            (Some(v), Some(h)) => vec![(v, h, Vec::new())],
            _ => Vec::new(),
        }
    }

    fn handler(&self, n: Node<'a>, env: &Env) -> Option<usize> {
        match bare(n).kind() {
            "identifier" | "scoped_identifier" | "generic_function" => {}
            _ => return None,
        }
        match self.t.infer(bare(n), env) {
            Ty::Func { ids, .. } => ids.first().copied(),
            _ => None,
        }
    }

    /// `"/api"`, or `[base, "/api"].concat()` without the part that is configured.
    fn prefix(&self, n: Node<'a>, f: &Frame) -> String {
        let s = self.t.string(n, &f.env);
        if !s.starts_with('{') {
            return s;
        }
        let text = self.t.text(f.env.file, n);
        let parts: Vec<&str> =
            self.literal.captures_iter(text).map(|c| c.get(1).map_or("", |m| m.as_str())).collect();
        if parts.is_empty() { s } else { parts.concat() }
    }

    fn middleware(&self, n: Node<'a>, f: &Frame) -> Vec<Mw> {
        let mut out = Vec::new();
        self.middleware_in(n, f, &mut out);
        out
    }

    fn middleware_in(&self, n: Node<'a>, f: &Frame, out: &mut Vec<Mw>) {
        let mut add = |func: usize| {
            out.push(Mw {
                func,
                line: n.start_position().row + 1,
                text: one_line(self.t.text(f.env.file, n)),
            });
        };
        if n.kind() == "call_expression"
            && let Some(g) = field(n, "function")
            && g.kind() != "field_expression"
        {
            let name = path(&self.t.ix.files[f.env.file], g).pop().unwrap_or_default();
            if name.starts_with("from_fn") || name.starts_with("map_request") || name.starts_with("map_response") {
                // the last argument: from_fn_with_state(state, auth)
                if let Some(h) = args(n).last().and_then(|x| self.handler(*x, &f.env)) {
                    add(h);
                }
                return;
            }
        }
        // a middleware type of the repo's own: wrap(Auth), attach(Cors::new())
        if matches!(n.kind(), "identifier" | "scoped_identifier" | "call_expression" | "struct_expression")
            && let Ty::Named { t, .. } = self.t.infer(n, &f.env)
        {
            for i in self.service_methods(t) {
                add(i);
            }
            return;
        }
        for c in named(n) {
            self.middleware_in(c, f, out);
        }
    }

    /// The code a tower layer, Actix transform or Rocket fairing runs per request.
    fn service_methods(&self, t: usize) -> Vec<usize> {
        let ix = &self.t.ix;
        let info = &ix.types[t];
        if let Some(v) = info.ext_traits.get("Fairing") {
            let runs = |i: &usize| matches!(ix.funcs[*i].name.as_str(), "on_request" | "on_response");
            return v.iter().copied().filter(runs).collect();
        }
        if !info.ext_traits.contains_key("Transform") && !info.ext_traits.contains_key("Layer") {
            return Vec::new();
        }
        // the Service it makes, which lives next to it
        ix.types
            .iter()
            .filter(|x| x.module == info.module)
            .filter_map(|x| x.ext_traits.get("Service"))
            .flatten()
            .copied()
            .filter(|i| ix.funcs[*i].name == "call")
            .collect()
    }

    /// Routes in attributes: `#[get("/x")]`, `#[utoipa::path(get, path = "/x")]`.
    fn attribute_routes(&self, i: usize, docs: bool) -> Vec<Route> {
        let f = &self.t.ix.funcs[i];
        let file = &self.t.ix.files[f.file];
        let mut out = Vec::new();
        for a in &f.attrs {
            let name = attr_name(file, *a);
            let args = attr_args(file, *a);
            let route = |method: String, path: &str| Route {
                method,
                // Rocket: `/x?<page>`
                path: path.split('?').next().unwrap_or("").to_string(),
                handler: i,
                mws: Vec::new(),
            };
            let first = self.literal.captures(args).and_then(|c| c.get(1)).map(|m| m.as_str());
            if VERBS.contains(&name) {
                // `#[get(uri = "/x")]` is fine too
                if let Some(p) = first {
                    out.push(route(name.to_uppercase(), p));
                }
            } else if name == "route" && let Some(p) = first {
                let mut found = false;
                for v in VERBS {
                    let v = v.to_uppercase();
                    if args.contains(&format!("\"{v}\"")) || args.contains(&format!("({v}")) {
                        out.push(route(v, p));
                        found = true;
                    }
                }
                if !found {
                    out.push(route("ANY".into(), p));
                }
            } else if docs && name == "path" {
                let at = args.find("path").map(|i| &args[i..]).unwrap_or("");
                let p = self.literal.captures(at).and_then(|c| c.get(1)).map(|m| m.as_str());
                let verbs = args
                    .trim_start_matches('(')
                    .split(',')
                    .map(str::trim)
                    .find(|x| VERBS.contains(x));
                if let (Some(v), Some(p)) = (verbs, p) {
                    out.push(route(v.to_uppercase(), p));
                }
            }
        }
        out
    }
}

fn join(a: &str, b: &str) -> String {
    if a.is_empty() {
        return b.to_string();
    }
    if b.is_empty() || b == "/" {
        return a.to_string();
    }
    format!("{}/{}", a.trim_end_matches('/'), b.trim_start_matches('/'))
}

fn clean(p: &str) -> String {
    let mut out = String::from(if p.starts_with('/') { "" } else { "/" });
    for c in p.chars() {
        if !(c == '/' && out.ends_with('/')) {
            out.push(c);
        }
    }
    out
}
