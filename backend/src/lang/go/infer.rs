//! Works out the type of an expression. Go declares most of them, so this is
//! mainly a matter of following names.

use super::index::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Unknown,
    /// A value of a repo type, or a pointer to one.
    Named(usize),
    /// A repo type itself, as in a conversion.
    Type(usize),
    /// Repo functions a call may reach. `spec` is the interface method they
    /// implement, which has the declared result types.
    Func { ids: Vec<usize>, certain: bool, spec: Option<(usize, usize)> },
    Pkg(PkgRef),
    /// Something from outside the repo: the package and how it was reached,
    /// e.g. `gorm.io/gorm` and `DB.Where().First`.
    Ext(Ext),
    Str(String),
    List(Box<Ty>),
    Tuple(Vec<Ty>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ext {
    pub pkg: String,
    pub path: String,
    /// Database table or collection this value is bound to.
    pub table: Option<String>,
    /// Repo struct a gorm query is about.
    pub model: Option<usize>,
}

impl Ext {
    pub fn new(pkg: &str, path: &str) -> Self {
        Ext { pkg: pkg.into(), path: path.into(), table: None, model: None }
    }
    pub fn last(&self) -> &str {
        self.path.rsplit('.').next().unwrap_or("")
    }
    /// What the last part is called on: `b()` in `a.b().c`.
    pub fn owner(&self) -> &str {
        match self.path.rsplit_once('.') {
            Some((rest, _)) => rest.rsplit('.').next().unwrap_or(""),
            None => "",
        }
    }
    pub fn is_gorm(&self) -> bool {
        matches!(self.pkg.as_str(), "gorm.io/gorm" | "github.com/jinzhu/gorm")
    }
    pub fn is_mongo(&self) -> bool {
        self.pkg.starts_with("go.mongodb.org/mongo-driver")
    }
    pub fn is_sql(&self) -> bool {
        self.pkg == "database/sql"
            || self.pkg.starts_with("github.com/jmoiron/sqlx")
            || self.pkg.starts_with("github.com/jackc/pgx")
            || self.pkg.starts_with("github.com/lib/pq")
    }
}

impl Ty {
    pub fn elem(self) -> Ty {
        match self {
            Ty::List(t) => *t,
            _ => Ty::Unknown,
        }
    }
    pub fn first(self) -> Ty {
        match self {
            Ty::Tuple(v) => v.into_iter().next().unwrap_or(Ty::Unknown),
            t => t,
        }
    }
    pub fn known(&self) -> bool {
        !matches!(self, Ty::Unknown)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Env {
    pub file: usize,
    pub func: Option<usize>,
    pub vars: HashMap<String, Ty>,
}

/// Where a struct field or a parameter gets its value: file, function, expression.
type Origin<'a> = (usize, Option<usize>, Node<'a>);

pub struct Infer<'a> {
    pub ix: Index<'a>,
    envs: RefCell<HashMap<usize, Env>>,
    vars: RefCell<HashMap<(usize, String), Ty>>,
    busy: RefCell<HashSet<String>>,
    depth: Cell<usize>,
    /// Interface method declarations, so `Ty` can refer to one.
    specs: RefCell<Vec<Node<'a>>>,
    /// What is stored into each struct field, anywhere in the repo.
    pub stored: HashMap<(usize, String), Vec<Origin<'a>>>,
    /// Every call to each repo function.
    pub calls: HashMap<usize, Vec<Origin<'a>>>,
    table_cache: RefCell<HashMap<usize, String>>,
    concrete_cache: RefCell<HashMap<(usize, usize), Option<Vec<usize>>>>,
}

pub fn args<'a>(call: Node<'a>) -> Vec<Node<'a>> {
    field(call, "arguments").map(named).unwrap_or_default()
}

/// Looks through `&x`, `*x`, `(x)`.
pub fn bare<'a>(n: Node<'a>) -> Node<'a> {
    match n.kind() {
        "unary_expression" => field(n, "operand").map(bare).unwrap_or(n),
        "parenthesized_expression" | "literal_element" => n.named_child(0).map(bare).unwrap_or(n),
        _ => n,
    }
}

impl<'a> Infer<'a> {
    pub fn new(ix: Index<'a>) -> Self {
        let mut t = Infer {
            ix,
            envs: Default::default(),
            vars: Default::default(),
            busy: Default::default(),
            depth: Cell::new(0),
            specs: Default::default(),
            stored: HashMap::new(),
            calls: HashMap::new(),
            table_cache: Default::default(),
            concrete_cache: Default::default(),
        };
        let (mut stored, mut calls) = (HashMap::new(), HashMap::new());
        for i in 0..t.ix.funcs.len() {
            // a literal is part of the function it is written in
            if t.ix.funcs[i].parent.is_none()
                && let Some(b) = field(t.ix.funcs[i].node, "body")
            {
                let env = t.fn_env(i);
                t.survey(b, &env, &mut stored, &mut calls);
            }
        }
        for (f, file) in t.ix.files.iter().enumerate() {
            let env = Env { file: f, ..Default::default() };
            for d in named(file.tree.root_node()) {
                if d.kind() == "var_declaration" {
                    t.survey(d, &env, &mut stored, &mut calls);
                }
            }
        }
        // Inference so far could not see these, so forget what it concluded.
        t.envs.borrow_mut().clear();
        t.vars.borrow_mut().clear();
        t.concrete_cache.borrow_mut().clear();
        t.stored = stored;
        t.calls = calls;
        t
    }

    fn survey(
        &self,
        n: Node<'a>,
        env: &Env,
        stored: &mut HashMap<(usize, String), Vec<Origin<'a>>>,
        calls: &mut HashMap<usize, Vec<Origin<'a>>>,
    ) {
        match n.kind() {
            "composite_literal" => {
                if let Ty::Named(t) = self.infer(n, env) {
                    for (i, e) in field(n, "body").map(named).unwrap_or_default().iter().enumerate()
                    {
                        let (key, value) = if e.kind() == "keyed_element" {
                            let (Some(k), Some(v)) = (field(*e, "key"), field(*e, "value")) else {
                                continue;
                            };
                            (self.text(env.file, k).to_string(), v)
                        } else if let Some((name, _)) = self.ix.types[t].fields.get(i) {
                            (name.clone(), *e)
                        } else {
                            continue;
                        };
                        stored.entry((t, key)).or_default().push((env.file, env.func, bare(value)));
                    }
                }
            }
            "assignment_statement" => {
                let l = field(n, "left").map(named).unwrap_or_default();
                let r = field(n, "right").map(named).unwrap_or_default();
                for (l, r) in l.into_iter().zip(r) {
                    if l.kind() == "selector_expression"
                        && let (Some(o), Some(f)) = (field(l, "operand"), field(l, "field"))
                        && let Ty::Named(t) = self.infer(o, env)
                    {
                        let key = (t, self.text(env.file, f).to_string());
                        stored.entry(key).or_default().push((env.file, env.func, bare(r)));
                    }
                }
            }
            "call_expression" => {
                if let Some(f) = field(n, "function")
                    && let Ty::Func { ids, .. } = self.infer(f, env)
                {
                    for i in ids {
                        calls.entry(i).or_default().push((env.file, env.func, n));
                    }
                }
            }
            _ => {}
        }
        for c in named(n) {
            self.survey(c, env, stored, calls);
        }
    }

    pub fn text(&self, file: usize, n: Node) -> &'a str {
        n.utf8_text(self.ix.files[file].src.as_bytes()).unwrap_or("")
    }

    fn guarded<T>(&self, key: String, fallback: T, f: impl FnOnce() -> T) -> T {
        if self.depth.get() > 120 || !self.busy.borrow_mut().insert(key.clone()) {
            return fallback;
        }
        self.depth.set(self.depth.get() + 1);
        let r = f();
        self.depth.set(self.depth.get() - 1);
        self.busy.borrow_mut().remove(&key);
        r
    }

    // ---- types -------------------------------------------------------------

    /// The type a type expression stands for. Collects the repo types in it.
    pub fn ty(&self, file: usize, n: Node<'a>, models: &mut Vec<usize>) -> Ty {
        match n.kind() {
            "type_identifier" | "identifier" => match self.ix.type_of(file, n) {
                Some(t) => {
                    push(models, t);
                    self.resolve(t, models)
                }
                None => Ty::Unknown,
            },
            "qualified_type" => {
                if let Some(t) = self.ix.type_of(file, n) {
                    push(models, t);
                    return self.resolve(t, models);
                }
                let pkg = field(n, "package").map(|p| self.text(file, p)).unwrap_or("");
                let name = field(n, "name").map(|p| self.text(file, p)).unwrap_or("");
                match self.ix.imports[file].get(pkg) {
                    Some(PkgRef::Ext(p)) => Ty::Ext(Ext::new(p, name)),
                    _ => Ty::Unknown,
                }
            }
            "pointer_type" | "parenthesized_type" => {
                n.named_child(0).map(|c| self.ty(file, c, models)).unwrap_or(Ty::Unknown)
            }
            "slice_type" | "array_type" => field(n, "element")
                .map(|c| Ty::List(Box::new(self.ty(file, c, models))))
                .unwrap_or(Ty::Unknown),
            "channel_type" => field(n, "value")
                .map(|c| Ty::List(Box::new(self.ty(file, c, models))))
                .unwrap_or(Ty::Unknown),
            "map_type" => {
                if let Some(k) = field(n, "key") {
                    self.ty(file, k, models);
                }
                field(n, "value")
                    .map(|c| Ty::List(Box::new(self.ty(file, c, models))))
                    .unwrap_or(Ty::Unknown)
            }
            "generic_type" => {
                for a in field(n, "type_arguments").map(named).unwrap_or_default() {
                    let a = if a.kind() == "type_elem" { a.named_child(0).unwrap_or(a) } else { a };
                    self.ty(file, a, models);
                }
                field(n, "type").map(|t| self.ty(file, t, models)).unwrap_or(Ty::Unknown)
            }
            _ => Ty::Unknown,
        }
    }

    /// Sees through `type Users []User` and `type A = pkg.B`.
    fn resolve(&self, t: usize, models: &mut Vec<usize>) -> Ty {
        let info = &self.ix.types[t];
        let alias = info.node.kind() == "type_alias";
        let list = matches!(info.body.kind(), "slice_type" | "array_type" | "map_type");
        if info.shape == Shape::Other && (alias || list) && info.methods.is_empty() {
            return self.guarded(format!("t{t}"), Ty::Named(t), || {
                match self.ty(info.file, info.body, models) {
                    Ty::Unknown => Ty::Named(t),
                    r => r,
                }
            });
        }
        Ty::Named(t)
    }

    pub fn result(&self, func: usize) -> Ty {
        let f = &self.ix.funcs[func];
        self.results(f.file, f.node)
    }

    fn results(&self, file: usize, n: Node<'a>) -> Ty {
        let mut r: Vec<Ty> =
            results(n).into_iter().map(|t| self.ty(file, t, &mut Vec::new())).collect();
        match r.len() {
            0 => Ty::Unknown,
            1 => r.remove(0),
            _ => Ty::Tuple(r),
        }
    }

    // ---- environments ------------------------------------------------------

    pub fn param_env(&self, func: usize) -> Env {
        let f = &self.ix.funcs[func];
        let mut env = match f.parent {
            Some(p) => self.fn_env(p),
            None => Env::default(),
        };
        env.file = f.file;
        env.func = Some(func);
        if let Some((name, t)) = &f.recv {
            env.vars.insert(name.clone(), Ty::Named(*t));
        }
        self.bind_params(f.file, &f.params, &mut env);
        env
    }

    pub fn bind_params(&self, file: usize, params: &[(String, Node<'a>)], env: &mut Env) {
        for (name, ty) in params {
            let t = self.ty(file, *ty, &mut Vec::new());
            let variadic =
                ty.parent().is_some_and(|p| p.kind() == "variadic_parameter_declaration");
            let t = if variadic { Ty::List(Box::new(t)) } else { t };
            env.vars.insert(name.clone(), t);
        }
    }

    /// Variables of a whole function, literals inside it included.
    pub fn fn_env(&self, func: usize) -> Env {
        if let Some(e) = self.envs.borrow().get(&func) {
            return e.clone();
        }
        let file = self.ix.funcs[func].file;
        let fallback = Env { file, func: Some(func), ..Default::default() };
        let env = self.guarded(format!("e{func}"), fallback, || {
            let mut env = self.param_env(func);
            if let Some(b) = field(self.ix.funcs[func].node, "body") {
                self.bind_all(b, &mut env);
            }
            env
        });
        self.envs.borrow_mut().insert(func, env.clone());
        env
    }

    fn bind_all(&self, n: Node<'a>, env: &mut Env) {
        if n.kind() == "func_literal" {
            let p = params(field(n, "parameters"), &self.ix.files[env.file]);
            let mut inner = env.clone();
            self.bind_params(env.file, &p, &mut inner);
            if let Some(b) = field(n, "body") {
                self.bind_all(b, &mut inner);
            }
            // keep what it declares, without letting its parameters shadow ours
            for (k, v) in inner.vars {
                env.vars.entry(k).or_insert(v);
            }
            return;
        }
        self.bind(n, env);
        for c in named(n) {
            self.bind_all(c, env);
        }
    }

    /// If `n` introduces variables, add them to `env`.
    pub fn bind(&self, n: Node<'a>, env: &mut Env) {
        match n.kind() {
            "short_var_declaration" | "assignment_statement" => {
                let l = field(n, "left").map(named).unwrap_or_default();
                let r = field(n, "right").map(named).unwrap_or_default();
                let op = field(n, "operator").map(|o| self.text(env.file, o)).unwrap_or(":=");
                if op == "+=" {
                    if let (Some(l), Some(r)) = (l.first(), r.first())
                        && let Some(Ty::Str(a)) = env.vars.get(self.text(env.file, *l)).cloned()
                        && let Ty::Str(b) = self.infer(*r, env)
                    {
                        let name = self.text(env.file, *l).to_string();
                        env.vars.insert(name, Ty::Str(format!("{a} {b}")));
                    }
                    return;
                }
                self.bind_list(&l, &r, None, env);
            }
            "var_spec" | "const_spec" => {
                let l = field_all(n, "name");
                let r = field(n, "value").map(named).unwrap_or_default();
                self.bind_list(&l, &r, field(n, "type"), env);
            }
            "range_clause" => {
                let l = field(n, "left").map(named).unwrap_or_default();
                let Some(r) = field(n, "right") else { return };
                // for i, v := range xs; a channel gives only v
                let e = self.infer(r, env).elem();
                if let Some(v) = l.get(1) {
                    self.assign(*v, e, env);
                }
            }
            "type_switch_statement" => {
                if let Some(a) = field(n, "alias").and_then(|a| a.named_child(0)) {
                    let first = named(n)
                        .into_iter()
                        .filter(|c| c.kind() == "type_case")
                        .find_map(|c| field(c, "type"));
                    if let Some(t) = first {
                        let t = self.ty(env.file, t, &mut Vec::new());
                        self.assign(a, t, env);
                    }
                }
            }
            _ => {}
        }
    }

    fn bind_list(&self, l: &[Node<'a>], r: &[Node<'a>], ty: Option<Node<'a>>, env: &mut Env) {
        if let Some(t) = ty {
            let t = self.ty(env.file, t, &mut Vec::new());
            for x in l {
                self.assign(*x, t.clone(), env);
            }
            if t.known() {
                return;
            }
        }
        if r.len() == 1 && l.len() > 1 {
            match self.infer(r[0], env) {
                Ty::Tuple(v) => {
                    for (x, t) in l.iter().zip(v) {
                        self.assign(*x, t, env);
                    }
                }
                t => self.assign(l[0], t, env),
            }
            return;
        }
        for (x, v) in l.iter().zip(r) {
            let t = self.infer(*v, env).first();
            self.assign(*x, t, env);
        }
    }

    fn assign(&self, l: Node<'a>, t: Ty, env: &mut Env) {
        if l.kind() != "identifier" {
            return;
        }
        let name = self.text(env.file, l);
        if name != "_" && (t.known() || !env.vars.contains_key(name)) {
            env.vars.insert(name.to_string(), t);
        }
    }

    // ---- names -------------------------------------------------------------

    fn pkg_member(&self, pkg: usize, name: &str) -> Ty {
        let p = &self.ix.pkgs[pkg];
        if let Some(f) = p.funcs.get(name) {
            return Ty::Func { ids: vec![*f], certain: true, spec: None };
        }
        if let Some(t) = p.types.get(name) {
            return Ty::Type(*t);
        }
        let Some(v) = p.vars.get(name).copied() else { return Ty::Unknown };
        let key = (pkg, name.to_string());
        if let Some(t) = self.vars.borrow().get(&key) {
            return t.clone();
        }
        let t = self.guarded(format!("v{pkg}:{name}"), Ty::Unknown, || {
            let env = Env { file: v.file, ..Default::default() };
            let value = v.value.map(|x| self.infer(x, &env).first()).unwrap_or(Ty::Unknown);
            match v.ty.map(|t| self.ty(v.file, t, &mut Vec::new())) {
                Some(t) if t.known() && !matches!(value, Ty::Str(_)) => t,
                _ => value,
            }
        });
        self.vars.borrow_mut().insert(key, t.clone());
        t
    }

    /// The functions calling method `name` on a `t` may reach.
    pub fn method(&self, t: usize, name: &str) -> Option<Ty> {
        if let Some(m) = self.ix.find_method(t, name) {
            return Some(Ty::Func { ids: vec![m], certain: true, spec: None });
        }
        let (owner, decl) = self.ix.find_spec(t, name, 0)?;
        // Dispatch on the interface itself, or the one embedded in a struct.
        let through = if self.ix.types[t].shape == Shape::Interface { t } else { owner };
        let mut ids: Vec<usize> = Vec::new();
        for i in &self.ix.types[through].impls {
            if let Some(m) = self.ix.find_method(*i, name)
                && !ids.contains(&m)
            {
                ids.push(m);
            }
        }
        let mut specs = self.specs.borrow_mut();
        specs.push(decl);
        let spec = Some((self.ix.types[owner].file, specs.len() - 1));
        // Something as common as Close() says nothing about which one is meant.
        if ids.len() > 8 {
            ids.clear();
        }
        Some(Ty::Func { certain: ids.len() == 1, ids, spec })
    }

    pub fn member(&self, obj: &Ty, name: &str) -> Ty {
        match obj {
            Ty::Pkg(PkgRef::Repo(p)) => self.pkg_member(*p, name),
            Ty::Pkg(PkgRef::Ext(p)) => Ty::Ext(Ext::new(p, name)),
            Ty::Named(t) => {
                if let Some((file, ty)) = self.ix.find_field(*t, name, 0) {
                    let ty = self.ty(file, ty, &mut Vec::new());
                    // which collection a *mongo.Collection field holds
                    if let Ty::Ext(e) = &ty
                        && e.is_mongo()
                        && let Some(v) = self.stored_value(*t, name)
                    {
                        return v;
                    }
                    return ty;
                }
                if let Some(m) = self.method(*t, name) {
                    return m;
                }
                // promoted from an embedded library type, such as *gorm.DB
                let info = &self.ix.types[*t];
                for e in &info.embeds {
                    if let Ty::Ext(x) = self.ty(info.file, *e, &mut Vec::new()) {
                        return Ty::Ext(Ext { path: format!("{}.{name}", x.path), ..x });
                    }
                }
                Ty::Unknown
            }
            Ty::Ext(e) if e.path.len() < 200 => {
                Ty::Ext(Ext { path: format!("{}.{name}", e.path), ..e.clone() })
            }
            _ => Ty::Unknown,
        }
    }

    /// Keeps only the methods of types that can really be in `o`.
    fn narrow(
        &self,
        o: Node<'a>,
        name: &str,
        env: &Env,
        ids: Vec<usize>,
        spec: Option<(usize, usize)>,
    ) -> Ty {
        let Some(types) = self.concrete(o, env, 0) else {
            return Ty::Func { ids, certain: false, spec };
        };
        let mut kept: Vec<usize> = Vec::new();
        for t in types {
            match self.ix.find_method(t, name) {
                Some(m) if !kept.contains(&m) => kept.push(m),
                Some(_) => {}
                None => return Ty::Func { ids, certain: false, spec },
            }
        }
        Ty::Func { certain: kept.len() == 1, ids: kept, spec }
    }

    /// The struct types an expression of interface type can hold, when every
    /// place that sets it is known.
    fn concrete(&self, n: Node<'a>, env: &Env, depth: usize) -> Option<Vec<usize>> {
        let n = bare(n);
        match self.infer(n, env).first() {
            Ty::Named(t) if self.ix.types[t].shape != Shape::Interface => return Some(vec![t]),
            Ty::Named(_) => {}
            _ => return None,
        }
        if depth > 6 {
            return None;
        }
        let key = (env.file, n.id());
        if let Some(c) = self.concrete_cache.borrow().get(&key) {
            return c.clone();
        }
        let found = self.guarded(format!("c{}:{}", key.0, key.1), None, || {
            let origins = self.origins(n, env)?;
            let mut out: Vec<usize> = Vec::new();
            for (file, func, x) in origins {
                if matches!(x.kind(), "nil") {
                    continue;
                }
                let env = match func {
                    Some(f) => self.fn_env(f),
                    None => Env { file, ..Default::default() },
                };
                for t in self.concrete(x, &env, depth + 1)? {
                    push(&mut out, t);
                }
            }
            (!out.is_empty()).then_some(out)
        });
        self.concrete_cache.borrow_mut().insert(key, found.clone());
        found
    }

    /// The expressions a value comes from, one step back.
    fn origins(&self, n: Node<'a>, env: &Env) -> Option<Vec<Origin<'a>>> {
        match n.kind() {
            "selector_expression" => {
                let Ty::Named(t) = self.infer(field(n, "operand")?, env) else { return None };
                let key = (t, self.text(env.file, field(n, "field")?).to_string());
                self.stored.get(&key).cloned()
            }
            "identifier" => {
                let name = self.text(env.file, n);
                let f = &self.ix.funcs[env.func?];
                if let Some(i) = f.params.iter().position(|p| p.0 == name) {
                    let calls = self.calls.get(&env.func?)?;
                    return calls
                        .iter()
                        .map(|(file, func, c)| Some((*file, *func, *args(*c).get(i)?)))
                        .collect();
                }
                let mut out = Vec::new();
                self.assigned(f.node, name, env.file, &mut out);
                let out: Vec<_> = out.into_iter().map(|x| (env.file, env.func, x)).collect();
                (!out.is_empty()).then_some(out)
            }
            "call_expression" => {
                let Ty::Func { ids, certain: true, .. } = self.infer(field(n, "function")?, env) else {
                    return None;
                };
                let mut out = Vec::new();
                for i in ids {
                    let f = &self.ix.funcs[i];
                    let mut returned = Vec::new();
                    returns(field(f.node, "body")?, &mut returned);
                    out.extend(returned.into_iter().map(|x| (f.file, Some(i), x)));
                }
                (!out.is_empty()).then_some(out)
            }
            _ => None,
        }
    }

    /// Every expression a local variable is set to.
    pub fn assigned(&self, n: Node<'a>, name: &str, file: usize, out: &mut Vec<Node<'a>>) {
        let (l, r) = match n.kind() {
            "short_var_declaration" | "assignment_statement" => {
                (field(n, "left").map(named), field(n, "right").map(named))
            }
            "var_spec" => (Some(field_all(n, "name")), field(n, "value").map(named)),
            _ => (None, None),
        };
        if let (Some(l), Some(r)) = (l, r)
            && let Some(i) = l.iter().position(|x| self.text(file, *x) == name)
        {
            // `a, err := f()` gives the call's first result to a
            out.extend(r.get(i).or(if i == 0 { r.first() } else { None }));
        }
        for c in named(n) {
            self.assigned(c, name, file, out);
        }
    }

    fn stored_value(&self, t: usize, name: &str) -> Option<Ty> {
        let origins = self.stored.get(&(t, name.to_string()))?;
        let found = self.guarded(format!("s{t}:{name}"), None, || {
            origins.iter().find_map(|(file, func, n)| {
                let env = match func {
                    Some(f) => self.fn_env(*f),
                    None => Env { file: *file, ..Default::default() },
                };
                match self.infer(*n, &env) {
                    Ty::Ext(e) if e.table.is_some() => Some(Ty::Ext(e)),
                    _ => None,
                }
            })
        });
        found
    }

    // ---- expressions -------------------------------------------------------

    pub fn infer(&self, n: Node<'a>, env: &Env) -> Ty {
        if self.depth.get() > 160 {
            return Ty::Unknown;
        }
        self.depth.set(self.depth.get() + 1);
        let t = self.infer_inner(n, env);
        self.depth.set(self.depth.get() - 1);
        t
    }

    fn infer_inner(&self, n: Node<'a>, env: &Env) -> Ty {
        match n.kind() {
            "identifier" => {
                let name = self.text(env.file, n);
                if let Some(t) = env.vars.get(name) {
                    return t.clone();
                }
                let t = self.pkg_member(self.ix.file_pkg[env.file], name);
                if t.known() {
                    return t;
                }
                match self.ix.imports[env.file].get(name) {
                    Some(p) => Ty::Pkg(p.clone()),
                    None => Ty::Unknown,
                }
            }
            "type_identifier" => match self.ix.type_of(env.file, n) {
                Some(t) => Ty::Type(t),
                None => Ty::Unknown,
            },
            "selector_expression" => {
                let (Some(o), Some(f)) = (field(n, "operand"), field(n, "field")) else {
                    return Ty::Unknown;
                };
                let obj = self.infer(o, env);
                let name = self.text(env.file, f);
                match self.member(&obj, name) {
                    // Several types would do. See which ones the code puts there.
                    Ty::Func { ids, certain: false, spec } if !self.calls.is_empty() => {
                        self.narrow(o, name, env, ids, spec)
                    }
                    t => t,
                }
            }
            "parenthesized_expression" | "literal_element" | "expression_list" => {
                n.named_child(0).map(|c| self.infer(c, env)).unwrap_or(Ty::Unknown)
            }
            "unary_expression" => {
                let op = field(n, "operator").map(|o| self.text(env.file, o)).unwrap_or("");
                let t = field(n, "operand").map(|o| self.infer(o, env)).unwrap_or(Ty::Unknown);
                if op == "<-" { t.elem() } else { t }
            }
            "composite_literal" | "type_conversion_expression" | "type_assertion_expression" => field(n, "type")
                .map(|t| self.ty(env.file, t, &mut Vec::new()))
                .unwrap_or(Ty::Unknown),
            "index_expression" => {
                let o = field(n, "operand").map(|o| self.infer(o, env)).unwrap_or(Ty::Unknown);
                match o {
                    Ty::List(t) => *t,
                    // generic instantiation
                    f @ (Ty::Func { .. } | Ty::Type(_) | Ty::Ext(_)) => f,
                    _ => Ty::Unknown,
                }
            }
            "slice_expression" => {
                field(n, "operand").map(|o| self.infer(o, env)).unwrap_or(Ty::Unknown)
            }
            "interpreted_string_literal" | "raw_string_literal" => {
                Ty::Str(unquote(self.text(env.file, n)).replace("\\n", "\n"))
            }
            "binary_expression" => {
                let op = field(n, "operator").map(|o| self.text(env.file, o)).unwrap_or("");
                if op != "+" {
                    return Ty::Unknown;
                }
                let (Some(l), Some(r)) = (field(n, "left"), field(n, "right")) else {
                    return Ty::Unknown;
                };
                match (self.infer(l, env), self.infer(r, env)) {
                    (Ty::Str(a), Ty::Str(b)) => Ty::Str(a + &b),
                    (Ty::Str(a), _) => Ty::Str(a + &self.placeholder(r, env)),
                    (_, Ty::Str(b)) => Ty::Str(self.placeholder(l, env) + &b),
                    _ => Ty::Unknown,
                }
            }
            "call_expression" => self.infer_call(n, env),
            _ => Ty::Unknown,
        }
    }

    fn placeholder(&self, n: Node<'a>, env: &Env) -> String {
        format!("{{{}}}", crate::lang::one_line(self.text(env.file, n)))
    }

    fn infer_call(&self, n: Node<'a>, env: &Env) -> Ty {
        let Some(f) = field(n, "function") else { return Ty::Unknown };
        let a = args(n);
        if f.kind() == "identifier" && !env.vars.contains_key(self.text(env.file, f)) {
            match self.text(env.file, f) {
                "new" | "make" => {
                    return a
                        .first()
                        .map(|t| self.ty(env.file, *t, &mut Vec::new()))
                        .unwrap_or(Ty::Unknown);
                }
                "append" => {
                    return a.first().map(|x| self.infer(*x, env)).unwrap_or(Ty::Unknown);
                }
                _ => {}
            }
        }
        match self.infer(f, env) {
            Ty::Func { spec: Some((file, i)), .. } => {
                let decl = self.specs.borrow()[i];
                self.results(file, decl)
            }
            Ty::Func { ids, .. } => ids.first().map(|i| self.result(*i)).unwrap_or(Ty::Unknown),
            Ty::Type(t) => self.resolve(t, &mut Vec::new()),
            Ty::Ext(e) => self.ext_call(e, &a, env),
            _ => Ty::Unknown,
        }
    }

    fn ext_call(&self, e: Ext, a: &[Node<'a>], env: &Env) -> Ty {
        let last = e.last();
        if e.pkg == "fmt" && matches!(e.path.as_str(), "Sprintf" | "Sprint") {
            return match a.first().map(|x| self.infer(*x, env)) {
                Some(Ty::Str(s)) => {
                    // %s becomes the argument, so URLs and SQL stay readable
                    let mut out = String::new();
                    let mut rest = a[1..].iter();
                    let mut it = s.chars().peekable();
                    while let Some(c) = it.next() {
                        if c != '%' {
                            out.push(c);
                            continue;
                        }
                        while it.peek().is_some_and(|c| "+-# 0123456789.".contains(*c)) {
                            it.next();
                        }
                        match it.next() {
                            Some('%') | None => out.push('%'),
                            Some(_) => match rest.next() {
                                Some(x) => out.push_str(&self.string(*x, env)),
                                None => out.push_str("{}"),
                            },
                        }
                    }
                    Ty::Str(out)
                }
                _ => Ty::Unknown,
            };
        }
        if e.pkg == "strings" && matches!(e.path.as_str(), "TrimSpace" | "ReplaceAll" | "Replace") {
            return a.first().map(|x| self.infer(*x, env)).unwrap_or(Ty::Unknown);
        }
        let mut out = Ext { path: format!("{}()", e.path), ..e.clone() };
        if e.is_gorm() {
            let m = a.first().copied();
            match (last, m) {
                ("Model", Some(m)) => {
                    out.model = self.model_of(&self.infer(m, env));
                    out.table = None;
                }
                ("Table", Some(m)) => {
                    let name = self.string(m, env);
                    out.table = name.split_whitespace().next().map(str::to_string);
                }
                ("Create" | "Save" | "First" | "Find" | "Take" | "Last" | "Delete", Some(m))
                    if out.model.is_none() && out.table.is_none() =>
                {
                    out.model = self.model_of(&self.infer(m, env));
                }
                // a fresh handle
                ("Begin" | "Session" | "WithContext" | "Open" | "Debug", _) => {}
                _ => {}
            }
        }
        if e.is_mongo() && last == "Collection" {
            out.table = a.first().map(|x| self.string(*x, env));
        }
        Ty::Ext(out)
    }

    /// The struct behind a gorm argument: `&user`, `[]User{}`, `users`.
    pub fn model_of(&self, t: &Ty) -> Option<usize> {
        match t {
            Ty::Named(t) if self.ix.types[*t].shape == Shape::Struct => Some(*t),
            Ty::List(t) => self.model_of(t),
            Ty::Tuple(v) => v.first().and_then(|t| self.model_of(t)),
            _ => None,
        }
    }

    /// Text of a string expression, with anything dynamic left as `{expr}`.
    pub fn string(&self, n: Node<'a>, env: &Env) -> String {
        if matches!(n.kind(), "int_literal" | "float_literal") {
            return self.text(env.file, n).to_string();
        }
        let mut v = self.strings(n, env, 0);
        if v.len() == 1 { v.remove(0) } else { self.placeholder(n, env) }
    }

    /// Every value a string expression is known to take. Follows struct fields
    /// to what is stored in them, and parameters to what callers pass.
    pub fn strings(&self, n: Node<'a>, env: &Env, depth: usize) -> Vec<String> {
        if let Ty::Str(s) = self.infer(n, env) {
            return vec![s];
        }
        if depth > 4 {
            return Vec::new();
        }
        let n = bare(n);
        let mut out: Vec<String> = Vec::new();
        let mut add = |origins: Vec<Origin<'a>>| {
            for (file, func, x) in origins {
                let env = match func {
                    Some(f) => self.fn_env(f),
                    None => Env { file, ..Default::default() },
                };
                for s in self.strings(x, &env, depth + 1) {
                    if !out.contains(&s) {
                        out.push(s);
                    }
                }
            }
        };
        match n.kind() {
            "selector_expression" => {
                if let (Some(o), Some(f)) = (field(n, "operand"), field(n, "field"))
                    && let Ty::Named(t) = self.infer(o, env)
                {
                    let key = (t, self.text(env.file, f).to_string());
                    add(self.stored.get(&key).cloned().unwrap_or_default());
                }
            }
            "identifier" => {
                let name = self.text(env.file, n);
                if let Some(f) = env.func
                    && let Some(i) = self.ix.funcs[f].params.iter().position(|p| p.0 == name)
                {
                    let calls = self.calls.get(&f).cloned().unwrap_or_default();
                    add(calls
                        .into_iter()
                        .filter_map(|(file, func, c)| Some((file, func, *args(c).get(i)?)))
                        .collect());
                }
            }
            _ => {}
        }
        out
    }

    // ---- gorm naming -------------------------------------------------------

    /// The table gorm keeps a struct in.
    pub fn table_name(&self, t: usize) -> String {
        if let Some(s) = self.table_cache.borrow().get(&t) {
            return s.clone();
        }
        let own = self.ix.types[t].methods.get("TableName").and_then(|m| {
            let f = &self.ix.funcs[*m];
            let env = self.param_env(*m);
            let ret = find_kind(f.node, "return_statement")?;
            match self.infer(ret.named_child(0)?, &env) {
                Ty::Str(s) => Some(s),
                _ => None,
            }
        });
        let name = own.unwrap_or_else(|| plural(&snake(&self.ix.types[t].name)));
        self.table_cache.borrow_mut().insert(t, name.clone());
        name
    }
}

/// First result of every `return` in a function body, literals aside.
fn returns<'a>(n: Node<'a>, out: &mut Vec<Node<'a>>) {
    match n.kind() {
        "func_literal" => return,
        "return_statement" => {
            let c = n.named_child(0);
            let c = c.and_then(|c| if c.kind() == "expression_list" { c.named_child(0) } else { Some(c) });
            out.extend(c);
            return;
        }
        _ => {}
    }
    for c in named(n) {
        returns(c, out);
    }
}

pub fn find_kind<'a>(n: Node<'a>, kind: &str) -> Option<Node<'a>> {
    if n.kind() == kind {
        return Some(n);
    }
    named(n).into_iter().find_map(|c| find_kind(c, kind))
}

fn push(v: &mut Vec<usize>, t: usize) {
    if !v.contains(&t) {
        v.push(t);
    }
}

/// `UserAPIKey` -> `user_api_key`
fn snake(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    for (i, ch) in c.iter().enumerate() {
        if ch.is_uppercase() && i > 0 {
            let after_lower = c[i - 1].is_lowercase() || c[i - 1].is_ascii_digit();
            let before_lower = c.get(i + 1).is_some_and(|n| n.is_lowercase());
            if c[i - 1] != '_' && (after_lower || before_lower) {
                out.push('_');
            }
        }
        out.extend(ch.to_lowercase());
    }
    out
}

fn plural(s: &str) -> String {
    let (head, last) = match s.rsplit_once('_') {
        Some((h, l)) => (format!("{h}_"), l),
        None => (String::new(), s),
    };
    let irregular = match last {
        "person" => Some("people"),
        "child" => Some("children"),
        "man" => Some("men"),
        "woman" => Some("women"),
        "mouse" => Some("mice"),
        "information" | "equipment" | "money" | "species" | "series" | "fish" | "sheep" | "news" => {
            Some(last)
        }
        _ => None,
    };
    if let Some(i) = irregular {
        return format!("{head}{i}");
    }
    let vowel_y = last.len() > 1 && "aeiou".contains(last.chars().rev().nth(1).unwrap_or('x'));
    let p = if last.ends_with('y') && !vowel_y {
        format!("{}ies", &last[..last.len() - 1])
    } else if last.ends_with("ss")
        || last.ends_with('x')
        || last.ends_with("ch")
        || last.ends_with("sh")
        || last.ends_with("us")
    {
        format!("{last}es")
    } else if last.ends_with('s') {
        last.to_string()
    } else {
        format!("{last}s")
    };
    format!("{head}{p}")
}

#[cfg(test)]
mod tests {
    use super::{plural, snake};

    #[test]
    fn gorm_names() {
        let t = |s: &str| plural(&snake(s));
        assert_eq!(t("User"), "users");
        assert_eq!(t("UserAPIKey"), "user_api_keys");
        assert_eq!(t("Category"), "categories");
        assert_eq!(t("Status"), "statuses");
        assert_eq!(t("Day"), "days");
        assert_eq!(t("Person"), "people");
        assert_eq!(t("HTTPLog"), "http_logs");
    }
}
