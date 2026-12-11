//! Finds endpoints by following routers through the code that sets them up:
//! groups, prefixes and middleware are often spread over many functions.

use super::index::*;
use super::infer::*;
use crate::lang::one_line;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use tree_sitter::Node;

const GIN: &str = "github.com/gin-gonic/gin";
const HTTP: &str = "net/http";
const VERBS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

/// Middleware a request passes through.
#[derive(Debug, Clone, PartialEq)]
pub struct Mw {
    pub func: usize,
    pub certain: bool,
    pub line: usize,
    pub text: String,
}

#[derive(Default)]
struct Router {
    /// `http.ServeMux` rather than gin.
    mux: bool,
    /// Gin: the full prefix of this group.
    prefix: String,
    /// Gin: what `Use` has added so far.
    mws: Vec<Mw>,
    /// Mux: where it is mounted in other muxes.
    mounts: Vec<(R, String)>,
    /// Mux: middleware wrapped around the whole thing.
    wraps: Vec<Mw>,
    /// Mux: prefix an `http.StripPrefix` around it takes off.
    strip: String,
}

type R = Rc<RefCell<Router>>;

struct Record {
    router: R,
    methods: Vec<String>,
    path: String,
    handler: usize,
    mws: Vec<Mw>,
    /// Where this walk of the code started.
    root: usize,
}

pub struct Route {
    pub method: String,
    pub path: String,
    pub handler: usize,
    pub mws: Vec<Mw>,
}

pub fn find(t: &Infer) -> Vec<Route> {
    // Twice: routers kept in struct fields may be used by code that is read
    // before the code that puts them there.
    let mut first = Walk::new(t);
    first.all();
    let mut second = Walk::new(t);
    second.fields = first.fields;
    second.all();
    second.finish()
}

struct Walk<'t, 'a> {
    t: &'t Infer<'a>,
    records: Vec<Record>,
    /// Routers kept in struct fields.
    fields: HashMap<(usize, String), R>,
    /// Routers kept in package variables, and `http.DefaultServeMux`.
    globals: HashMap<(usize, String), R>,
    default_mux: R,
    /// Functions reached from others that hand them a router or use theirs.
    entered: HashSet<usize>,
    stack: Vec<usize>,
    root: usize,
}

/// One run of one function.
struct Frame<'a> {
    file: usize,
    env: Env,
    routers: HashMap<String, R>,
    /// The expression each local was last set to.
    exprs: HashMap<String, Node<'a>>,
    done: HashMap<usize, Option<R>>,
    returned: Option<R>,
}

impl<'t, 'a> Walk<'t, 'a> {
    fn new(t: &'t Infer<'a>) -> Self {
        Walk {
            t,
            records: Vec::new(),
            fields: HashMap::new(),
            globals: HashMap::new(),
            default_mux: Rc::new(RefCell::new(Router { mux: true, ..Default::default() })),
            entered: HashSet::new(),
            stack: Vec::new(),
            root: 0,
        }
    }

    fn type_text(&self, file: usize, n: Node<'a>) -> &'a str {
        self.t.text(file, n)
    }

    fn is_router_type(&self, file: usize, n: Node<'a>) -> bool {
        matches!(
            self.t.ty(file, n, &mut Vec::new()),
            Ty::Ext(e) if (e.pkg == GIN
                    && matches!(e.path.as_str(), "Engine" | "RouterGroup" | "IRouter" | "IRoutes"))
                || (e.pkg == HTTP && e.path == "ServeMux")
        )
    }

    fn all(&mut self) {
        // package-level `var router = gin.Default()`
        for p in 0..self.t.ix.pkgs.len() {
            let vars: Vec<(String, Var<'a>)> =
                self.t.ix.pkgs[p].vars.iter().map(|(k, v)| (k.clone(), *v)).collect();
            for (name, v) in vars {
                if let Some(x) = v.value {
                    let mut f = self.frame(v.file, Env { file: v.file, ..Default::default() });
                    if let Some(r) = self.eval(x, &mut f) {
                        self.globals.insert((p, name), r);
                    }
                }
            }
        }
        let funcs = &self.t.ix.funcs;
        let takes_router = |i: usize| {
            funcs[i].params.iter().any(|(_, ty)| self.is_router_type(funcs[i].file, *ty))
        };
        let (given, roots): (Vec<usize>, Vec<usize>) =
            (0..funcs.len()).filter(|i| funcs[*i].parent.is_none()).partition(|i| takes_router(*i));
        for i in roots {
            self.root = i;
            self.run(i, HashMap::new());
        }
        // Set-up functions nobody in the repo calls with a router we know.
        for i in given {
            if self.entered.contains(&i) {
                continue;
            }
            self.root = i;
            let f = &self.t.ix.funcs[i];
            let bound = f
                .params
                .iter()
                .filter(|(_, ty)| self.is_router_type(f.file, *ty))
                .map(|(name, ty)| {
                    let mux = self.type_text(f.file, *ty).contains("ServeMux");
                    let r = Router { mux, ..Default::default() };
                    (name.clone(), Rc::new(RefCell::new(r)))
                })
                .collect();
            self.run(i, bound);
        }
    }

    fn frame(&self, file: usize, env: Env) -> Frame<'a> {
        Frame {
            file,
            env,
            routers: HashMap::new(),
            exprs: HashMap::new(),
            done: HashMap::new(),
            returned: None,
        }
    }

    fn run(&mut self, func: usize, bound: HashMap<String, R>) -> Option<R> {
        if self.stack.contains(&func) || self.stack.len() > 30 {
            return None;
        }
        let f = &self.t.ix.funcs[func];
        let body = field(f.node, "body")?;
        // Most functions have nothing to do with routes.
        if bound.is_empty() && !self.mentions_routes(f.file, body) {
            return None;
        }
        self.stack.push(func);
        let mut frame = self.frame(f.file, self.t.fn_env(func));
        frame.routers = bound;
        self.visit(body, &mut frame);
        self.stack.pop();
        frame.returned
    }

    fn mentions_routes(&self, file: usize, body: Node<'a>) -> bool {
        let s = self.t.text(file, body);
        [
            "gin.", "http.", ".GET(", ".POST(", ".PUT(", ".PATCH(", ".DELETE(", ".HandleFunc(",
            ".Handle(", ".Any(", ".Use(", ".Group(", "outer", "oute(", "outes(", "andler(", "Mux", "mux",
        ]
        .iter()
        .any(|k| s.contains(k))
    }

    /// Statements, in order.
    fn visit(&mut self, n: Node<'a>, f: &mut Frame<'a>) {
        match n.kind() {
            "short_var_declaration" | "assignment_statement" => {
                let l = field(n, "left").map(named).unwrap_or_default();
                let r = field(n, "right").map(named).unwrap_or_default();
                for (i, l) in l.iter().enumerate() {
                    let Some(v) = r.get(i).copied().or(if i == 0 { r.first().copied() } else { None })
                    else {
                        continue;
                    };
                    self.set(*l, v, f);
                }
            }
            "var_spec" => {
                let values = field(n, "value").map(named).unwrap_or_default();
                for (l, v) in field_all(n, "name").into_iter().zip(values) {
                    self.set(l, v, f);
                }
            }
            "return_statement" => {
                for c in named(n) {
                    let items = if c.kind() == "expression_list" { named(c) } else { vec![c] };
                    for x in items {
                        if let Some(r) = self.eval(x, f) {
                            f.returned.get_or_insert(r);
                        }
                    }
                }
            }
            "call_expression" | "composite_literal" | "func_literal" => {
                self.eval(n, f);
            }
            _ => {
                for c in named(n) {
                    self.visit(c, f);
                }
            }
        }
    }

    fn set(&mut self, l: Node<'a>, v: Node<'a>, f: &mut Frame<'a>) {
        let r = self.eval(v, f);
        match l.kind() {
            "identifier" => {
                let name = self.t.text(f.file, l).to_string();
                f.exprs.insert(name.clone(), v);
                let pkg = self.t.ix.file_pkg[f.file];
                if let Some(r) = r {
                    if !f.env.vars.contains_key(&name)
                        && self.t.ix.pkgs[pkg].vars.contains_key(&name)
                    {
                        self.globals.insert((pkg, name.clone()), r.clone());
                    }
                    f.routers.insert(name, r);
                }
            }
            "selector_expression" => {
                if let (Some(r), Some(o), Some(x)) = (r, field(l, "operand"), field(l, "field"))
                    && let Ty::Named(t) = self.t.infer(o, &f.env)
                {
                    self.fields.insert((t, self.t.text(f.file, x).to_string()), r);
                }
            }
            _ => {}
        }
    }

    /// The router an expression evaluates to, running whatever it calls on the way.
    fn eval(&mut self, n: Node<'a>, f: &mut Frame<'a>) -> Option<R> {
        if let Some(r) = f.done.get(&n.id()) {
            return r.clone();
        }
        let r = self.eval_inner(n, f);
        f.done.insert(n.id(), r.clone());
        r
    }

    fn eval_inner(&mut self, n: Node<'a>, f: &mut Frame<'a>) -> Option<R> {
        match n.kind() {
            "identifier" => {
                let name = self.t.text(f.file, n);
                if let Some(r) = f.routers.get(name) {
                    return Some(r.clone());
                }
                if f.env.vars.contains_key(name) {
                    return None;
                }
                let pkg = self.t.ix.file_pkg[f.file];
                self.globals.get(&(pkg, name.to_string())).cloned()
            }
            "selector_expression" => {
                let (o, x) = (field(n, "operand")?, field(n, "field")?);
                let name = self.t.text(f.file, x);
                match self.t.infer(o, &f.env) {
                    Ty::Named(t) => {
                        self.eval(o, f);
                        self.field_router(t, name)
                    }
                    Ty::Pkg(PkgRef::Repo(p)) => self.globals.get(&(p, name.to_string())).cloned(),
                    Ty::Pkg(PkgRef::Ext(p)) if p == HTTP && name == "DefaultServeMux" => {
                        Some(self.default_mux.clone())
                    }
                    // engine.RouterGroup
                    _ => self.eval(o, f),
                }
            }
            "unary_expression" | "parenthesized_expression" | "literal_element" => {
                self.eval(bare(n), f)
            }
            "composite_literal" => {
                let t = match self.t.infer(n, &f.env) {
                    Ty::Named(t) => Some(t),
                    _ => None,
                };
                for e in field(n, "body").map(named).unwrap_or_default() {
                    let (key, value) = match e.kind() {
                        "keyed_element" => (field(e, "key"), field(e, "value")),
                        _ => (None, Some(e)),
                    };
                    let r = value.and_then(|v| self.eval(v, f));
                    if let (Some(r), Some(t), Some(k)) = (r, t, key) {
                        self.fields.insert((t, self.t.text(f.file, k).to_string()), r);
                    }
                }
                None
            }
            "func_literal" => {
                if let Some(b) = field(n, "body") {
                    let before = f.returned.clone();
                    self.visit(b, f);
                    f.returned = before;
                }
                None
            }
            "call_expression" => self.eval_call(n, f),
            _ => {
                for c in named(n) {
                    self.eval(c, f);
                }
                None
            }
        }
    }

    fn field_router(&self, t: usize, name: &str) -> Option<R> {
        if let Some(r) = self.fields.get(&(t, name.to_string())) {
            return Some(r.clone());
        }
        // `s.GET` on a struct that embeds *gin.Engine
        let embedded = ["Engine", "RouterGroup", "ServeMux"];
        embedded.iter().find_map(|e| self.fields.get(&(t, e.to_string())).cloned())
    }

    fn eval_call(&mut self, n: Node<'a>, f: &mut Frame<'a>) -> Option<R> {
        let func = field(n, "function")?;
        let a = args(n);
        if func.kind() == "selector_expression" {
            let (o, x) = (field(func, "operand")?, field(func, "field")?);
            let name = self.t.text(f.file, x);
            let on = self.t.infer(o, &f.env);
            if let Ty::Pkg(PkgRef::Ext(p)) = &on {
                match (p.as_str(), name) {
                    (GIN, "New" | "Default") => return Some(R::default()),
                    (HTTP, "NewServeMux") => {
                        return Some(Rc::new(RefCell::new(Router { mux: true, ..Default::default() })));
                    }
                    (HTTP, "HandleFunc" | "Handle") => {
                        let mux = self.default_mux.clone();
                        return self.mux_call(mux, name, &a, f);
                    }
                    (HTTP, "StripPrefix") => {
                        let r = self.eval(*a.get(1)?, f)?;
                        r.borrow_mut().strip = self.t.string(a[0], &f.env);
                        return Some(r);
                    }
                    // http.ListenAndServe(addr, nil) and friends take the default mux
                    _ => {}
                }
            }
            if let Some(r) = self.eval(o, f) {
                let mux = r.borrow().mux;
                let out =
                    if mux { self.mux_call(r, name, &a, f) } else { self.gin_call(r, name, &a, f) };
                if out.is_some() {
                    return out;
                }
            }
        }

        let given: Vec<Option<R>> = a.iter().map(|x| self.eval(*x, f)).collect();
        let Ty::Func { ids, .. } = self.t.infer(func, &f.env) else {
            // A library wrapper, such as cors.Handler(mux), gives the mux back.
            return given.into_iter().flatten().find(|r| r.borrow().mux);
        };
        let callee = *ids.first()?;
        let g = &self.t.ix.funcs[callee];
        let gives: Vec<&str> =
            results(g.node).into_iter().map(|r| self.type_text(g.file, r)).collect();
        let handler_like = |s: &str| s.contains("Handler") || s.contains("Engine") || s.contains("ServeMux") || s.contains("RouterGroup");
        let mut bound = HashMap::new();
        for (i, r) in given.iter().enumerate() {
            let Some(r) = r else { continue };
            let Some((name, ty)) = g.params.get(i) else { continue };
            let wraps = r.borrow().mux
                && self.type_text(g.file, *ty).ends_with("Handler")
                && gives.iter().any(|t| t.ends_with("Handler"));
            if wraps {
                let mw = self.mw(callee, true, n, f);
                let mut b = r.borrow_mut();
                if !b.wraps.contains(&mw) {
                    b.wraps.push(mw);
                }
                drop(b);
                return Some(r.clone());
            }
            bound.insert(name.clone(), r.clone());
        }
        if bound.is_empty() && !gives.iter().any(|t| handler_like(t)) {
            return None;
        }
        // Not when it only makes one handler: those are not set-up code.
        if bound.is_empty() && !self.sets_up_routes(callee) {
            return None;
        }
        if callee != self.root {
            self.entered.insert(callee);
        }
        self.run(callee, bound)
    }

    fn sets_up_routes(&self, func: usize) -> bool {
        let f = &self.t.ix.funcs[func];
        let s = field(f.node, "body").map(|b| self.t.text(f.file, b)).unwrap_or("");
        ["gin.New", "gin.Default", "NewServeMux", "outer", "outes", "Mux"].iter().any(|k| s.contains(k))
            || self.t.ix.funcs[func].label.contains("oute")
    }

    fn mw(&self, func: usize, certain: bool, n: Node<'a>, f: &Frame<'a>) -> Mw {
        Mw {
            func,
            certain,
            line: n.start_position().row + 1,
            text: one_line(self.t.text(f.file, n)),
        }
    }

    // ---- gin ---------------------------------------------------------------

    fn gin_call(
        &mut self,
        r: R,
        name: &str,
        a: &[Node<'a>],
        f: &mut Frame<'a>,
    ) -> Option<R> {
        match name {
            "Use" => {
                for x in a {
                    let m = self.middleware(*x, f);
                    r.borrow_mut().mws.extend(m);
                }
                Some(r)
            }
            "Group" => {
                let path = a.first().map(|p| self.t.string(*p, &f.env)).unwrap_or_default();
                let mut mws = r.borrow().mws.clone();
                for x in a.iter().skip(1) {
                    mws.extend(self.middleware(*x, f));
                }
                let prefix = join(&r.borrow().prefix, &path);
                Some(Rc::new(RefCell::new(Router { prefix, mws, ..Default::default() })))
            }
            _ => {
                let (methods, rest): (Vec<String>, &[Node<'a>]) = match name {
                    v if VERBS.contains(&v) => (vec![v.to_string()], a),
                    "Any" => (vec!["ANY".into()], a),
                    "Handle" => (vec![self.method_name(*a.first()?, f)], &a[1..]),
                    "Match" => {
                        let list = named(field(*a.first()?, "body")?);
                        (list.into_iter().map(|m| self.method_name(m, f)).collect(), &a[1..])
                    }
                    _ => return None,
                };
                let (path, handlers) = rest.split_first()?;
                let (last, before) = handlers.split_last()?;
                let path = join(&r.borrow().prefix, &self.t.string(*path, &f.env));
                let mut mws = r.borrow().mws.clone();
                for x in before {
                    mws.extend(self.middleware(*x, f));
                }
                let (handler, more) = self.handler(*last, f, 0);
                mws.extend(more);
                if let Some(handler) = handler {
                    self.record(r.clone(), methods, path, handler, mws);
                }
                Some(r)
            }
        }
    }

    /// `http.MethodGet` or `"GET"`.
    fn method_name(&self, n: Node<'a>, f: &Frame<'a>) -> String {
        let n = bare(n);
        let t = self.t.text(f.file, n);
        match t.rsplit_once("Method") {
            Some((_, m)) if n.kind() == "selector_expression" => m.to_uppercase(),
            _ => unquote(t).to_uppercase(),
        }
    }

    fn record(&mut self, router: R, methods: Vec<String>, path: String, handler: usize, mws: Vec<Mw>) {
        let root = self.root;
        self.records.push(Record { router, methods, path, handler, mws, root });
    }

    // ---- net/http ----------------------------------------------------------

    fn mux_call(
        &mut self,
        r: R,
        name: &str,
        a: &[Node<'a>],
        f: &mut Frame<'a>,
    ) -> Option<R> {
        if !matches!(name, "Handle" | "HandleFunc") {
            return None;
        }
        let (p, h) = (*a.first()?, *a.get(1)?);
        let pattern = self.t.string(p, &f.env);
        // `GET /users`, or a lone path
        let (method, path) = match pattern.split_once(char::is_whitespace) {
            Some((m, p)) if VERBS.contains(&m) => (Some(m.to_string()), p.trim().to_string()),
            _ => (None, pattern.clone()),
        };
        // `example.com/users` is a path on one host
        let path = match path.find('/') {
            Some(i) if i > 0 && !path.starts_with('{') => path[i..].to_string(),
            _ => path,
        };
        if let Some(sub) = self.eval(h, f) {
            if !Rc::ptr_eq(&sub, &r) {
                let strip = std::mem::take(&mut sub.borrow_mut().strip);
                sub.borrow_mut().mounts.push((r.clone(), strip));
            }
            return Some(r);
        }
        let (handler, mws) = self.handler(h, f, 0);
        let Some(handler) = handler else { return Some(r) };
        let methods = match method {
            Some(m) => vec![m],
            None => {
                let m = self.checked_methods(handler);
                if m.is_empty() { vec!["ANY".into()] } else { m }
            }
        };
        self.record(r.clone(), methods, path, handler, mws);
        Some(r)
    }

    /// The methods a handler compares `r.Method` with.
    fn checked_methods(&self, func: usize) -> Vec<String> {
        fn look<'a>(w: &Walk<'_, 'a>, n: Node<'a>, file: usize, out: &mut Vec<String>) {
            let is_method = |n: Node<'a>| {
                let t = w.t.text(file, n);
                t.ends_with(".Method") && n.kind() == "selector_expression"
            };
            let mut add = |n: Node<'a>| {
                let t = w.t.text(file, n);
                let m = match t.rsplit_once("Method") {
                    Some((_, m)) if t.starts_with("http.") => m.to_uppercase(),
                    _ => unquote(t).to_uppercase(),
                };
                if VERBS.contains(&m.as_str()) && !out.contains(&m) {
                    out.push(m);
                }
            };
            match n.kind() {
                "binary_expression" => {
                    if let (Some(l), Some(r)) = (field(n, "left"), field(n, "right")) {
                        if is_method(l) {
                            add(r);
                        } else if is_method(r) {
                            add(l);
                        }
                    }
                }
                "expression_switch_statement" if field(n, "value").is_some_and(is_method) => {
                    for c in named(n).into_iter().filter(|c| c.kind() == "expression_case") {
                        field(c, "value").map(named).unwrap_or_default().into_iter().for_each(&mut add);
                    }
                }
                _ => {}
            }
            for c in named(n) {
                look(w, c, file, out);
            }
        }
        let f = &self.t.ix.funcs[func];
        let mut out = Vec::new();
        look(self, f.node, f.file, &mut out);
        out
    }

    // ---- handlers ----------------------------------------------------------

    fn is_handler_func(&self, func: usize) -> bool {
        let f = &self.t.ix.funcs[func];
        f.params.iter().any(|(_, t)| {
            let t = self.type_text(f.file, *t);
            t.contains("gin.Context") || t.contains("http.Request") || t.contains("http.ResponseWriter")
        })
    }

    /// Could this argument be a handler, rather than some option?
    fn handler_like(&self, n: Node<'a>, f: &Frame<'a>, depth: usize) -> bool {
        if depth > 6 {
            return false;
        }
        match n.kind() {
            "func_literal" => true,
            "identifier" | "selector_expression" => match self.t.infer(n, &f.env) {
                Ty::Func { ids, .. } => ids.iter().any(|i| self.is_handler_func(*i)),
                Ty::Named(t) => self.t.ix.find_method(t, "ServeHTTP").is_some(),
                Ty::Ext(e) => e.path.ends_with("Handler") || e.path.ends_with("HandlerFunc"),
                _ => f
                    .exprs
                    .get(self.t.text(f.file, n))
                    .is_some_and(|x| x.id() != n.id() && self.handler_like(*x, f, depth + 1)),
            },
            "call_expression" => {
                let Some(func) = field(n, "function") else { return false };
                match self.t.infer(func, &f.env) {
                    Ty::Func { ids, .. } => ids.first().is_some_and(|i| {
                        let g = &self.t.ix.funcs[*i];
                        results(g.node)
                            .iter()
                            .any(|r| self.type_text(g.file, *r).contains("Handler"))
                    }),
                    Ty::Ext(_) => args(n).iter().any(|a| self.handler_like(*a, f, depth + 1)),
                    _ => false,
                }
            }
            "unary_expression" | "composite_literal" | "parenthesized_expression" => {
                match self.t.infer(n, &f.env) {
                    Ty::Named(t) => self.t.ix.find_method(t, "ServeHTTP").is_some(),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// The function behind a handler expression, and the middleware wrapped around it.
    fn handler(&self, n: Node<'a>, f: &Frame<'a>, depth: usize) -> (Option<usize>, Vec<Mw>) {
        if depth > 8 {
            return (None, Vec::new());
        }
        let n = bare(n);
        match n.kind() {
            "func_literal" => (self.t.ix.literals.get(&(f.file, n.id())).copied(), Vec::new()),
            // `handlers...`
            "variadic_argument" => match n.named_child(0) {
                Some(c) => self.handler(c, f, depth + 1),
                None => (None, Vec::new()),
            },
            "identifier" | "selector_expression" | "composite_literal" => {
                match self.t.infer(n, &f.env) {
                    Ty::Func { ids, .. } => (ids.first().copied(), Vec::new()),
                    Ty::Named(t) => (self.t.ix.find_method(t, "ServeHTTP"), Vec::new()),
                    _ => match f.exprs.get(self.t.text(f.file, n)) {
                        Some(x) if x.id() != n.id() => self.handler(*x, f, depth + 1),
                        _ => (None, Vec::new()),
                    },
                }
            }
            "call_expression" => {
                let Some(func) = field(n, "function") else { return (None, Vec::new()) };
                let a = args(n);
                let inner = a.iter().rev().find(|x| self.handler_like(**x, f, 0)).copied();
                match (self.t.infer(func, &f.env), inner) {
                    // auth(handler)
                    (Ty::Func { ids, certain, .. }, Some(x)) => {
                        let (h, more) = self.handler(x, f, depth + 1);
                        let mut mws: Vec<Mw> =
                            ids.iter().map(|i| self.mw(*i, certain, n, f)).collect();
                        // everything before the handler in the same call
                        for y in a.iter().take_while(|y| y.id() != x.id()) {
                            if self.handler_like(*y, f, 0) {
                                mws.extend(self.middleware(*y, f));
                            }
                        }
                        mws.extend(more);
                        match h {
                            Some(h) => (Some(h), mws),
                            None => (ids.first().copied(), Vec::new()),
                        }
                    }
                    // newHandler(deps)
                    (Ty::Func { ids, .. }, None) => (ids.first().copied(), Vec::new()),
                    // http.HandlerFunc(x), gin.WrapF(x)
                    (_, Some(x)) => self.handler(x, f, depth + 1),
                    // a library's own middleware applied twice: auth.New(opts)(handler)
                    _ => (None, Vec::new()),
                }
            }
            _ => (None, Vec::new()),
        }
    }

    fn middleware(&self, n: Node<'a>, f: &Frame<'a>) -> Vec<Mw> {
        let n = bare(n);
        match n.kind() {
            "func_literal" => self
                .t
                .ix
                .literals
                .get(&(f.file, n.id()))
                .map(|i| vec![self.mw(*i, true, n, f)])
                .unwrap_or_default(),
            "identifier" | "selector_expression" => match self.t.infer(n, &f.env) {
                Ty::Func { ids, certain, .. } => {
                    ids.into_iter().map(|i| self.mw(i, certain, n, f)).collect()
                }
                _ => match f.exprs.get(self.t.text(f.file, n)) {
                    Some(x) if x.id() != n.id() && x.kind() == "call_expression" => {
                        self.middleware(*x, f)
                    }
                    _ => Vec::new(),
                },
            },
            "call_expression" => {
                let Some(func) = field(n, "function") else { return Vec::new() };
                match self.t.infer(func, &f.env) {
                    Ty::Func { ids, certain, .. } => {
                        ids.into_iter().map(|i| self.mw(i, certain, n, f)).collect()
                    }
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    // ---- results -----------------------------------------------------------

    fn finish(self) -> Vec<Route> {
        let mut out: Vec<Route> = Vec::new();
        for r in &self.records {
            // Seen better from the code that calls this function.
            if self.entered.contains(&r.root) {
                continue;
            }
            for (prefix, wraps) in mounts(&r.router, 0) {
                let path = clean(&if r.router.borrow().mux {
                    join(&prefix, &r.path)
                } else {
                    r.path.clone()
                });
                let mut mws: Vec<Mw> = Vec::new();
                for m in wraps.iter().chain(&r.mws) {
                    if m.func != r.handler && !mws.iter().any(|x| x.func == m.func) {
                        mws.push(m.clone());
                    }
                }
                for m in &r.methods {
                    let dup = out
                        .iter()
                        .any(|o| o.method == *m && o.path == path && o.handler == r.handler);
                    if !dup {
                        out.push(Route {
                            method: m.clone(),
                            path: path.clone(),
                            handler: r.handler,
                            mws: mws.clone(),
                        });
                    }
                }
            }
        }
        out
    }
}

/// Every (prefix, middleware) a mux is reachable under.
fn mounts(r: &R, depth: usize) -> Vec<(String, Vec<Mw>)> {
    let b = r.borrow();
    if b.mounts.is_empty() || depth > 6 {
        return vec![(String::new(), b.wraps.clone())];
    }
    // Often mounted twice: under a configurable base path, and without one.
    let fixed = b.mounts.iter().any(|m| !m.1.starts_with('{'));
    let mut out: Vec<(String, Vec<Mw>)> = Vec::new();
    for (parent, prefix) in b.mounts.iter().filter(|m| !fixed || !m.1.starts_with('{')) {
        for (p, w) in mounts(parent, depth + 1) {
            let full = join(&p, prefix);
            if out.iter().any(|o| o.0 == full) {
                continue;
            }
            let mut w = w;
            w.extend(b.wraps.iter().cloned());
            out.push((full, w));
        }
    }
    out
}

fn join(a: &str, b: &str) -> String {
    if b.is_empty() {
        return a.to_string();
    }
    let sep = !a.ends_with('/') && !b.starts_with('/') && !a.is_empty();
    format!("{a}{}{b}", if sep { "/" } else { "" })
}

fn clean(p: &str) -> String {
    let mut out = String::with_capacity(p.len() + 1);
    if !p.starts_with('/') && !p.starts_with('{') {
        out.push('/');
    }
    for c in p.chars() {
        if !(c == '/' && out.ends_with('/')) {
            out.push(c);
        }
    }
    out
}
