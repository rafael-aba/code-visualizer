//! Works out the type of an expression, and what a call reaches.

use super::index::*;
use super::macros;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Unknown,
    /// A value of a repo type, or of anything implementing a repo trait.
    Named { t: usize, args: Vec<Ty> },
    /// Repo functions a call may reach.
    Func { ids: Vec<usize>, certain: bool, on: Box<Ty> },
    /// Anything from outside the repo, by its path.
    Ext(Ext),
    /// A method of something from outside the repo, not called yet.
    ExtMethod { on: Ext, name: String },
    Str(String),
    Tuple(Vec<Ty>),
    /// Diesel table, and SeaORM's derived types.
    Table(String),
    Sea { table: String, name: String },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ext {
    pub path: String,
    pub args: Vec<Ty>,
    /// Mongo collection name.
    pub table: Option<String>,
}

impl Ext {
    pub fn new(path: &str, args: Vec<Ty>) -> Self {
        Ext { path: path.into(), args, table: None }
    }
    pub fn name(&self) -> &str {
        self.path.rsplit("::").next().unwrap_or("")
    }
    pub fn krate(&self) -> &str {
        self.path.split("::").next().unwrap_or("")
    }
}

/// Wrappers that stand for what is inside them.
const TRANSPARENT: &[&str] = &[
    "Arc", "Box", "Rc", "Cow", "Pin", "Mutex", "RwLock", "RefCell", "State", "Data", "Extension",
    "Json", "Query", "Path", "Form", "OnceLock", "OnceCell", "LazyLock", "Lazy", "ReqData", "Guard",
    "MutexGuard", "Inject", "Valid", "Validated", "Html",
];

/// Methods that give back the same thing, or what it wraps.
const SAME: &[&str] = &[
    "clone", "as_ref", "as_mut", "to_owned", "borrow", "borrow_mut", "lock", "read", "write",
    "get_ref", "get_mut", "inner", "into_inner", "deref", "deref_mut", "as_deref", "cloned",
    "copied", "by_ref", "into", "await", "instrument", "boxed", "in_current_span", "get_or_init",
];
const UNWRAP: &[&str] = &[
    "unwrap", "expect", "unwrap_or", "unwrap_or_else", "unwrap_or_default", "ok_or", "ok_or_else",
    "unwrap_unchecked",
];
const KEEP: &[&str] = &[
    "map_err", "context", "with_context", "ok", "or_else", "or", "filter", "inspect", "inspect_err",
    "transpose", "iter", "iter_mut", "into_iter", "rev", "skip", "take", "peekable", "chain",
    "collect", "sorted", "sorted_by", "dedup", "skip_while", "take_while", "fuse", "stream", "as_slice",
    "to_vec", "drain", "values", "values_mut", "into_values",
];
const ELEM: &[&str] =
    &["first", "last", "next", "get", "pop", "find", "nth", "max", "min", "max_by_key", "min_by_key", "remove"];

#[derive(Debug, Clone, Default)]
pub struct Env {
    pub file: usize,
    pub module: usize,
    /// The type `Self` stands for.
    pub owner: Option<usize>,
    pub vars: HashMap<String, Ty>,
}

pub struct Infer<'a> {
    pub ix: Index<'a>,
    depth: Cell<usize>,
    busy: RefCell<HashSet<String>>,
    consts: RefCell<HashMap<usize, Ty>>,
    /// What struct literals put into each field.
    pub stored: HashMap<(usize, String), Vec<(usize, usize, Node<'a>)>>,
}

pub fn args<'a>(call: Node<'a>) -> Vec<Node<'a>> {
    field(call, "arguments").map(named).unwrap_or_default()
}

pub fn bare<'a>(n: Node<'a>) -> Node<'a> {
    match n.kind() {
        "reference_expression" => field(n, "value").map(bare).unwrap_or(n),
        "parenthesized_expression" | "unary_expression" => n.named_child(0).map(bare).unwrap_or(n),
        _ => n,
    }
}

impl<'a> Infer<'a> {
    pub fn new(ix: Index<'a>) -> Self {
        let mut t = Infer {
            ix,
            depth: Cell::new(0),
            busy: Default::default(),
            consts: Default::default(),
            stored: HashMap::new(),
        };
        let mut stored = HashMap::new();
        for i in 0..t.ix.funcs.len() {
            let f = &t.ix.funcs[i];
            if let Some(b) = field(f.node, "body") {
                t.survey(b, i, &mut stored);
            }
        }
        t.stored = stored;
        t
    }

    fn survey(
        &self,
        n: Node<'a>,
        func: usize,
        out: &mut HashMap<(usize, String), Vec<(usize, usize, Node<'a>)>>,
    ) {
        if n.kind() == "struct_expression" {
            let f = &self.ix.funcs[func];
            let file = &self.ix.files[f.file];
            let env = Env { file: f.file, module: f.module, owner: f.owner, ..Default::default() };
            let t = field(n, "name").map(|x| self.path_ty(&path(file, x), &env));
            if let Some(Ty::Named { t, .. }) = t {
                for i in field(n, "body").map(named).unwrap_or_default() {
                    if let (Some(k), Some(v)) = (field(i, "field"), field(i, "value")) {
                        let key = (t, file.text(k).to_string());
                        out.entry(key).or_default().push((f.file, func, v));
                    }
                }
            }
        }
        for c in named(n) {
            self.survey(c, func, out);
        }
    }

    pub fn text(&self, file: usize, n: Node) -> &'a str {
        self.ix.files[file].src.get(n.byte_range()).unwrap_or("")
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

    /// Trees parsed from a macro's contents.
    pub fn macro_trees(&self, file: usize, n: Node<'a>) -> Vec<&'a tree_sitter::Tree> {
        let Some(tt) = macros::tokens(n) else { return Vec::new() };
        let at = tt.start_byte();
        self.ix.files[file].macros.iter().filter(|m| m.0 == at).map(|m| &m.1).collect()
    }

    pub fn macro_args(&self, file: usize, n: Node<'a>) -> Vec<Node<'a>> {
        self.macro_trees(file, n).first().map(|t| macros::arguments(t)).unwrap_or_default()
    }

    // ---- types -------------------------------------------------------------

    /// The type a type expression stands for. Collects the repo types in it.
    pub fn ty(&self, n: Node<'a>, env: &Env, models: &mut Vec<usize>) -> Ty {
        self.ty_with(n, env, &HashMap::new(), models)
    }

    fn ty_with(
        &self,
        n: Node<'a>,
        env: &Env,
        s: &HashMap<String, Ty>,
        models: &mut Vec<usize>,
    ) -> Ty {
        match n.kind() {
            "reference_type" | "pointer_type" => {
                field(n, "type").map(|t| self.ty_with(t, env, s, models)).unwrap_or(Ty::Unknown)
            }
            "abstract_type" | "dynamic_type" => {
                field(n, "trait").map(|t| self.ty_with(t, env, s, models)).unwrap_or(Ty::Unknown)
            }
            "bounded_type" | "higher_ranked_trait_bound" => named(n)
                .into_iter()
                .map(|t| self.ty_with(t, env, s, models))
                .find(|t| matches!(t, Ty::Named { .. }))
                .unwrap_or(Ty::Unknown),
            "array_type" => {
                let t = field(n, "element").map(|t| self.ty_with(t, env, s, models));
                Ty::Ext(Ext::new("Vec", vec![t.unwrap_or(Ty::Unknown)]))
            }
            "tuple_type" => {
                Ty::Tuple(named(n).into_iter().map(|t| self.ty_with(t, env, s, models)).collect())
            }
            "type_identifier" | "scoped_type_identifier" | "generic_type" | "identifier"
            | "scoped_identifier" => {
                let args: Vec<Ty> = field(n, "type_arguments")
                    .map(named)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.kind() != "lifetime")
                    .map(|a| {
                        // impl Future<Output = T>
                        let a = if a.kind() == "type_binding" { field(a, "type").unwrap_or(a) } else { a };
                        self.ty_with(a, env, s, models)
                    })
                    .collect();
                let p = path(&self.ix.files[env.file], n);
                if p.len() == 1 {
                    if let Some(t) = s.get(&p[0]) {
                        return t.clone();
                    }
                    if p[0] == "Self" {
                        return match env.owner {
                            Some(t) => Ty::Named { t, args: Vec::new() },
                            None => Ty::Unknown,
                        };
                    }
                    if let Some(b) = self.bound(n, &p[0], env, models) {
                        return b;
                    }
                }
                match self.ix.resolve(env.module, &p) {
                    Def::Type(t) if self.ix.types[t].shape == Shape::Alias => {
                        let info = &self.ix.types[t];
                        let Some((file, x)) = info.target else { return Ty::Unknown };
                        let sub: HashMap<String, Ty> =
                            info.params.iter().cloned().zip(args).collect();
                        let home = Env { file, module: info.module, ..Default::default() };
                        self.guarded(format!("a{t}"), Ty::Unknown, || {
                            self.ty_with(x, &home, &sub, models)
                        })
                    }
                    Def::Type(t) => {
                        if !models.contains(&t) {
                            models.push(t);
                        }
                        Ty::Named { t, args }
                    }
                    Def::Sea { table, name } => Ty::Sea { table, name },
                    Def::Ext(p) => {
                        let e = Ext::new(&p, args);
                        if TRANSPARENT.contains(&e.name()) && !e.args.is_empty() {
                            return e.args.into_iter().next().unwrap_or(Ty::Unknown);
                        }
                        if e.name() == "Future" {
                            return e.args.into_iter().next().unwrap_or(Ty::Unknown);
                        }
                        Ty::Ext(e)
                    }
                    _ => Ty::Unknown,
                }
            }
            _ => Ty::Unknown,
        }
    }

    /// What a type parameter is bounded by: `T: Repo`, `where T: Repo`.
    fn bound(&self, n: Node<'a>, name: &str, env: &Env, models: &mut Vec<usize>) -> Option<Ty> {
        let mut cur = n.parent();
        while let Some(p) = cur {
            if let Some(list) = field(p, "type_parameters") {
                let file = &self.ix.files[env.file];
                let own = named(list).into_iter().find(|x| {
                    field(*x, "name").is_some_and(|x| file.text(x) == name)
                });
                if let Some(own) = own {
                    let mut bounds: Vec<Node<'a>> =
                        field(own, "bounds").map(named).unwrap_or_default();
                    let wheres = named(p).into_iter().filter(|c| c.kind() == "where_clause");
                    for w in wheres.flat_map(named) {
                        if field(w, "left").is_some_and(|l| file.text(l) == name) {
                            bounds.extend(field(w, "bounds").map(named).unwrap_or_default());
                        }
                    }
                    // `T: Merge<T>` would go round for ever
                    let key = format!("b{}:{}", env.file, own.id());
                    let found = self.guarded(key, None, || {
                        bounds
                            .into_iter()
                            .map(|b| self.ty(b, env, models))
                            .find(|t| matches!(t, Ty::Named { .. }))
                    });
                    return Some(found.unwrap_or(Ty::Unknown));
                }
            }
            cur = p.parent();
        }
        None
    }

    /// The inside of an Option or Result.
    pub fn unwrapped(&self, t: &Ty) -> Ty {
        match t {
            Ty::Ext(e) if !e.args.is_empty() && is_wrapper(e.name()) => e.args[0].clone(),
            t => t.clone(),
        }
    }

    pub fn elem(&self, t: &Ty) -> Ty {
        match t {
            Ty::Ext(e) => e.args.last().cloned().unwrap_or(Ty::Unknown),
            _ => Ty::Unknown,
        }
    }

    // ---- environments ------------------------------------------------------

    pub fn fn_env(&self, func: usize) -> Env {
        let f = &self.ix.funcs[func];
        let mut env = Env {
            file: f.file,
            module: f.module,
            owner: f.owner,
            vars: HashMap::new(),
        };
        if f.has_self && let Some(t) = f.owner {
            env.vars.insert("self".into(), Ty::Named { t, args: Vec::new() });
        } else if f.has_self && let Some(b) = f.block.and_then(|b| field(b, "type")) {
            let t = self.ty(b, &env, &mut Vec::new());
            env.vars.insert("self".into(), t);
        }
        for (p, ty) in &f.params {
            let t = self.ty(*ty, &env, &mut Vec::new());
            self.bind_pattern(*p, &t, &mut env);
        }
        env
    }

    pub fn bind_pattern(&self, p: Node<'a>, t: &Ty, env: &mut Env) {
        match p.kind() {
            "identifier" => {
                let name = self.text(env.file, p);
                // a constant or a unit variant, not a new variable
                if name.chars().next().is_some_and(char::is_uppercase) {
                    return;
                }
                env.vars.insert(name.to_string(), t.clone());
            }
            "mut_pattern" | "ref_pattern" | "reference_pattern" | "match_pattern"
            | "parenthesized_pattern" | "or_pattern" => {
                for c in named(p) {
                    if c.kind() != "mutable_specifier" {
                        self.bind_pattern(c, t, env);
                        break;
                    }
                }
            }
            "captured_pattern" => {
                for c in named(p) {
                    self.bind_pattern(c, t, env);
                }
            }
            "tuple_pattern" => {
                let parts = named(p);
                for (i, c) in parts.into_iter().enumerate() {
                    let x = match t {
                        Ty::Tuple(v) => v.get(i).cloned().unwrap_or(Ty::Unknown),
                        _ => Ty::Unknown,
                    };
                    self.bind_pattern(c, &x, env);
                }
            }
            "tuple_struct_pattern" => {
                let ty = field(p, "type");
                let file = &self.ix.files[env.file];
                let segs = ty.map(|x| path(file, x)).unwrap_or_default();
                let inner = named(p).into_iter().filter(|c| Some(c.id()) != ty.map(|t| t.id()));
                let payload = match self.ix.resolve(env.module, &segs) {
                    Def::Variant(e, v) => {
                        let info = &self.ix.types[e];
                        let home = Env {
                            file: info.file,
                            module: info.module,
                            owner: Some(e),
                            ..Default::default()
                        };
                        let types = info.variants.iter().find(|x| x.0 == v);
                        types
                            .map(|x| {
                                x.1.iter().map(|t| self.ty(*t, &home, &mut Vec::new())).collect()
                            })
                            .unwrap_or_default()
                    }
                    Def::Type(s) => {
                        let info = &self.ix.types[s];
                        (0..info.fields.len())
                            .map(|i| self.field_ty(s, &[], &i.to_string()).unwrap_or(Ty::Unknown))
                            .collect()
                    }
                    // Some(x), Ok(x), Json(x), State(x)
                    _ => vec![self.unwrapped(t)],
                };
                // ValidatedJson(x): a repo wrapper around what it is given
                let generic = match t {
                    Ty::Named { args, .. } => args.first().cloned(),
                    _ => None,
                };
                for (i, c) in inner.enumerate() {
                    let mut x = payload.get(i).cloned().unwrap_or(Ty::Unknown);
                    if x == Ty::Unknown && let Some(g) = &generic {
                        x = g.clone();
                    }
                    self.bind_pattern(c, &x, env);
                }
            }
            "struct_pattern" => {
                for c in named(p).into_iter().filter(|c| c.kind() == "field_pattern") {
                    let Some(n) = field(c, "name") else { continue };
                    let name = self.text(env.file, n).to_string();
                    let x = match t {
                        Ty::Named { t, args } => self.field_ty(*t, args, &name).unwrap_or(Ty::Unknown),
                        _ => Ty::Unknown,
                    };
                    match field(c, "pattern") {
                        Some(inner) => self.bind_pattern(inner, &x, env),
                        None => {
                            env.vars.insert(name, x);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// If `n` introduces variables, add them to `env`.
    pub fn bind(&self, n: Node<'a>, env: &mut Env) {
        match n.kind() {
            "let_declaration" | "let_condition" => {
                let Some(p) = field(n, "pattern") else { return };
                let given = match field(n, "type") {
                    Some(t) => self.ty(t, env, &mut Vec::new()),
                    None => Ty::Unknown,
                };
                let v = field(n, "value").map(|v| self.infer(v, env)).unwrap_or(Ty::Unknown);
                let t = match (&given, &v) {
                    (Ty::Unknown, _) | (_, Ty::Str(_)) => v,
                    _ => given,
                };
                self.bind_pattern(p, &t, env);
            }
            "for_expression" => {
                if let (Some(p), Some(v)) = (field(n, "pattern"), field(n, "value")) {
                    let t = self.infer(v, env);
                    let t = self.elem(&t);
                    self.bind_pattern(p, &t, env);
                }
            }
            _ => {}
        }
    }

    // ---- members -----------------------------------------------------------

    pub fn field_ty(&self, t: usize, args: &[Ty], name: &str) -> Option<Ty> {
        let info = &self.ix.types[t];
        if let Some((_, ty)) = info.fields.iter().find(|f| f.0 == name) {
            let env =
                Env { file: info.file, module: info.module, owner: Some(t), ..Default::default() };
            let s: HashMap<String, Ty> =
                info.params.iter().cloned().zip(args.iter().cloned()).collect();
            let ty = self.ty_with(*ty, &env, &s, &mut Vec::new());
            // which collection a mongodb::Collection field holds
            if let Ty::Ext(e) = &ty
                && e.name() == "Collection"
            {
                let origins = self.stored.get(&(t, name.to_string())).cloned().unwrap_or_default();
                let found = self.guarded(format!("s{t}:{name}"), None, || {
                    origins.into_iter().find_map(|(_, func, x)| {
                        match self.infer(x, &self.body_env(func)) {
                            Ty::Ext(e) if e.table.is_some() => Some(Ty::Ext(e)),
                            _ => None,
                        }
                    })
                });
                if let Some(x) = found {
                    return Some(x);
                }
            }
            return Some(ty);
        }
        match self.deref(t, args)? {
            Ty::Named { t: x, args } if x != t => {
                self.guarded(format!("f{t}:{name}"), None, || self.field_ty(x, &args, name))
            }
            _ => None,
        }
    }

    /// Local variables of a whole function.
    pub fn body_env(&self, func: usize) -> Env {
        let mut env = self.fn_env(func);
        fn all<'a>(t: &Infer<'a>, n: Node<'a>, env: &mut Env) {
            t.bind(n, env);
            for c in named(n) {
                all(t, c, env);
            }
        }
        if let Some(b) = field(self.ix.funcs[func].node, "body") {
            all(self, b, &mut env);
        }
        env
    }

    /// What a smart pointer of the repo's own points to.
    fn deref(&self, t: usize, args: &[Ty]) -> Option<Ty> {
        let info = &self.ix.types[t];
        let (file, x) = info.target?;
        if info.shape == Shape::Alias {
            return None;
        }
        let env = Env { file, module: info.module, owner: Some(t), ..Default::default() };
        let s: HashMap<String, Ty> =
            info.params.iter().cloned().zip(args.iter().cloned()).collect();
        self.guarded(format!("d{t}"), None, || Some(self.ty_with(x, &env, &s, &mut Vec::new())))
    }

    pub fn member(&self, on: &Ty, name: &str) -> Ty {
        match on {
            Ty::Named { t, args } => {
                if let Some(f) = self.method(*t, on, name) {
                    return f;
                }
                if let Some(x) = self.field_ty(*t, args, name) {
                    return x;
                }
                if let Some(d) = self.deref(*t, args)
                    && d != *on
                {
                    let key = format!("m{t}:{name}");
                    return self.guarded(key, Ty::Unknown, || self.member(&d, name));
                }
                Ty::Unknown
            }
            Ty::Tuple(v) => {
                name.parse::<usize>().ok().and_then(|i| v.get(i).cloned()).unwrap_or(Ty::Unknown)
            }
            Ty::Ext(e) => {
                if let Some(f) = self.extension(on, name) {
                    return f;
                }
                Ty::ExtMethod { on: e.clone(), name: name.into() }
            }
            Ty::ExtMethod { on: e, name: m } => {
                Ty::ExtMethod { on: Ext::new(&format!("{}::{m}", e.path), Vec::new()), name: name.into() }
            }
            _ => Ty::Unknown,
        }
    }

    fn method(&self, t: usize, on: &Ty, name: &str) -> Option<Ty> {
        let info = &self.ix.types[t];
        let func = |ids: Vec<usize>| {
            let certain = ids.len() == 1;
            Some(Ty::Func { ids, certain, on: Box::new(on.clone()) })
        };
        if info.shape == Shape::Trait {
            let own = info.methods.get(name).cloned().or_else(|| {
                // a supertrait's
                info.traits.iter().find_map(|x| self.ix.types[*x].methods.get(name).cloned())
            })?;
            let mut ids: Vec<usize> = Vec::new();
            for i in &info.implementors {
                let v = self.ix.types[*i].methods.get(name);
                for f in v.into_iter().flatten() {
                    if !ids.contains(f) && self.ix.funcs[*f].has_body {
                        ids.push(*f);
                    }
                }
            }
            // implemented for a type from outside, or only by default
            for (f, _) in self.ix.extensions.get(name).into_iter().flatten() {
                let of = self.ix.funcs[*f].block.and_then(|b| field(b, "trait"));
                let same = of.is_some_and(|x| {
                    let f = &self.ix.funcs[*f];
                    path(&self.ix.files[f.file], x).last() == Some(&info.name)
                });
                if same && !ids.contains(f) {
                    ids.push(*f);
                }
            }
            if ids.is_empty() {
                ids = own.into_iter().filter(|f| self.ix.funcs[*f].has_body).collect();
            }
            if ids.len() > 8 {
                ids.clear();
            }
            return func(ids);
        }
        self.ix.method(t, name).map(|f| vec![f]).and_then(func)
    }

    /// A method a repo trait adds to a type from outside.
    fn extension(&self, on: &Ty, name: &str) -> Option<Ty> {
        let Ty::Ext(e) = on else { return None };
        let all = self.ix.extensions.get(name)?;
        let ids: Vec<usize> = all
            .iter()
            .filter(|(f, of)| {
                // `impl<T> Ext for T` fits anything
                let blanket = of.len() <= 2 && of.chars().all(char::is_uppercase);
                let g = &self.ix.funcs[*f];
                (of == e.name() || blanket) && g.has_self
            })
            .map(|x| x.0)
            .collect();
        (!ids.is_empty()).then(|| {
            let certain = ids.len() == 1;
            Ty::Func { ids, certain, on: Box::new(on.clone()) }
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
        let sub = |k: &str| field(n, k).map(|x| self.infer(x, env)).unwrap_or(Ty::Unknown);
        match n.kind() {
            "self" => env.vars.get("self").cloned().unwrap_or(Ty::Unknown),
            "identifier" => {
                let name = self.text(env.file, n);
                match env.vars.get(name) {
                    Some(t) => t.clone(),
                    None => self.path_ty(&[name.to_string()], env),
                }
            }
            "scoped_identifier" => self.path_ty(&path(&self.ix.files[env.file], n), env),
            "generic_function" => sub("function"),
            "field_expression" => {
                let on = sub("value");
                let name = field(n, "field").map(|x| self.text(env.file, x)).unwrap_or("");
                self.member(&on, name)
            }
            "call_expression" => self.infer_call(n, env),
            "await_expression" | "parenthesized_expression" | "unary_expression" => {
                n.named_child(0).map(|c| self.infer(c, env)).unwrap_or(Ty::Unknown)
            }
            "try_expression" => {
                let t = n.named_child(0).map(|c| self.infer(c, env)).unwrap_or(Ty::Unknown);
                self.unwrapped(&t)
            }
            "reference_expression" => sub("value"),
            "struct_expression" => {
                let Some(x) = field(n, "name") else { return Ty::Unknown };
                let p = path(&self.ix.files[env.file], x);
                match self.path_ty(&p, env) {
                    Ty::Func { .. } => Ty::Unknown,
                    t => t,
                }
            }
            "type_cast_expression" => {
                field(n, "type").map(|t| self.ty(t, env, &mut Vec::new())).unwrap_or(Ty::Unknown)
            }
            "index_expression" => {
                let t = n.named_child(0).map(|c| self.infer(c, env)).unwrap_or(Ty::Unknown);
                self.elem(&t)
            }
            "tuple_expression" => {
                Ty::Tuple(named(n).into_iter().map(|c| self.infer(c, env)).collect())
            }
            "array_expression" => {
                let t = n.named_child(0).map(|c| self.infer(c, env)).unwrap_or(Ty::Unknown);
                Ty::Ext(Ext::new("Vec", vec![t]))
            }
            "block" | "unsafe_block" | "async_block" => {
                let last = named(n).into_iter().next_back().and_then(|x| {
                    // a trailing `if` or `match` counts as a statement to the grammar
                    let value = x.kind() == "expression_statement"
                        && !self.text(env.file, x).ends_with(';');
                    if value { x.named_child(0) } else { Some(x) }
                });
                match last {
                    Some(x) if x.kind() == "block" || !x.kind().ends_with("statement") => {
                        let mut inner = env.clone();
                        for c in named(n) {
                            self.bind(c, &mut inner);
                        }
                        self.infer(x, &inner)
                    }
                    _ => Ty::Unknown,
                }
            }
            "if_expression" => sub("consequence"),
            "match_expression" => field(n, "body")
                .map(named)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|a| field(a, "value"))
                .map(|v| self.infer(v, env))
                .find(|t| *t != Ty::Unknown)
                .unwrap_or(Ty::Unknown),
            "string_literal" | "raw_string_literal" => {
                let c = named(n).into_iter().find(|c| c.kind() == "string_content");
                // a backslash at the end of a line swallows the line break
                let s = c.map(|c| self.text(env.file, c)).unwrap_or("");
                Ty::Str(s.replace("\\\n", " ").replace("\\n", "\n").replace("\\\"", "\""))
            }
            "macro_invocation" => self.infer_macro(n, env),
            _ => Ty::Unknown,
        }
    }

    fn infer_macro(&self, n: Node<'a>, env: &Env) -> Ty {
        let file = &self.ix.files[env.file];
        let a = self.macro_args(env.file, n);
        match macros::name(&file.src, n) {
            "vec" => {
                let t = a.first().map(|x| self.infer(*x, env)).unwrap_or(Ty::Unknown);
                Ty::Ext(Ext::new("Vec", vec![t]))
            }
            "format" => match a.first().map(|x| self.infer(*x, env)) {
                Some(Ty::Str(s)) => {
                    // `{}` and `{0}` become the argument; `{name}` is already readable
                    let mut rest = a[1..].iter();
                    let mut out = String::new();
                    let mut it = s.chars().peekable();
                    while let Some(c) = it.next() {
                        if c != '{' {
                            out.push(c);
                            continue;
                        }
                        let mut spec = String::new();
                        for c in it.by_ref() {
                            if c == '}' {
                                break;
                            }
                            spec.push(c);
                        }
                        let name = spec.split(':').next().unwrap_or("");
                        if name.is_empty() {
                            match rest.next() {
                                Some(x) => out.push_str(&self.string(*x, env)),
                                None => out.push_str("{}"),
                            }
                        } else {
                            out.push_str(&match env.vars.get(name) {
                                Some(Ty::Str(s)) => s.clone(),
                                _ => format!("{{{name}}}"),
                            });
                        }
                    }
                    Ty::Str(out)
                }
                _ => Ty::Unknown,
            },
            "query" | "query_as" | "query_scalar" | "query_file" | "query_file_as" => {
                Ty::Ext(Ext::new("sqlx::query()", Vec::new()))
            }
            "join" | "try_join" => {
                let each = a.iter().map(|x| {
                    let t = self.infer(*x, env);
                    if macros::name(&file.src, n) == "try_join" { self.unwrapped(&t) } else { t }
                });
                Ty::Tuple(each.collect())
            }
            _ => Ty::Unknown,
        }
    }

    /// Text of a string expression, with anything dynamic left as `{expr}`.
    pub fn string(&self, n: Node<'a>, env: &Env) -> String {
        let n = bare(n);
        if n.kind() == "integer_literal" {
            return self.text(env.file, n).to_string();
        }
        match self.infer(n, env) {
            Ty::Str(s) => s,
            _ => format!("{{{}}}", crate::lang::one_line(self.text(env.file, n))),
        }
    }

    /// What a path in expression position stands for.
    pub fn path_ty(&self, segs: &[String], env: &Env) -> Ty {
        let mut segs = segs.to_vec();
        if segs.first().is_some_and(|s| s == "Self")
            && let Some(t) = env.owner
        {
            if segs.len() == 1 {
                return Ty::Named { t, args: Vec::new() };
            }
            if segs.len() == 2 {
                let on = Ty::Named { t, args: Vec::new() };
                return self.assoc(t, &segs[1], &on);
            }
            segs[0] = self.ix.types[t].name.clone();
        }
        match self.ix.resolve(env.module, &segs) {
            Def::Fn(f) => {
                // `Community::read` is Community's, even if a trait provides it
                let home = match segs.split_last() {
                    Some((_, h)) if !h.is_empty() => match self.ix.resolve(env.module, h) {
                        Def::Type(t) if self.ix.types[t].shape != Shape::Alias => Some(t),
                        _ => None,
                    },
                    _ => None,
                };
                let on = match home.or(self.ix.funcs[f].owner) {
                    Some(t) => Ty::Named { t, args: Vec::new() },
                    None => Ty::Unknown,
                };
                // Trait::method(x)
                if let Ty::Named { t, .. } = &on
                    && self.ix.types[*t].shape == Shape::Trait
                    && let Some(m) = self.method(*t, &on, &self.ix.funcs[f].name)
                {
                    return m;
                }
                Ty::Func { ids: vec![f], certain: true, on: Box::new(on) }
            }
            Def::Type(t) if self.ix.types[t].shape == Shape::Alias => {
                let info = &self.ix.types[t];
                let Some((file, x)) = info.target else { return Ty::Unknown };
                let home = Env { file, module: info.module, ..Default::default() };
                self.ty(x, &home, &mut Vec::new())
            }
            Def::Type(t) | Def::Variant(t, _) => Ty::Named { t, args: Vec::new() },
            Def::Member(t, name) => {
                let on = Ty::Named { t, args: Vec::new() };
                self.assoc(t, &name, &on)
            }
            Def::Const(c) => self.const_ty(c),
            Def::Table(t) => Ty::Table(t),
            Def::Sea { table, name } => Ty::Sea { table, name },
            Def::Mod(m) => match self.ix.function_named_like(m) {
                Some(f) => Ty::Func { ids: vec![f], certain: true, on: Box::new(Ty::Unknown) },
                None => Ty::Unknown,
            },
            Def::Ext(p) => Ty::Ext(Ext::new(&p, Vec::new())),
        }
    }

    /// `Type::name`
    fn assoc(&self, t: usize, name: &str, on: &Ty) -> Ty {
        if self.ix.types[t].shape == Shape::Alias {
            let info = &self.ix.types[t];
            if let Some((file, x)) = info.target {
                let home = Env { file, module: info.module, ..Default::default() };
                if let Ty::Named { t, args } = self.ty(x, &home, &mut Vec::new()) {
                    let on = Ty::Named { t, args };
                    return self.assoc(t, name, &on);
                }
            }
            return Ty::Unknown;
        }
        if let Some(f) = self.method(t, on, name) {
            return f;
        }
        if self.ix.types[t].variants.iter().any(|v| v.0 == name) {
            return on.clone();
        }
        // derived constructors
        if matches!(name, "default" | "new" | "from" | "try_from" | "from_str" | "parse") {
            return on.clone();
        }
        Ty::Unknown
    }

    fn const_ty(&self, c: usize) -> Ty {
        if let Some(t) = self.consts.borrow().get(&c) {
            return t.clone();
        }
        let info = &self.ix.consts[c];
        let t = self.guarded(format!("c{c}"), Ty::Unknown, || {
            let env = Env { file: info.file, module: info.module, ..Default::default() };
            let given = info.ty.map(|t| self.ty(t, &env, &mut Vec::new())).unwrap_or(Ty::Unknown);
            match info.value.map(|v| self.infer(v, &env)) {
                Some(s @ Ty::Str(_)) => s,
                Some(v) if given == Ty::Unknown => v,
                _ => given,
            }
        });
        self.consts.borrow_mut().insert(c, t.clone());
        t
    }

    pub fn result(&self, f: usize, on: &Ty) -> Ty {
        let info = &self.ix.funcs[f];
        let Some(r) = info.ret else { return Ty::Unknown };
        let owner = match on {
            Ty::Named { t, .. } if self.ix.types[*t].shape != Shape::Trait => Some(*t),
            _ => info.owner,
        };
        let env = Env { file: info.file, module: info.module, owner, ..Default::default() };
        self.ty(r, &env, &mut Vec::new())
    }

    fn infer_call(&self, n: Node<'a>, env: &Env) -> Ty {
        let Some(f) = field(n, "function") else { return Ty::Unknown };
        let a = args(n);
        let first = || a.first().map(|x| self.infer(*x, env)).unwrap_or(Ty::Unknown);
        // Some(x), Ok(x), Arc::new(x), Json(x)
        if matches!(f.kind(), "identifier" | "scoped_identifier") {
            let text = self.text(env.file, f);
            match text {
                "Some" => return Ty::Ext(Ext::new("Option", vec![first()])),
                "Ok" => return Ty::Ext(Ext::new("Result", vec![first()])),
                _ => {}
            }
        }
        let ft = self.infer(f, env);
        match &ft {
            Ty::Func { ids, on, .. } => {
                ids.first().map(|i| self.result(*i, on)).unwrap_or(Ty::Unknown)
            }
            // a tuple struct or variant
            Ty::Named { .. } if f.kind() != "field_expression" => ft,
            Ty::Ext(e) => {
                let mut p: Vec<&str> = e.path.split("::").collect();
                let last = p.pop().unwrap_or("");
                let owner = p.last().copied().unwrap_or("");
                if TRANSPARENT.contains(&owner) && matches!(last, "new" | "from") {
                    return first();
                }
                if TRANSPARENT.contains(&last) {
                    return first();
                }
                // reqwest::Client::new(): an instance of Client
                if owner.chars().next().is_some_and(char::is_uppercase) {
                    return Ty::Ext(Ext::new(&p.join("::"), Vec::new()));
                }
                Ty::Ext(Ext::new(&format!("{}()", e.path), Vec::new()))
            }
            Ty::ExtMethod { on, name } => self.ext_result(on, name, n, f, &a, env),
            _ if f.kind() == "field_expression" => {
                // a method we know nothing about, on something we do
                let name = field(f, "field").map(|x| self.text(env.file, x)).unwrap_or("");
                let on = field(f, "value").map(|v| self.infer(v, env)).unwrap_or(Ty::Unknown);
                if SAME.contains(&name) {
                    return on;
                }
                if matches!(on, Ty::Table(_) | Ty::Sea { .. }) {
                    return on;
                }
                match name {
                    "to_string" | "as_str" | "to_owned" if matches!(on, Ty::Str(_)) => on,
                    _ => Ty::Unknown,
                }
            }
            Ty::Sea { .. } => ft,
            _ => Ty::Unknown,
        }
    }

    fn ext_result(
        &self,
        on: &Ext,
        name: &str,
        call: Node<'a>,
        f: Node<'a>,
        a: &[Node<'a>],
        env: &Env,
    ) -> Ty {
        let this = Ty::Ext(on.clone());
        if SAME.contains(&name) || KEEP.contains(&name) {
            return this;
        }
        if UNWRAP.contains(&name) {
            return self.unwrapped(&this);
        }
        let turbofish = (f.kind() == "generic_function")
            .then(|| field(f, "type_arguments").map(named).unwrap_or_default())
            .and_then(|v| v.into_iter().find(|x| x.kind() != "type_identifier" || self.text(env.file, *x) != "_"))
            .map(|t| self.ty(t, env, &mut Vec::new()));
        let _ = call;
        if name == "collection" {
            let mut e = Ext::new("mongodb::Collection", turbofish.into_iter().collect());
            e.table = a.first().map(|x| self.string(*x, env));
            return Ty::Ext(e);
        }
        if name == "database" {
            return Ty::Ext(Ext::new("mongodb::Database", Vec::new()));
        }
        let holds = !on.args.is_empty();
        if holds && ELEM.contains(&name) {
            let of = on.args.last().cloned().unwrap_or(Ty::Unknown);
            return Ty::Ext(Ext::new("Option", vec![of]));
        }
        if holds && matches!(name, "map" | "and_then" | "then" | "filter_map" | "flat_map") {
            let t = a.first().map(|c| self.closure_result(*c, &self.elem(&this), env));
            let t = t.unwrap_or(Ty::Unknown);
            let t = if name == "map" || name == "then" { t } else { self.unwrapped(&t) };
            return Ty::Ext(Ext::new(&on.path, vec![t]));
        }
        Ty::Ext(Ext::new(&format!("{}::{name}()", on.path), turbofish.into_iter().collect()))
    }

    fn closure_result(&self, c: Node<'a>, given: &Ty, env: &Env) -> Ty {
        if c.kind() != "closure_expression" {
            return match self.infer(c, env) {
                Ty::Func { ids, on, .. } => {
                    ids.first().map(|f| self.result(*f, &on)).unwrap_or(Ty::Unknown)
                }
                _ => Ty::Unknown,
            };
        }
        let mut inner = env.clone();
        self.bind_closure(c, given, &mut inner);
        field(c, "body").map(|b| self.infer(b, &inner)).unwrap_or(Ty::Unknown)
    }

    /// Parameters of a closure; the first gets `given` if it says nothing itself.
    pub fn bind_closure(&self, c: Node<'a>, given: &Ty, env: &mut Env) {
        let params = field(c, "parameters").map(named).unwrap_or_default();
        for (i, p) in params.into_iter().enumerate() {
            if p.kind() == "parameter" {
                if let (Some(x), Some(t)) = (field(p, "pattern"), field(p, "type")) {
                    let t = self.ty(t, env, &mut Vec::new());
                    self.bind_pattern(x, &t, env);
                }
            } else {
                let t = if i == 0 { given.clone() } else { Ty::Unknown };
                self.bind_pattern(p, &t, env);
            }
        }
    }
}

/// Option, Result, and the aliases people make for Result.
pub fn is_wrapper(name: &str) -> bool {
    name == "Option" || name.ends_with("Result")
}
