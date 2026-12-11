//! Works out the type of an expression, and which methods a call can reach.

use super::index::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

pub type Subst = HashMap<String, Ty>;

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Unknown,
    /// A value of a repo type.
    Named { t: usize, args: Vec<Ty> },
    /// A repo type itself, for static members.
    Cls { t: usize, args: Vec<Ty> },
    /// Anything from outside the repo, by the name of its type.
    Ext(Ext),
    /// A method of something from outside the repo, not called yet.
    ExtMethod { on: Ext, name: String, targs: Vec<Ty> },
    /// Overloads of a repo method.
    Func(Box<Func>),
    Str(String),
    /// A type parameter.
    Param(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Func {
    pub ids: Vec<usize>,
    /// What it is called on.
    pub on: Ty,
    pub targs: Vec<Ty>,
    /// `base.Method()`: no overriding.
    pub exact: bool,
    /// Called as `x.Method()` with x as the first parameter.
    pub extension: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ext {
    pub name: String,
    pub args: Vec<Ty>,
    /// Mongo collection name.
    pub table: Option<String>,
}

impl Ext {
    pub fn new(name: &str, args: Vec<Ty>) -> Self {
        Ext { name: name.into(), args, table: None }
    }
    pub fn is_collection(&self) -> bool {
        COLLECTIONS.contains(&self.name.as_str())
    }
}

const COLLECTIONS: &[&str] = &[
    "List", "IList", "IEnumerable", "ICollection", "IReadOnlyList", "IReadOnlyCollection",
    "IQueryable", "IOrderedQueryable", "IOrderedEnumerable", "DbSet", "HashSet", "ISet",
    "IAsyncEnumerable", "IMongoCollection", "IFindFluent", "Queue", "Stack", "Array", "Collection",
    "IIncludableQueryable", "IMongoQueryable", "ImmutableList", "ImmutableArray", "ConcurrentBag",
];

/// Wrappers that stand for what is inside them.
const TRANSPARENT: &[&str] = &["Task", "ValueTask", "ActionResult", "Nullable", "Lazy"];

#[derive(Debug, Clone, Default)]
pub struct Env {
    pub file: usize,
    pub class: Option<usize>,
    pub func: Option<usize>,
    pub vars: HashMap<String, Ty>,
}

pub struct Infer<'a> {
    pub ix: Index<'a>,
    /// Direct bases of each type, resolved.
    pub base_tys: Vec<Vec<Ty>>,
    /// Types that derive from or implement each type, at any distance.
    pub subs: Vec<Vec<usize>>,
    /// Dependency injection: which classes are registered for an interface.
    pub registered: HashMap<usize, Vec<usize>>,
    /// MediatR-style handlers of each message type.
    pub handlers: HashMap<usize, Vec<usize>>,
    /// Generic repo types as used with real type arguments anywhere.
    pub closed: HashMap<usize, Vec<Vec<Ty>>>,
    /// What constructors and methods store into members.
    pub stored: HashMap<(usize, String), Vec<(usize, usize, Node<'a>)>>,
    depth: Cell<usize>,
    busy: RefCell<HashSet<String>>,
    envs: RefCell<HashMap<usize, Env>>,
    resolved: RefCell<HashMap<(usize, Option<usize>, String, usize), Option<usize>>>,
}

pub fn arguments<'a>(n: Node<'a>) -> Vec<Node<'a>> {
    field(n, "arguments")
        .or_else(|| child(n, "argument_list"))
        .map(named)
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.kind() == "argument")
        .collect()
}

/// The expression in an argument, past any `name:`.
pub fn value_of<'a>(arg: Node<'a>) -> Option<Node<'a>> {
    let name = field(arg, "name").map(|n| n.id());
    named(arg).into_iter().rfind(|c| Some(c.id()) != name)
}

impl<'a> Infer<'a> {
    pub fn new(ix: Index<'a>) -> Self {
        let n = ix.types.len();
        let mut t = Infer {
            ix,
            base_tys: vec![Vec::new(); n],
            subs: vec![Vec::new(); n],
            registered: HashMap::new(),
            handlers: HashMap::new(),
            closed: HashMap::new(),
            stored: HashMap::new(),
            depth: Cell::new(0),
            busy: Default::default(),
            envs: Default::default(),
            resolved: Default::default(),
        };
        for i in 0..n {
            let b = t.ix.types[i].bases.clone();
            let tys = b
                .into_iter()
                .map(|(file, x)| t.ty(file, Some(i), x, &Subst::new(), &mut Vec::new()))
                .collect();
            t.base_tys[i] = tys;
        }
        for i in 0..n {
            for (b, _) in t.all_bases(i, &[]) {
                if b != i {
                    t.subs[b].push(i);
                }
            }
        }
        t.survey();
        t.envs.borrow_mut().clear();
        t
    }

    pub fn text(&self, file: usize, n: Node) -> &'a str {
        n.utf8_text(self.ix.files[file].src.as_bytes()).unwrap_or("")
    }

    fn guarded<T>(&self, key: String, fallback: T, f: impl FnOnce() -> T) -> T {
        if self.depth.get() > 100 || !self.busy.borrow_mut().insert(key.clone()) {
            return fallback;
        }
        self.depth.set(self.depth.get() + 1);
        let r = f();
        self.depth.set(self.depth.get() - 1);
        self.busy.borrow_mut().remove(&key);
        r
    }

    // ---- types -------------------------------------------------------------

    fn find_type(&self, file: usize, class: Option<usize>, parts: &[String], arity: usize) -> Option<usize> {
        let key = (file, class, parts.join("."), arity);
        if let Some(r) = self.resolved.borrow().get(&key) {
            return *r;
        }
        // A nested type may come from a base class.
        let mut r = self.ix.resolve(file, class, parts, arity);
        if r.is_none() && let Some(c) = class {
            r = self.all_bases(c, &[]).into_iter().skip(1).find_map(|(b, _)| {
                let full = format!("{}.{}", self.ix.types[b].full, parts.join("."));
                let found = self.ix.by_name.get(parts.last()?)?;
                found.iter().copied().find(|t| self.ix.types[*t].full == full)
            });
        }
        self.resolved.borrow_mut().insert(key, r);
        r
    }

    /// The type a type expression stands for. Collects the repo types in it.
    pub fn ty(
        &self,
        file: usize,
        class: Option<usize>,
        n: Node<'a>,
        s: &Subst,
        models: &mut Vec<usize>,
    ) -> Ty {
        match n.kind() {
            "nullable_type" | "array_type" | "ref_type" | "scoped_type" => {
                let Some(inner) = field(n, "type").or(n.named_child(0)) else { return Ty::Unknown };
                let t = self.ty(file, class, inner, s, models);
                if n.kind() == "array_type" { Ty::Ext(Ext::new("Array", vec![t])) } else { t }
            }
            "tuple_type" => {
                for e in named(n) {
                    if let Some(t) = field(e, "type") {
                        self.ty(file, class, t, s, models);
                    }
                }
                Ty::Unknown
            }
            "identifier" | "generic_name" | "qualified_name" | "alias_qualified_name" => {
                let args: Vec<Ty> = type_args(n)
                    .into_iter()
                    .map(|a| self.ty(file, class, a, s, models))
                    .collect();
                let mut parts = Vec::new();
                name_parts(&self.ix.files[file], n, &mut parts);
                if parts.len() == 1 && args.is_empty() {
                    if let Some(t) = s.get(&parts[0]) {
                        return t.clone();
                    }
                    if self.is_type_param(class, n, &parts[0], file) {
                        return Ty::Param(parts.remove(0));
                    }
                }
                if let Some(t) = self.find_type(file, class, &parts, args.len()) {
                    if !models.contains(&t) {
                        models.push(t);
                    }
                    return Ty::Named { t, args };
                }
                let name = parts.pop().unwrap_or_default();
                if TRANSPARENT.contains(&name.as_str()) {
                    return args.into_iter().next().unwrap_or(Ty::Unknown);
                }
                Ty::Ext(Ext::new(&name, args))
            }
            _ => Ty::Unknown,
        }
    }

    fn is_type_param(&self, class: Option<usize>, n: Node<'a>, name: &str, file: usize) -> bool {
        let mut c = class;
        while let Some(t) = c {
            if self.ix.types[t].type_params.iter().any(|p| p == name) {
                return true;
            }
            c = self.ix.types[t].outer;
        }
        let mut cur = n.parent();
        while let Some(p) = cur {
            if p.kind() == "method_declaration" {
                return child(p, "type_parameter_list").map(named).unwrap_or_default().iter().any(
                    |x| field(*x, "name").is_some_and(|x| self.text(file, x) == name),
                );
            }
            cur = p.parent();
        }
        false
    }

    pub fn subst_of(&self, t: usize, args: &[Ty]) -> Subst {
        self.ix.types[t].type_params.iter().cloned().zip(args.iter().cloned()).collect()
    }

    pub fn apply(&self, t: &Ty, s: &Subst) -> Ty {
        let many = |v: &[Ty]| v.iter().map(|x| self.apply(x, s)).collect::<Vec<_>>();
        match t {
            Ty::Param(p) => s.get(p).cloned().unwrap_or_else(|| t.clone()),
            Ty::Named { t, args } => Ty::Named { t: *t, args: many(args) },
            Ty::Ext(e) => Ty::Ext(Ext { args: many(&e.args), ..e.clone() }),
            _ => t.clone(),
        }
    }

    /// A type and everything it derives from or implements, with type arguments.
    pub fn all_bases(&self, t: usize, args: &[Ty]) -> Vec<(usize, Vec<Ty>)> {
        let mut out = vec![(t, args.to_vec())];
        let mut i = 0;
        while i < out.len() && out.len() < 60 {
            let (c, args) = out[i].clone();
            let s = self.subst_of(c, &args);
            for b in &self.base_tys[c] {
                if let Ty::Named { t, args } = self.apply(b, &s)
                    && !out.iter().any(|(x, a)| *x == t && *a == args)
                {
                    out.push((t, args));
                }
            }
            i += 1;
        }
        out
    }

    /// Bases from outside the repo, at any distance.
    pub fn ext_bases(&self, t: usize, args: &[Ty]) -> Vec<Ext> {
        let mut out = Vec::new();
        for (c, args) in self.all_bases(t, args) {
            let s = self.subst_of(c, &args);
            for b in &self.base_tys[c] {
                if let Ty::Ext(e) = self.apply(b, &s) {
                    out.push(e);
                }
            }
        }
        out
    }

    pub fn is_a(&self, t: usize, ext: &[&str]) -> bool {
        self.ext_bases(t, &[]).iter().any(|e| ext.contains(&e.name.as_str()))
    }

    // ---- what the whole repo says ------------------------------------------

    fn survey(&mut self) {
        // Handlers: class CreateHandler : IRequestHandler<Create, int>
        let mut handlers: HashMap<usize, Vec<usize>> = HashMap::new();
        for i in 0..self.ix.types.len() {
            if self.ix.types[i].shape == Shape::Interface || self.ix.types[i].is_abstract {
                continue;
            }
            let repo = self
                .all_bases(i, &[])
                .into_iter()
                .map(|(t, a)| (self.ix.types[t].name.clone(), a));
            let ext = self.ext_bases(i, &[]).into_iter().map(|e| (e.name, e.args));
            for (name, args) in repo.chain(ext) {
                if name.ends_with("Handler")
                    && name != "AuthorizationHandler"
                    && let Some(Ty::Named { t, .. }) = args.first()
                {
                    let v = handlers.entry(*t).or_default();
                    if !v.contains(&i) {
                        v.push(i);
                    }
                }
            }
        }
        self.handlers = handlers;

        let (mut regs, mut closed, mut stored) = (HashMap::new(), HashMap::new(), HashMap::new());
        for (i, f) in self.ix.files.iter().enumerate() {
            let env = Env { file: i, ..Default::default() };
            self.survey_node(f.tree.root_node(), &env, &mut regs, &mut closed);
        }
        for i in 0..self.ix.funcs.len() {
            let f = &self.ix.funcs[i];
            if f.role == Role::Ctor || f.role == Role::Method {
                self.survey_stores(f.node, i, &mut stored);
            }
        }
        self.registered = regs;
        self.closed = closed;
        self.stored = stored;
    }

    fn survey_node(
        &self,
        n: Node<'a>,
        env: &Env,
        regs: &mut HashMap<usize, Vec<usize>>,
        closed: &mut HashMap<usize, Vec<Vec<Ty>>>,
    ) {
        match n.kind() {
            "invocation_expression" => self.registration(n, env, regs),
            "generic_name" => {
                let class = self.class_at(env.file, n);
                if let Ty::Named { t, args } =
                    self.ty(env.file, class, n, &Subst::new(), &mut Vec::new())
                    && args.iter().any(|a| matches!(a, Ty::Named { .. }))
                {
                    let v = closed.entry(t).or_default();
                    if !v.contains(&args) {
                        v.push(args);
                    }
                }
            }
            _ => {}
        }
        for c in named(n) {
            self.survey_node(c, env, regs, closed);
        }
    }

    /// The class a node is written in.
    pub fn class_at(&self, file: usize, n: Node<'a>) -> Option<usize> {
        let mut names = Vec::new();
        let mut arity = 0;
        let mut cur = n.parent();
        while let Some(p) = cur {
            if p.kind().ends_with("_declaration")
                && (p.kind().starts_with("class") || p.kind().starts_with("record")
                    || p.kind().starts_with("struct") || p.kind().starts_with("interface"))
                && let Some(x) = field(p, "name")
            {
                if names.is_empty() {
                    arity = child(p, "type_parameter_list").map(|l| named(l).len()).unwrap_or(0);
                }
                names.push(self.text(file, x).to_string());
            }
            if p.kind().contains("namespace") && let Some(x) = field(p, "name") {
                names.push(self.text(file, x).to_string());
            }
            cur = p.parent();
        }
        let last = names.first()?;
        let mut full = names.clone();
        full.reverse();
        let full = full.join(".");
        self.ix.by_name.get(last)?.iter().copied().find(|t| {
            let i = &self.ix.types[*t];
            i.type_params.len() == arity && (i.full == full || i.full.ends_with(&format!(".{full}")))
        })
    }

    /// `services.AddScoped<IFoo, Foo>()` and its many relatives.
    fn registration(&self, n: Node<'a>, env: &Env, regs: &mut HashMap<usize, Vec<usize>>) {
        let Some(f) = field(n, "function") else { return };
        let Some(name) = field(f, "name") else { return };
        let method = simple_name(&self.ix.files[env.file], name);
        let adds = method.starts_with("Add") || method.starts_with("TryAdd") || method.starts_with("Replace");
        let autofac = method == "As";
        if !adds && !autofac {
            return;
        }
        let class = self.class_at(env.file, n);
        let resolve = |x: Node<'a>| match self.ty(env.file, class, x, &Subst::new(), &mut Vec::new()) {
            Ty::Named { t, .. } => Some(t),
            _ => None,
        };
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        let targs: Vec<Option<usize>> = type_args(name).into_iter().map(resolve).collect();
        if autofac {
            // builder.RegisterType<Foo>().As<IFoo>()
            let inner = field(f, "expression").and_then(|e| find(e, |x| {
                x.kind() == "generic_name"
                    && simple_name(&self.ix.files[env.file], x).starts_with("Register")
            }));
            if let (Some(Some(i)), Some(g)) = (targs.first().copied(), inner)
                && let Some(Some(c)) = type_args(g).into_iter().next().map(resolve)
            {
                pairs.push((i, c));
            }
        } else if let (Some(Some(i)), Some(Some(c))) = (targs.first(), targs.get(1)) {
            pairs.push((*i, *c));
        } else if let Some(Some(i)) = targs.first() {
            // AddScoped<IFoo>(sp => new Foo(...))
            for a in arguments(n) {
                if let Some(x) = find(a, |x| x.kind() == "object_creation_expression")
                    && let Some(c) = field(x, "type").and_then(resolve)
                {
                    pairs.push((*i, c));
                }
            }
        } else {
            // AddScoped(typeof(IRepo<>), typeof(Repo<>))
            let t: Vec<usize> = arguments(n)
                .into_iter()
                .filter_map(value_of)
                .filter(|v| v.kind() == "typeof_expression")
                .filter_map(|v| {
                    let x = field(v, "type")?;
                    resolve(x).or_else(|| {
                        // `Repo<>` has no arguments to count
                        let f = &self.ix.files[env.file];
                        let name = simple_name(f, x);
                        self.ix.by_name.get(name)?.first().copied()
                    })
                })
                .collect();
            if let [i, c] = t[..] {
                pairs.push((i, c));
            }
        }
        for (i, c) in pairs {
            let v = regs.entry(i).or_default();
            if i != c && !v.contains(&c) {
                v.push(c);
            }
        }
    }

    fn survey_stores(
        &self,
        n: Node<'a>,
        func: usize,
        stored: &mut HashMap<(usize, String), Vec<(usize, usize, Node<'a>)>>,
    ) {
        if n.kind() == "assignment_expression"
            && let (Some(l), Some(r)) = (field(n, "left"), field(n, "right"))
        {
            let f = &self.ix.funcs[func];
            let name = match l.kind() {
                "identifier" => Some(self.text(f.file, l)),
                "member_access_expression"
                    if field(l, "expression").is_some_and(|e| e.kind() == "this") =>
                {
                    field(l, "name").map(|x| self.text(f.file, x))
                }
                _ => None,
            };
            if let Some(name) = name
                && self.ix.types[f.class].by_member.contains_key(name)
            {
                let key = (f.class, name.to_string());
                stored.entry(key).or_default().push((f.file, func, r));
            }
        }
        for c in named(n) {
            self.survey_stores(c, func, stored);
        }
    }

    /// Real types a type parameter of `t` is ever given.
    pub fn arguments_for(&self, t: usize, param: &str) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        let mut add = |x: &Ty| {
            if let Ty::Named { t, .. } = x
                && !out.contains(t)
            {
                out.push(*t);
            }
        };
        let pos = self.ix.types[t].type_params.iter().position(|p| p == param);
        let Some(pos) = pos else { return out };
        for s in &self.subs[t] {
            for (b, args) in self.all_bases(*s, &[]) {
                if b == t && let Some(a) = args.get(pos) {
                    add(a);
                }
            }
        }
        // IRepo<Order> injected somewhere, served by Repo<T> : IRepo<T>
        for (b, args) in self.all_bases(t, &[]) {
            let own: Vec<Ty> =
                self.ix.types[t].type_params.iter().map(|p| Ty::Param(p.clone())).collect();
            let args = if b == t { own } else { args };
            let at = args.iter().position(|a| *a == Ty::Param(param.to_string()));
            if let (Some(i), Some(uses)) = (at, self.closed.get(&b)) {
                for u in uses {
                    if let Some(a) = u.get(i) {
                        add(a);
                    }
                }
            }
        }
        out
    }

    // ---- environments ------------------------------------------------------

    pub fn this(&self, class: usize) -> Ty {
        let args =
            self.ix.types[class].type_params.iter().map(|p| Ty::Param(p.clone())).collect();
        Ty::Named { t: class, args }
    }

    pub fn param_env(&self, func: usize) -> Env {
        let f = &self.ix.funcs[func];
        let mut env = Env {
            file: f.file,
            class: Some(f.class),
            func: Some(func),
            vars: HashMap::new(),
        };
        for p in &f.params {
            let t = p
                .ty
                .map(|t| self.ty(f.file, Some(f.class), t, &Subst::new(), &mut Vec::new()))
                .unwrap_or(Ty::Unknown);
            env.vars.insert(p.name.clone(), t);
        }
        env
    }

    /// If `n` introduces variables, add them to `env`.
    pub fn bind(&self, n: Node<'a>, env: &mut Env) {
        let ty = |t: Node<'a>, env: &Env| {
            self.ty(env.file, env.class, t, &Subst::new(), &mut Vec::new())
        };
        match n.kind() {
            "variable_declaration" => {
                let declared = field(n, "type").map(|t| ty(t, env)).unwrap_or(Ty::Unknown);
                for v in named(n).into_iter().filter(|c| c.kind() == "variable_declarator") {
                    let Some(nn) = field(v, "name") else { continue };
                    let value = named(v).into_iter().rfind(|c| c.id() != nn.id());
                    let t = match (&declared, value) {
                        (Ty::Unknown, Some(x)) => self.infer(x, env),
                        // `string sql = "SELECT"`, or an interface holding a known class
                        (_, Some(x)) => match self.infer(x, env) {
                            s @ Ty::Str(_) => s,
                            t @ Ty::Named { .. } if x.kind() == "object_creation_expression" => t,
                            _ => declared.clone(),
                        },
                        _ => declared.clone(),
                    };
                    env.vars.insert(self.text(env.file, nn).to_string(), t);
                }
            }
            "foreach_statement" => {
                if let (Some(l), Some(r)) = (field(n, "left"), field(n, "right"))
                    && l.kind() == "identifier"
                {
                    let mut t = field(n, "type").map(|t| ty(t, env)).unwrap_or(Ty::Unknown);
                    if t == Ty::Unknown {
                        t = elem(&self.infer(r, env));
                    }
                    env.vars.insert(self.text(env.file, l).to_string(), t);
                }
            }
            "declaration_pattern" | "declaration_expression" | "catch_declaration" => {
                if let (Some(t), Some(x)) = (field(n, "type"), field(n, "name")) {
                    let t = ty(t, env);
                    env.vars.insert(self.text(env.file, x).to_string(), t);
                }
            }
            "from_clause" => {
                if let Some(x) = field(n, "name") {
                    let src = named(n).into_iter().rfind(|c| c.id() != x.id());
                    let t = src.map(|s| elem(&self.infer(s, env))).unwrap_or(Ty::Unknown);
                    env.vars.insert(self.text(env.file, x).to_string(), t);
                }
            }
            "assignment_expression" => {
                // sql += "..."; also a later `x = new Foo()`
                if let (Some(l), Some(r)) = (field(n, "left"), field(n, "right"))
                    && l.kind() == "identifier"
                {
                    let name = self.text(env.file, l);
                    let Some(old) = env.vars.get(name).cloned() else { return };
                    let op = field(n, "operator").map(|o| self.text(env.file, o)).unwrap_or("=");
                    match (old, self.infer(r, env)) {
                        (Ty::Str(a), Ty::Str(b)) => {
                            let s = if op == "+=" { format!("{a} {b}") } else { b };
                            env.vars.insert(name.to_string(), Ty::Str(s));
                        }
                        (Ty::Unknown, t) if t != Ty::Unknown => {
                            env.vars.insert(name.to_string(), t);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    /// Local variables of a whole function.
    pub fn fn_env(&self, func: usize) -> Env {
        if let Some(e) = self.envs.borrow().get(&func) {
            return e.clone();
        }
        let fallback = self.param_env(func);
        let env = self.guarded(format!("e{func}"), fallback.clone(), || {
            let mut env = fallback;
            fn all<'a>(t: &Infer<'a>, n: Node<'a>, env: &mut Env) {
                t.bind(n, env);
                for c in named(n) {
                    all(t, c, env);
                }
            }
            all(self, self.ix.funcs[func].node, &mut env);
            env
        });
        self.envs.borrow_mut().insert(func, env.clone());
        env
    }

    /// Names and types of a lambda's parameters, given what it is passed to.
    pub fn lambda_params(&self, lambda: Node<'a>, given: &[Ty], env: &mut Env) {
        let Some(p) = field(lambda, "parameters") else { return };
        let list: Vec<(String, Option<Node<'a>>)> = if p.kind() == "parameter_list" {
            params(p, &self.ix.files[env.file]).into_iter().map(|p| (p.name, p.ty)).collect()
        } else {
            vec![(self.text(env.file, p).to_string(), None)]
        };
        for (i, (name, ty)) in list.into_iter().enumerate() {
            let t = match ty {
                Some(t) => self.ty(env.file, env.class, t, &Subst::new(), &mut Vec::new()),
                None => given.get(i).cloned().unwrap_or(Ty::Unknown),
            };
            env.vars.insert(name, t);
        }
    }

    /// What the lambda in position `i` of a call receives.
    pub fn lambda_given(&self, call: Node<'a>, i: usize, env: &Env) -> Vec<Ty> {
        let Some(f) = field(call, "function") else { return Vec::new() };
        match self.infer(f, env) {
            Ty::ExtMethod { on, .. } if on.is_collection() => {
                vec![on.args.last().cloned().unwrap_or(Ty::Unknown)]
            }
            Ty::ExtMethod { on, targs, .. } => {
                // UseX<Options>(o => ...), Entity<Person>(b => ...)
                targs.into_iter().chain(on.args).take(1).collect()
            }
            Ty::Func(func) => {
                let Some(id) = self.pick(&func, call, env) else { return Vec::new() };
                let g = &self.ix.funcs[id];
                let skip = func.extension as usize;
                let Some(Some(ty)) = g.params.get(i + skip).map(|p| p.ty) else { return Vec::new() };
                let s = self.call_subst(&func, id, call, env);
                // Func<A, B>, Action<A>, Expression<Func<A, B>>
                let mut t = ty;
                if simple_name(&self.ix.files[g.file], t) == "Expression"
                    && let Some(inner) = type_args(t).first()
                {
                    t = *inner;
                }
                type_args(t)
                    .into_iter()
                    .map(|a| self.ty(g.file, Some(g.class), a, &s, &mut Vec::new()))
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    // ---- members -----------------------------------------------------------

    /// Every overload of `name` a type has, its own first, without the inherited
    /// ones it overrides.
    pub fn methods(&self, t: usize, name: &str) -> Vec<usize> {
        let signature = |m: usize| -> Vec<&str> {
            let f = &self.ix.funcs[m];
            f.params
                .iter()
                .map(|p| p.ty.map(|t| simple_name(&self.ix.files[f.file], t)).unwrap_or(""))
                .collect()
        };
        let mut out: Vec<usize> = Vec::new();
        for interfaces in [false, true] {
            for (c, _) in self.all_bases(t, &[]) {
                if (self.ix.types[c].shape == Shape::Interface) != interfaces {
                    continue;
                }
                for m in self.ix.types[c].methods.get(name).into_iter().flatten() {
                    if !out.iter().any(|o| signature(*o) == signature(*m)) {
                        out.push(*m);
                    }
                }
            }
            // a class's own methods implement its interfaces' ones
            if !out.is_empty() {
                break;
            }
        }
        out
    }

    pub fn find_member(&self, t: usize, args: &[Ty], name: &str) -> Option<(usize, usize, Subst)> {
        self.all_bases(t, args).into_iter().find_map(|(c, args)| {
            let m = self.ix.types[c].by_member.get(name)?;
            Some((c, *m, self.subst_of(c, &args)))
        })
    }

    fn member_ty(&self, c: usize, m: usize, s: &Subst) -> Ty {
        let m = &self.ix.types[c].members[m];
        let t = m
            .ty
            .map(|t| self.ty(m.file, Some(c), t, s, &mut Vec::new()))
            .unwrap_or(Ty::Unknown);
        let is_string = m.ty.is_some_and(|t| matches!(self.text(m.file, t), "string" | "string?"));
        if is_string && let Some(v) = m.value {
            let key = format!("m{c}:{}", m.name);
            let env = Env { file: m.file, class: Some(c), ..Default::default() };
            if let Ty::Str(s) = self.guarded(key, Ty::Unknown, || self.infer(v, &env)) {
                return Ty::Str(s);
            }
        }
        // Which collection an IMongoCollection member holds is in the constructor.
        if let Ty::Ext(e) = &t
            && e.name == "IMongoCollection"
        {
            let key = format!("s{c}:{}", m.name);
            let origins = self.stored.get(&(c, m.name.clone())).cloned().unwrap_or_default();
            let found = self.guarded(key, None, || {
                origins.into_iter().find_map(|(_, func, x)| {
                    match self.infer(x, &self.fn_env(func)) {
                        Ty::Ext(e) if e.table.is_some() => Some(Ty::Ext(e)),
                        _ => None,
                    }
                })
            });
            if let Some(Ty::Ext(f)) = found {
                return Ty::Ext(Ext { table: f.table, ..e.clone() });
            }
        }
        t
    }

    pub fn member(&self, on: &Ty, name: &str, targs: Vec<Ty>) -> Ty {
        match on {
            Ty::Named { t, args } => {
                if targs.is_empty()
                    && let Some((c, m, s)) = self.find_member(*t, args, name)
                {
                    return self.member_ty(c, m, &s);
                }
                let ids = self.methods(*t, name);
                if !ids.is_empty() {
                    return Ty::Func(Box::new(Func {
                        ids,
                        on: on.clone(),
                        targs,
                        exact: false,
                        extension: false,
                    }));
                }
                if let Some(f) = self.extension(on, name, &targs) {
                    return f;
                }
                // inherited from a framework class
                match self.ext_bases(*t, args).into_iter().next() {
                    Some(e) => Ty::ExtMethod { on: e, name: name.into(), targs },
                    None => Ty::Unknown,
                }
            }
            Ty::Cls { t, args } => {
                let info = &self.ix.types[*t];
                if info.shape == Shape::Enum {
                    return Ty::Named { t: *t, args: Vec::new() };
                }
                let ids = self.methods(*t, name);
                if !ids.is_empty() {
                    return Ty::Func(Box::new(Func {
                        ids,
                        on: on.clone(),
                        targs,
                        exact: true,
                        extension: false,
                    }));
                }
                if let Some((c, m, s)) = self.find_member(*t, args, name) {
                    return self.member_ty(c, m, &s);
                }
                let full = format!("{}.{name}", info.full);
                match self.ix.by_name.get(name).into_iter().flatten().find(|x| {
                    self.ix.types[**x].full == full
                }) {
                    Some(x) => Ty::Cls { t: *x, args: targs },
                    None => Ty::Unknown,
                }
            }
            Ty::Ext(e) => {
                if let Some(f) = self.extension(on, name, &targs) {
                    return f;
                }
                // `task.Result`, `response.Value`
                if matches!(name, "Result" | "Value") && e.args.len() == 1 {
                    return e.args[0].clone();
                }
                Ty::ExtMethod { on: e.clone(), name: name.into(), targs }
            }
            Ty::ExtMethod { on: e, name: m, .. } => {
                // a property after all: Database in db.Database.ExecuteSqlRaw
                let e = Ext::new(&format!("{}.{m}", e.name), Vec::new());
                Ty::ExtMethod { on: e, name: name.into(), targs }
            }
            Ty::Str(_) if name == "Format" => Ty::Unknown,
            _ => self.extension(on, name, &targs).unwrap_or(Ty::Unknown),
        }
    }

    fn extension(&self, on: &Ty, name: &str, targs: &[Ty]) -> Option<Ty> {
        let all = self.ix.extensions.get(name)?;
        let fits = |i: &usize| {
            let f = &self.ix.funcs[*i];
            let Some(ty) = f.params[0].ty else { return false };
            let this = self.ty(f.file, Some(f.class), ty, &Subst::new(), &mut Vec::new());
            match (&this, on) {
                (Ty::Param(_), _) => true,
                (Ty::Named { t: a, .. }, Ty::Named { t: b, .. }) => {
                    self.all_bases(*b, &[]).iter().any(|x| x.0 == *a)
                }
                (Ty::Ext(a), Ty::Ext(b)) => {
                    let kind = a.name == b.name || (a.is_collection() && b.is_collection());
                    let same = |x: &Ty, y: &Ty| match (x, y) {
                        (Ty::Named { t: p, .. }, Ty::Named { t: q, .. }) => {
                            self.all_bases(*q, &[]).iter().any(|b| b.0 == *p)
                        }
                        _ => true,
                    };
                    kind && a.args.iter().zip(&b.args).all(|(x, y)| same(x, y))
                }
                (Ty::Ext(a), Ty::Named { t, args }) => {
                    self.ext_bases(*t, args).iter().any(|e| e.name == a.name)
                }
                _ => false,
            }
        };
        let ids: Vec<usize> = all.iter().copied().filter(fits).collect();
        (!ids.is_empty()).then(|| {
            Ty::Func(Box::new(Func {
                ids,
                on: on.clone(),
                targs: targs.to_vec(),
                exact: true,
                extension: true,
            }))
        })
    }

    // ---- expressions -------------------------------------------------------

    pub fn infer(&self, n: Node<'a>, env: &Env) -> Ty {
        if self.depth.get() > 140 {
            return Ty::Unknown;
        }
        self.depth.set(self.depth.get() + 1);
        let t = self.infer_inner(n, env);
        self.depth.set(self.depth.get() - 1);
        t
    }

    fn infer_inner(&self, n: Node<'a>, env: &Env) -> Ty {
        let ty = |t: Node<'a>| self.ty(env.file, env.class, t, &Subst::new(), &mut Vec::new());
        let sub = |k: &str| field(n, k).map(|x| self.infer(x, env)).unwrap_or(Ty::Unknown);
        match n.kind() {
            "this" => env.class.map(|c| self.this(c)).unwrap_or(Ty::Unknown),
            "identifier" => self.name(n, self.text(env.file, n), Vec::new(), env),
            "generic_name" => {
                let targs = type_args(n).into_iter().map(ty).collect();
                self.name(n, simple_name(&self.ix.files[env.file], n), targs, env)
            }
            "qualified_name" => match ty(n) {
                Ty::Named { t, args } => Ty::Cls { t, args },
                t => t,
            },
            "member_access_expression" => {
                let (Some(e), Some(x)) = (field(n, "expression"), field(n, "name")) else {
                    return Ty::Unknown;
                };
                let name = simple_name(&self.ix.files[env.file], x);
                let targs: Vec<Ty> = type_args(x).into_iter().map(ty).collect();
                if e.kind() == "base" {
                    return self.base_member(name, targs, env);
                }
                let on = self.infer(e, env);
                // Namespace.Type, written out in full
                if matches!(&on, Ty::Ext(_) | Ty::ExtMethod { .. })
                    && let Some(parts) = dotted(n, self, env.file)
                    && !env.vars.contains_key(&parts[0])
                    && let Some(t) = self.find_type(env.file, env.class, &parts, targs.len())
                {
                    return Ty::Cls { t, args: targs };
                }
                self.member(&on, name, targs)
            }
            "conditional_access_expression" => {
                let on = sub("condition");
                let Some(b) = named(n).into_iter().next_back() else { return Ty::Unknown };
                self.binding(b, &on, env)
            }
            "invocation_expression" => self.infer_call(n, env),
            "object_creation_expression" => {
                let t = field(n, "type").map(ty).unwrap_or(Ty::Unknown);
                match t {
                    Ty::Ext(e) => Ty::Ext(e),
                    t => t,
                }
            }
            "cast_expression" => field(n, "type").map(ty).unwrap_or(Ty::Unknown),
            "as_expression" => field(n, "right").map(ty).unwrap_or(Ty::Unknown),
            "await_expression" | "parenthesized_expression" | "postfix_unary_expression"
            | "checked_expression" | "argument" => {
                n.named_child(0).map(|c| self.infer(c, env)).unwrap_or(Ty::Unknown)
            }
            "conditional_expression" => match sub("consequence") {
                Ty::Unknown => sub("alternative"),
                t => t,
            },
            "switch_expression" => named(n)
                .into_iter()
                .filter(|a| a.kind() == "switch_expression_arm")
                .filter_map(|a| named(a).into_iter().next_back())
                .map(|x| self.infer(x, env))
                .find(|t| *t != Ty::Unknown)
                .unwrap_or(Ty::Unknown),
            "assignment_expression" => sub("right"),
            "element_access_expression" => match sub("expression") {
                Ty::Ext(e) => e.args.last().cloned().unwrap_or(Ty::Unknown),
                _ => Ty::Unknown,
            },
            "array_creation_expression" => field(n, "type").map(ty).unwrap_or(Ty::Unknown),
            "implicit_array_creation_expression" | "collection_expression" => {
                let first = find(n, |x| {
                    x.id() != n.id()
                        && !matches!(x.kind(), "initializer_expression" | "collection_element")
                });
                let t = first.map(|x| self.infer(x, env)).unwrap_or(Ty::Unknown);
                Ty::Ext(Ext::new("Array", vec![t]))
            }
            "query_expression" => {
                let mut inner = env.clone();
                for c in named(n) {
                    self.bind(c, &mut inner);
                }
                let t = child(n, "select_clause")
                    .and_then(|s| s.named_child(0))
                    .map(|x| self.infer(x, &inner))
                    .unwrap_or(Ty::Unknown);
                Ty::Ext(Ext::new("IQueryable", vec![t]))
            }
            "binary_expression" => {
                let op = field(n, "operator").map(|o| self.text(env.file, o)).unwrap_or("");
                match op {
                    "??" => match sub("left") {
                        Ty::Unknown => sub("right"),
                        t => t,
                    },
                    "+" => match (sub("left"), sub("right")) {
                        (Ty::Str(a), Ty::Str(b)) => Ty::Str(a + &b),
                        (Ty::Str(a), _) => Ty::Str(a + &self.hole(field(n, "right"), env)),
                        (_, Ty::Str(b)) => Ty::Str(self.hole(field(n, "left"), env) + &b),
                        _ => Ty::Unknown,
                    },
                    _ => Ty::Unknown,
                }
            }
            "string_literal" | "verbatim_string_literal" | "raw_string_literal"
            | "interpolated_string_expression" => Ty::Str(self.literal(n, env)),
            _ => Ty::Unknown,
        }
    }

    fn hole(&self, n: Option<Node<'a>>, env: &Env) -> String {
        let t = n.map(|n| self.text(env.file, n)).unwrap_or("");
        format!("{{{}}}", crate::lang::one_line(t))
    }

    fn literal(&self, n: Node<'a>, env: &Env) -> String {
        match n.kind() {
            "verbatim_string_literal" => {
                self.text(env.file, n).trim_start_matches('@').trim_matches('"').to_string()
            }
            "raw_string_literal" => child(n, "raw_string_content")
                .map(|c| self.text(env.file, c).to_string())
                .unwrap_or_default(),
            _ => {
                let mut out = String::new();
                for c in named(n) {
                    match c.kind() {
                        "interpolation" => {
                            let x = named(c).into_iter().find(|x| x.kind() != "interpolation_brace");
                            if let Some(x) = x {
                                out.push_str(&self.string(x, env));
                            }
                        }
                        "interpolation_start" | "interpolation_quote" => {}
                        _ => out.push_str(self.text(env.file, c)),
                    }
                }
                out
            }
        }
    }

    /// Text of a string expression, with anything dynamic left as `{expr}`.
    pub fn string(&self, n: Node<'a>, env: &Env) -> String {
        if n.kind() == "integer_literal" {
            return self.text(env.file, n).to_string();
        }
        if let Ty::Str(s) = self.infer(n, env) {
            return s;
        }
        // nameof(X.Y)
        if n.kind() == "invocation_expression"
            && field(n, "function").is_some_and(|f| self.text(env.file, f) == "nameof")
        {
            let t = arguments(n).first().map(|a| self.text(env.file, *a)).unwrap_or("");
            return t.rsplit('.').next().unwrap_or("").to_string();
        }
        // config["Service:Url"], config.GetValue<string>("Service:Url")
        let reads = n.kind() == "element_access_expression"
            || (n.kind() == "invocation_expression" && self.text(env.file, n).contains("Get"));
        if reads && let Some(k) = find(n, |x| x.kind() == "string_literal_content") {
            return format!("{{{}}}", self.text(env.file, k));
        }
        self.hole(Some(n), env)
    }

    fn name(&self, n: Node<'a>, name: &str, targs: Vec<Ty>, env: &Env) -> Ty {
        if let Some(t) = env.vars.get(name) {
            return t.clone();
        }
        // a member of this class, or of one it is nested in
        let mut c = env.class;
        while let Some(t) = c {
            let on = self.this(t);
            let found = self.find_member(t, &[], name).is_some()
                || !self.methods(t, name).is_empty();
            if found {
                return self.member(&on, name, targs);
            }
            c = self.ix.types[t].outer;
        }
        let _ = n;
        if let Some(t) = self.find_type(env.file, env.class, &[name.to_string()], targs.len()) {
            return Ty::Cls { t, args: targs };
        }
        // an inherited framework member, or a framework type
        if let Some(c) = env.class
            && let Some(e) = self.ext_bases(c, &[]).into_iter().next()
            && n.parent().is_some_and(|p| p.kind() == "invocation_expression")
        {
            return Ty::ExtMethod { on: e, name: name.into(), targs };
        }
        Ty::Ext(Ext::new(name, targs))
    }

    fn base_member(&self, name: &str, targs: Vec<Ty>, env: &Env) -> Ty {
        let Some(c) = env.class else { return Ty::Unknown };
        for b in &self.base_tys[c] {
            let Ty::Named { t, args } = b else { continue };
            if self.ix.types[*t].shape == Shape::Interface {
                continue;
            }
            if let Ty::Func(mut f) = self.member(b, name, targs.clone()) {
                f.exact = true;
                return Ty::Func(f);
            }
            if let Some((c, m, s)) = self.find_member(*t, args, name) {
                return self.member_ty(c, m, &s);
            }
        }
        match self.ext_bases(c, &[]).into_iter().next() {
            Some(e) => Ty::ExtMethod { on: e, name: name.into(), targs },
            None => Ty::Unknown,
        }
    }

    /// The part of `a?.b.c()` after the question mark.
    fn binding(&self, n: Node<'a>, on: &Ty, env: &Env) -> Ty {
        let ty = |t: Node<'a>| self.ty(env.file, env.class, t, &Subst::new(), &mut Vec::new());
        match n.kind() {
            "member_binding_expression" => {
                let Some(x) = field(n, "name") else { return Ty::Unknown };
                let targs = type_args(x).into_iter().map(ty).collect();
                self.member(on, simple_name(&self.ix.files[env.file], x), targs)
            }
            "member_access_expression" => {
                let (Some(e), Some(x)) = (field(n, "expression"), field(n, "name")) else {
                    return Ty::Unknown;
                };
                let inner = self.binding(e, on, env);
                let targs = type_args(x).into_iter().map(ty).collect();
                self.member(&inner, simple_name(&self.ix.files[env.file], x), targs)
            }
            "invocation_expression" => match field(n, "function") {
                Some(f) => {
                    let ft = self.binding(f, on, env);
                    self.result(&ft, n, env)
                }
                None => Ty::Unknown,
            },
            _ => Ty::Unknown,
        }
    }

    // ---- calls -------------------------------------------------------------

    fn infer_call(&self, n: Node<'a>, env: &Env) -> Ty {
        let Some(f) = field(n, "function") else { return Ty::Unknown };
        let ft = self.infer(f, env);
        self.result(&ft, n, env)
    }

    /// What calling `ft` gives back.
    fn result(&self, ft: &Ty, n: Node<'a>, env: &Env) -> Ty {
        match ft {
            Ty::Func(func) => {
                let Some(id) = self.pick(func, n, env) else { return Ty::Unknown };
                let f = &self.ix.funcs[id];
                let Some(r) = f.ret else { return Ty::Unknown };
                let s = self.call_subst(func, id, n, env);
                let t = self.ty(f.file, Some(f.class), r, &s, &mut Vec::new());
                self.apply(&t, &s)
            }
            Ty::ExtMethod { on, name, targs } => self.ext_result(on, name, targs, n, env),
            _ => Ty::Unknown,
        }
    }

    /// Type parameters in force inside the chosen method.
    fn call_subst(&self, func: &Func, id: usize, call: Node<'a>, env: &Env) -> Subst {
        let f = &self.ix.funcs[id];
        let mut s = match &func.on {
            Ty::Named { t, args } | Ty::Cls { t, args } => self
                .all_bases(*t, args)
                .into_iter()
                .find(|(c, _)| *c == f.class)
                .map(|(c, a)| self.subst_of(c, &a))
                .unwrap_or_default(),
            _ => Subst::new(),
        };
        if !func.targs.is_empty() {
            s.extend(f.type_params.iter().cloned().zip(func.targs.iter().cloned()));
        } else if !f.type_params.is_empty() {
            // infer from arguments of exactly that type
            let skip = func.extension as usize;
            if func.extension
                && let Some(ty) = f.params[0].ty
            {
                self.unify(f, ty, &func.on, &mut s);
            }
            for (p, a) in f.params.iter().skip(skip).zip(arguments(call)) {
                if let (Some(ty), Some(v)) = (p.ty, value_of(a))
                    && v.kind() != "lambda_expression"
                {
                    let t = self.infer(v, env);
                    self.unify(f, ty, &t, &mut s);
                }
            }
        }
        s
    }

    fn unify(&self, f: &FnInfo<'a>, ty: Node<'a>, given: &Ty, s: &mut Subst) {
        let text = self.text(f.file, ty);
        if f.type_params.iter().any(|p| p == text) {
            if *given != Ty::Unknown {
                s.entry(text.to_string()).or_insert_with(|| given.clone());
            }
            return;
        }
        let want = type_args(ty);
        if want.is_empty() {
            return;
        }
        let name = simple_name(&self.ix.files[f.file], ty);
        let have: Vec<Ty> = match given {
            Ty::Ext(e) => e.args.clone(),
            Ty::Named { t, args } => self
                .all_bases(*t, args)
                .into_iter()
                .find(|(c, _)| self.ix.types[*c].name == name)
                .map(|x| x.1)
                .or_else(|| {
                    self.ext_bases(*t, args).into_iter().find(|e| e.name == name).map(|e| e.args)
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        for (w, h) in want.into_iter().zip(have) {
            self.unify(f, w, &h, s);
        }
    }

    /// Which overload a call means.
    pub fn pick(&self, func: &Func, call: Node<'a>, env: &Env) -> Option<usize> {
        if func.ids.len() == 1 {
            return func.ids.first().copied();
        }
        let args = arguments(call);
        let tys: Vec<(Option<&str>, Option<Node<'a>>, Ty)> = args
            .iter()
            .map(|a| {
                let v = value_of(*a);
                let t = match v {
                    Some(v) if v.kind() != "lambda_expression" => self.infer(v, env),
                    _ => Ty::Unknown,
                };
                (field(*a, "name").map(|n| self.text(env.file, n)), v, t)
            })
            .collect();
        let skip = func.extension as usize;
        let score = |id: usize| -> i64 {
            let f = &self.ix.funcs[id];
            let p = &f.params[skip.min(f.params.len())..];
            let required = p.iter().filter(|p| p.default.is_none() && !p.rest).count();
            let rest = p.last().is_some_and(|p| p.rest);
            let mut s = 0i64;
            if tys.len() < required || (tys.len() > p.len() && !rest) {
                s -= 100;
            }
            s -= (p.len() as i64 - tys.len() as i64).abs();
            for (i, (name, v, t)) in tys.iter().enumerate() {
                let p = match name {
                    Some(n) => p.iter().find(|p| p.name == *n),
                    None => p.get(i),
                };
                let Some(pt) = p.and_then(|p| p.ty) else { continue };
                let text = self.text(f.file, pt);
                let is_fn = ["Func<", "Action", "Expression<", "Predicate<"]
                    .iter()
                    .any(|k| text.starts_with(k));
                let lambda = v.is_some_and(|v| v.kind() == "lambda_expression");
                if lambda != is_fn && (lambda || is_fn) {
                    s -= 10;
                }
                match (t, self.ty(f.file, Some(f.class), pt, &Subst::new(), &mut Vec::new())) {
                    (Ty::Named { t: a, .. }, Ty::Named { t: b, .. }) => {
                        s += if *a == b {
                            4
                        } else if self.all_bases(*a, &[]).iter().any(|x| x.0 == b) {
                            2
                        } else {
                            -8
                        };
                    }
                    (Ty::Named { .. }, Ty::Ext(_)) if !text.starts_with("object") => s -= 2,
                    (Ty::Ext(a), Ty::Ext(b)) if a.name == b.name => s += 3,
                    (Ty::Str(_), _) => s += if text.starts_with("string") { 3 } else { -4 },
                    _ => {}
                }
            }
            s
        };
        func.ids.iter().copied().max_by_key(|i| (score(*i), std::cmp::Reverse(*i)))
    }

    /// The repo methods a call may run, and whether that is certain.
    pub fn targets(&self, func: &Func, call: Node<'a>, env: &Env) -> (Vec<usize>, bool) {
        let Some(id) = self.pick(func, call, env) else { return (Vec::new(), false) };
        if func.exact || self.ix.funcs[id].is_static {
            return (vec![id], true);
        }
        match &func.on {
            Ty::Named { t, args } => self.dispatch(*t, args, id),
            _ => (vec![id], true),
        }
    }

    pub fn dispatch(&self, t: usize, args: &[Ty], id: usize) -> (Vec<usize>, bool) {
        let f = &self.ix.funcs[id];
        let is_interface = self.ix.types[t].shape == Shape::Interface;
        let mut types: Vec<usize> = self.subs[t]
            .iter()
            .copied()
            .filter(|s| self.ix.types[*s].shape == Shape::Class)
            .collect();
        if is_interface {
            // What dependency injection hands out, if the code says.
            if let Some(r) = self.registered.get(&t) {
                let known: Vec<usize> = r.iter().copied().filter(|x| types.contains(x)).collect();
                if !known.is_empty() {
                    types = known;
                }
            }
            // IRepo<Order> is not served by a class that is an IRepo<Customer>
            types.retain(|s| {
                self.all_bases(*s, &[]).iter().filter(|b| b.0 == t).any(|(_, have)| {
                    have.iter().zip(args).all(|(h, w)| match (h, w) {
                        (Ty::Named { t: a, .. }, Ty::Named { t: b, .. }) => a == b,
                        _ => true,
                    })
                })
            });
        }
        let same = |g: &FnInfo| g.params.len() == f.params.len() && g.role == f.role;
        let best = |s: usize| -> Option<usize> {
            self.all_bases(s, &[]).into_iter().find_map(|(c, _)| {
                if self.ix.types[c].shape == Shape::Interface {
                    return None;
                }
                let all = self.ix.types[c].methods.get(&f.name).cloned().unwrap_or_default();
                let own: Vec<usize> = all
                    .into_iter()
                    .chain(self.getter(c, &f.name))
                    .filter(|m| same(&self.ix.funcs[*m]) && self.ix.funcs[*m].has_body)
                    .collect();
                // several overloads of that length: match the parameter types
                let texts = |g: usize| -> Vec<&str> {
                    let g = &self.ix.funcs[g];
                    g.params
                        .iter()
                        .map(|p| p.ty.map(|t| simple_name(&self.ix.files[g.file], t)).unwrap_or(""))
                        .collect()
                };
                own.iter().copied().find(|m| texts(*m) == texts(id)).or(own.first().copied())
            })
        };
        let mut out: Vec<usize> = Vec::new();
        if !is_interface && f.has_body {
            out.push(id);
        }
        for s in types {
            if let Some(m) = best(s)
                && !out.contains(&m)
            {
                out.push(m);
            }
        }
        // an interface's own default implementation
        if out.is_empty() && f.has_body {
            out.push(id);
        }
        if out.len() > 8 {
            out.clear();
        }
        let certain = out.len() == 1;
        (out, certain)
    }

    pub fn getter(&self, t: usize, name: &str) -> Option<usize> {
        let m = self.ix.types[t].by_member.get(name)?;
        self.ix.types[t].members[*m].getter
    }

    fn ext_result(&self, on: &Ext, name: &str, targs: &[Ty], n: Node<'a>, env: &Env) -> Ty {
        let args = arguments(n);
        let item = || on.args.last().cloned().unwrap_or(Ty::Unknown);
        let base = name.strip_suffix("Async").unwrap_or(name);
        if name == "ConfigureAwait" || name == "AsTask" {
            return Ty::Ext(on.clone());
        }
        match base {
            "GetCollection" => {
                let mut e = Ext::new("IMongoCollection", targs.to_vec());
                let given = args.first().and_then(|a| value_of(*a)).map(|v| self.string(v, env));
                // a name read from configuration says less than the type does
                e.table = given.filter(|s| !s.starts_with('{'));
                return Ty::Ext(e);
            }
            "GetDatabase" => return Ty::Ext(Ext::new("IMongoDatabase", Vec::new())),
            "CreateClient" if on.name == "IHttpClientFactory" => {
                return Ty::Ext(Ext::new("HttpClient", Vec::new()));
            }
            "Set" if targs.len() == 1 => return Ty::Ext(Ext::new("DbSet", targs.to_vec())),
            _ => {}
        }
        if base.starts_with("Query") && targs.len() == 1 {
            let one = base.contains("First") || base.contains("Single");
            return if one {
                targs[0].clone()
            } else {
                Ty::Ext(Ext::new("IEnumerable", targs.to_vec()))
            };
        }
        if on.is_collection() {
            let one = ["First", "Single", "Last", "ElementAt", "FirstOrDefault", "SingleOrDefault"];
            if one.iter().any(|k| base.starts_with(k)) || (base == "Find" && on.name == "DbSet") {
                return item();
            }
            if base == "Select" || base == "SelectMany" {
                let body = args.first().and_then(|a| value_of(*a)).and_then(|l| {
                    let mut inner = env.clone();
                    self.lambda_params(l, &[item()], &mut inner);
                    Some(self.infer(field(l, "body")?, &inner))
                });
                let t = body.unwrap_or(Ty::Unknown);
                let t = if base == "SelectMany" { elem(&t) } else { t };
                return Ty::Ext(Ext::new("IEnumerable", vec![t]));
            }
            if matches!(base, "OfType" | "Cast") {
                return Ty::Ext(Ext::new("IEnumerable", targs.to_vec()));
            }
            let same = [
                "Where", "OrderBy", "OrderByDescending", "ThenBy", "ThenByDescending", "Include",
                "ThenInclude", "AsNoTracking", "AsTracking", "Take", "Skip", "Distinct", "ToList",
                "ToArray", "ToHashSet", "AsEnumerable", "AsQueryable", "Concat", "Union", "Reverse",
                "AsSplitQuery", "IgnoreQueryFilters", "Sort", "Limit", "Find", "AsReadOnly",
                "Append", "Prepend", "Except", "Intersect", "DistinctBy", "TagWith", "FromSql",
                "FromSqlRaw", "FromSqlInterpolated", "AsAsyncEnumerable",
            ];
            if same.contains(&base) {
                let name = if on.name == "DbSet" { "IQueryable" } else { &on.name };
                return Ty::Ext(Ext { name: name.into(), ..on.clone() });
            }
            return Ty::Unknown;
        }
        // Map<Order>(x), GetRequiredService<IFoo>(), ReadFromJsonAsync<Item>()
        if targs.len() == 1 {
            return targs[0].clone();
        }
        // mediator.Send(message) gives what the handler returns
        if let Some(Ty::Named { t, .. }) =
            args.first().and_then(|a| value_of(*a)).map(|v| self.infer(v, env))
            && let Some(h) = self.handler_methods(t).first()
        {
            let f = &self.ix.funcs[*h];
            if let Some(r) = f.ret {
                return self.ty(f.file, Some(f.class), r, &Subst::new(), &mut Vec::new());
            }
        }
        Ty::Unknown
    }

    /// The methods that handle a MediatR-style message.
    pub fn handler_methods(&self, message: usize) -> Vec<usize> {
        let mut out = Vec::new();
        for h in self.handlers.get(&message).into_iter().flatten() {
            for name in ["Handle", "HandleAsync", "Execute", "ExecuteAsync", "Consume"] {
                for m in self.methods(*h, name) {
                    let f = &self.ix.funcs[m];
                    let takes = f.params.first().and_then(|p| p.ty).is_some_and(|t| {
                        match self.ty(f.file, Some(f.class), t, &Subst::new(), &mut Vec::new()) {
                            Ty::Named { t, .. } => t == message,
                            Ty::Param(_) => true,
                            _ => false,
                        }
                    });
                    if takes && f.has_body && !out.contains(&m) {
                        out.push(m);
                    }
                }
            }
        }
        out
    }
}

pub fn elem(t: &Ty) -> Ty {
    match t {
        Ty::Ext(e) => e.args.last().cloned().unwrap_or(Ty::Unknown),
        _ => Ty::Unknown,
    }
}

/// `A.B.C` as parts, if it is nothing but names.
fn dotted(n: Node, t: &Infer, file: usize) -> Option<Vec<String>> {
    match n.kind() {
        "identifier" => Some(vec![t.text(file, n).to_string()]),
        "generic_name" => Some(vec![simple_name(&t.ix.files[file], n).to_string()]),
        "member_access_expression" => {
            let mut v = dotted(n.child_by_field_name("expression")?, t, file)?;
            let x = n.child_by_field_name("name")?;
            v.push(simple_name(&t.ix.files[file], x).to_string());
            Some(v)
        }
        _ => None,
    }
}

pub fn find<'a>(n: Node<'a>, pred: impl Fn(Node<'a>) -> bool + Copy) -> Option<Node<'a>> {
    if pred(n) {
        return Some(n);
    }
    named(n).into_iter().find_map(|c| find(c, pred))
}
