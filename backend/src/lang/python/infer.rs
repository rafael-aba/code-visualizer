//! Lightweight type inference: just enough to know which repo function a call
//! reaches and which library object a method is called on.

use super::index::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Unknown,
    /// An instance of a repo class. `exact` when we saw it constructed, so
    /// subclasses cannot be what is really there.
    Inst { class: usize, exact: bool },
    Cls(usize),
    /// One or more repo functions. `certain` is false when it is a guess.
    Func { ids: Vec<usize>, certain: bool },
    Module(ModRef),
    /// Something from outside the repo, as the expression that reaches it:
    /// `httpx.AsyncClient().get`.
    Ext(String),
    Str(String),
    List(Box<Ty>),
    Tuple(Vec<Ty>),
    Union(Vec<Ty>),
    /// FastAPI app or router, identified by where it was constructed.
    Router(usize, usize),
    /// SQLAlchemy Core table.
    Table(String),
    /// SQLAlchemy statement or result, yielding rows of this class.
    Query(Option<usize>),
    TypeVar,
}

impl Ty {
    pub fn elem(self) -> Ty {
        match self {
            Ty::List(t) => *t,
            Ty::Query(Some(c)) => Ty::Inst { class: c, exact: false },
            Ty::Union(v) => union(v.into_iter().map(Ty::elem).collect()),
            _ => Ty::Unknown,
        }
    }
    /// What `with x as y` binds: a generator-based context manager's value.
    pub fn entered(self) -> Ty {
        match self {
            Ty::List(t) => *t,
            t => t,
        }
    }
    pub fn variants(&self) -> Vec<&Ty> {
        match self {
            Ty::Union(v) => v.iter().collect(),
            t => vec![t],
        }
    }
    pub fn known(&self) -> bool {
        !matches!(self, Ty::Unknown)
    }
}

pub fn union(v: Vec<Ty>) -> Ty {
    let mut out: Vec<Ty> = Vec::new();
    for t in v {
        let parts = if let Ty::Union(p) = t { p } else { vec![t] };
        for p in parts {
            if p.known() && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    match out.len() {
        0 => Ty::Unknown,
        1 => out.remove(0),
        _ => Ty::Union(out),
    }
}

#[derive(Debug, Clone, Default)]
pub struct Env {
    pub file: usize,
    pub func: Option<usize>,
    pub vars: HashMap<String, Ty>,
}

/// What an annotation says, beyond the type itself.
#[derive(Default)]
pub struct AnnInfo<'a> {
    pub models: Vec<usize>,
    /// Arguments of `Depends(...)` found inside `Annotated[...]`, with their file.
    pub depends: Vec<(Node<'a>, usize)>,
}

pub struct Infer<'a> {
    pub ix: Index<'a>,
    returns: RefCell<HashMap<usize, Ty>>,
    envs: RefCell<HashMap<usize, Env>>,
    vars: RefCell<HashMap<(usize, String), Ty>>,
    attrs: RefCell<HashMap<(usize, String), Ty>>,
    busy: RefCell<HashSet<String>>,
    depth: Cell<usize>,
    generic_tables: RefCell<HashMap<usize, Vec<String>>>,
}

pub fn last_seg(s: &str) -> &str {
    s.rsplit('.').next().unwrap_or(s)
}

pub fn is_router_ctor(s: &str) -> bool {
    (s.starts_with("fastapi.") || s == "FastAPI" || s == "APIRouter")
        && matches!(last_seg(s), "FastAPI" | "APIRouter")
}

pub fn is_depends(text: &str) -> bool {
    matches!(last_seg(text), "Depends" | "Security")
}

pub fn args<'a>(call: Node<'a>) -> Vec<Node<'a>> {
    call.child_by_field_name("arguments")
        .filter(|a| a.kind() == "argument_list")
        .map(named)
        .unwrap_or_default()
}

impl<'a> Infer<'a> {
    pub fn new(ix: Index<'a>) -> Self {
        Infer {
            ix,
            returns: Default::default(),
            envs: Default::default(),
            vars: Default::default(),
            attrs: Default::default(),
            busy: Default::default(),
            depth: Cell::new(0),
            generic_tables: Default::default(),
        }
    }

    pub fn text(&self, file: usize, n: Node) -> &'a str {
        n.utf8_text(self.ix.files[file].src.as_bytes()).unwrap_or("")
    }

    /// Runs `f` unless the same question is already being answered further up
    /// the stack, or the stack is getting silly.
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

    // ---- names -------------------------------------------------------------

    /// Follows imports until it reaches the defining symbol.
    pub fn find_def(&self, file: usize, name: &str) -> Option<(usize, Sym<'a>)> {
        self.find_def_at(file, name, 0)
    }

    fn find_def_at(&self, file: usize, name: &str, depth: usize) -> Option<(usize, Sym<'a>)> {
        if depth > 12 {
            return None;
        }
        match self.ix.syms[file].get(name) {
            Some(Sym::ImportName { path, name: n }) => {
                if let ModRef::File(m) = self.ix.resolve_module(file, path)
                    && m != file
                    && let Some(d) = self.find_def_at(m, n, depth + 1)
                {
                    return Some(d);
                }
                None
            }
            Some(s) => Some((file, s.clone())),
            None => self.ix.stars[file].iter().find_map(|p| {
                match self.ix.resolve_module(file, p) {
                    ModRef::File(m) if m != file => self.find_def_at(m, name, depth + 1),
                    _ => None,
                }
            }),
        }
    }

    fn mod_path(&self, m: &ModRef) -> String {
        match m {
            ModRef::File(i) => self.ix.files[*i].parts.join("."),
            ModRef::Package(p) | ModRef::External(p) => p.clone(),
        }
    }

    pub fn name_ty(&self, file: usize, name: &str) -> Ty {
        if let Some((m, sym)) = self.find_def(file, name) {
            return match sym {
                Sym::Func(i) => Ty::Func { ids: vec![i], certain: true },
                Sym::Class(c) => Ty::Cls(c),
                Sym::Var { ann, value } => self.var_ty(m, name, ann, value),
                Sym::ImportModule { path, aliased } => self.import_module(m, &path, aliased),
                Sym::ImportName { .. } => Ty::Unknown,
            };
        }
        // An import whose target is a module, or is outside the repo.
        if let Some(Sym::ImportName { path, name: n }) = self.ix.syms[file].get(name) {
            return match self.ix.resolve_module(file, path) {
                ModRef::External(p) => Ty::Ext(format!("{p}.{n}")),
                m => {
                    let full = format!("{}.{}", self.mod_path(&m), n);
                    match self.ix.submodule(full.trim_start_matches('.')) {
                        Some(r) => Ty::Module(r),
                        None => match m {
                            // Re-exported through a chain that ends outside the repo.
                            ModRef::File(i) if i != file => self.name_ty_ext(i, n, 0),
                            _ => Ty::Unknown,
                        },
                    }
                }
            };
        }
        for p in &self.ix.stars[file] {
            if let ModRef::File(m) = self.ix.resolve_module(file, p)
                && m != file
                && self.ix.syms[m].contains_key(name)
            {
                return self.name_ty_ext(m, name, 0);
            }
        }
        Ty::Unknown
    }

    fn name_ty_ext(&self, file: usize, name: &str, depth: usize) -> Ty {
        if depth > 8 {
            return Ty::Unknown;
        }
        match self.ix.syms[file].get(name) {
            Some(Sym::ImportName { path, name: n }) => match self.ix.resolve_module(file, path) {
                ModRef::External(p) => Ty::Ext(format!("{p}.{n}")),
                ModRef::File(m) if m != file => self.name_ty_ext(m, n, depth + 1),
                _ => Ty::Unknown,
            },
            _ => Ty::Unknown,
        }
    }

    fn import_module(&self, file: usize, p: &ImportPath, aliased: bool) -> Ty {
        match self.ix.resolve_module(file, p) {
            ModRef::External(e) => Ty::Ext(if aliased { e } else { p.parts[0].clone() }),
            m if aliased || p.parts.len() == 1 => Ty::Module(m),
            m => {
                let full = self.mod_path(&m);
                let mut parts: Vec<&str> = full.split('.').collect();
                parts.truncate(parts.len() + 1 - p.parts.len());
                Ty::Module(self.ix.exact(&parts.join(".")))
            }
        }
    }

    fn var_ty(&self, file: usize, name: &str, ann: Option<Node<'a>>, value: Option<Node<'a>>) -> Ty {
        let key = (file, name.to_string());
        if let Some(t) = self.vars.borrow().get(&key) {
            return t.clone();
        }
        let t = self.guarded(format!("v{file}:{name}"), Ty::Unknown, || {
            let env = Env { file, ..Default::default() };
            let v = value.map(|v| self.infer(v, &env)).unwrap_or(Ty::Unknown);
            match ann {
                Some(a) if !matches!(v, Ty::Router(..) | Ty::Str(_) | Ty::Table(_)) => {
                    let t = self.ann(a, file, &mut AnnInfo::default());
                    // A constructor call says more than `x: Base = Impl()`.
                    if matches!(v, Ty::Inst { .. }) || !t.known() { v } else { t }
                }
                _ => v,
            }
        });
        self.vars.borrow_mut().insert(key, t.clone());
        t
    }

    // ---- annotations -------------------------------------------------------

    pub fn ann(&self, n: Node<'a>, file: usize, info: &mut AnnInfo<'a>) -> Ty {
        if self.depth.get() > 120 {
            return Ty::Unknown;
        }
        match n.kind() {
            "type" | "parenthesized_expression" => n
                .named_child(0)
                .map(|c| self.ann(c, file, info))
                .unwrap_or(Ty::Unknown),
            "identifier" => {
                let name = self.text(file, n);
                match self.find_def(file, name) {
                    Some((_, Sym::Class(c))) => {
                        push(&mut info.models, c);
                        Ty::Inst { class: c, exact: false }
                    }
                    Some((m, Sym::Var { value: Some(v), .. })) => {
                        if is_typevar(v, &self.ix.files[m]) {
                            return Ty::TypeVar;
                        }
                        let key = format!("a{m}:{name}");
                        self.guarded(key, Ty::Unknown, || self.ann(v, m, info))
                    }
                    Some(_) => Ty::Unknown,
                    None => match self.name_ty(file, name) {
                        Ty::Ext(s) => Ty::Ext(format!("{s}()")),
                        _ if self.is_type_param(file, n, name) => Ty::TypeVar,
                        _ => Ty::Unknown,
                    },
                }
            }
            "attribute" => {
                let (Some(o), Some(a)) =
                    (n.child_by_field_name("object"), n.child_by_field_name("attribute"))
                else {
                    return Ty::Unknown;
                };
                let env = Env { file, ..Default::default() };
                let obj = self.infer(o, &env);
                if let Ty::Module(ModRef::File(m)) = obj {
                    if let Some((_, Sym::Class(c))) = self.find_def(m, self.text(file, a)) {
                        push(&mut info.models, c);
                        return Ty::Inst { class: c, exact: false };
                    }
                    if let Some((m2, Sym::Var { value: Some(v), .. })) =
                        self.find_def(m, self.text(file, a))
                    {
                        return self.guarded(format!("a{m2}:{}", v.start_byte()), Ty::Unknown, || {
                            self.ann(v, m2, info)
                        });
                    }
                }
                match self.infer(n, &env) {
                    Ty::Ext(s) => Ty::Ext(format!("{s}()")),
                    Ty::Cls(c) => {
                        push(&mut info.models, c);
                        Ty::Inst { class: c, exact: false }
                    }
                    _ => Ty::Unknown,
                }
            }
            "generic_type" | "subscript" => {
                let c = named(n);
                let Some(base) = c.first() else { return Ty::Unknown };
                let mut rest: Vec<Node<'a>> = Vec::new();
                for x in &c[1..] {
                    if x.kind() == "type_parameter" || x.kind() == "tuple" {
                        rest.extend(named(*x));
                    } else {
                        rest.push(*x);
                    }
                }
                let name = last_seg(self.text(file, *base));
                match name {
                    "Annotated" => {
                        let t = rest
                            .first()
                            .map(|x| self.ann(*x, file, info))
                            .unwrap_or(Ty::Unknown);
                        for x in rest.iter().skip(1) {
                            let x = if x.kind() == "type" {
                                x.named_child(0).unwrap_or(*x)
                            } else {
                                *x
                            };
                            if x.kind() == "call"
                                && let Some(f) = x.child_by_field_name("function")
                                && is_depends(self.text(file, f))
                            {
                                match self.depends_arg(x, file) {
                                    Some(a) => info.depends.push((a, file)),
                                    // Depends() on a class means "build that class"
                                    None => {
                                        if let Some(first) = rest.first() {
                                            let first = first.named_child(0).unwrap_or(*first);
                                            info.depends.push((first, file));
                                        }
                                    }
                                }
                            }
                        }
                        t
                    }
                    "Optional" | "Required" | "NotRequired" | "Final" | "ClassVar" | "Awaitable"
                    | "Mapped" | "Self" => rest
                        .first()
                        .map(|x| self.ann(*x, file, info))
                        .unwrap_or(Ty::Unknown),
                    "Union" => union(rest.iter().map(|x| self.ann(*x, file, info)).collect()),
                    "list" | "List" | "Sequence" | "Iterable" | "Iterator" | "set" | "Set"
                    | "frozenset" | "FrozenSet" | "Generator" | "AsyncGenerator"
                    | "AsyncIterator" | "AsyncIterable" | "Collection" | "deque"
                    | "AbstractContextManager" | "AbstractAsyncContextManager"
                    | "ContextManager" | "AsyncContextManager" => {
                        let mut t = Ty::Unknown;
                        for (i, x) in rest.iter().enumerate() {
                            let v = self.ann(*x, file, info);
                            if i == 0 {
                                t = v;
                            }
                        }
                        Ty::List(Box::new(t))
                    }
                    "tuple" | "Tuple" => {
                        Ty::Tuple(rest.iter().map(|x| self.ann(*x, file, info)).collect())
                    }
                    "type" | "Type" => match rest.first().map(|x| self.ann(*x, file, info)) {
                        Some(Ty::Inst { class, .. }) => Ty::Cls(class),
                        Some(Ty::TypeVar) => Ty::TypeVar,
                        _ => Ty::Unknown,
                    },
                    "Coroutine" => {
                        rest.iter().map(|x| self.ann(*x, file, info)).last().unwrap_or(Ty::Unknown)
                    }
                    "Literal" => Ty::Unknown,
                    "dict" | "Dict" | "Mapping" | "Callable" | "defaultdict" | "OrderedDict" => {
                        for x in &rest {
                            self.ann(*x, file, info);
                        }
                        Ty::Unknown
                    }
                    _ => {
                        let t = self.ann(*base, file, info);
                        for x in &rest {
                            self.ann(*x, file, info);
                        }
                        t
                    }
                }
            }
            "union_type" => {
                union(named(n).into_iter().map(|x| self.ann(x, file, info)).collect())
            }
            "binary_operator" => {
                let v = ["left", "right"]
                    .iter()
                    .filter_map(|k| n.child_by_field_name(k))
                    .map(|x| self.ann(x, file, info))
                    .collect();
                union(v)
            }
            "list" => {
                for x in named(n) {
                    self.ann(x, file, info);
                }
                Ty::Unknown
            }
            // Forward reference. Resolve every name in it.
            "string" => {
                let mut first = Ty::Unknown;
                let text = self.text(file, n);
                for w in text
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .filter(|w| !w.is_empty())
                {
                    if let Some((_, Sym::Class(c))) = self.find_def(file, w) {
                        push(&mut info.models, c);
                        if !first.known() {
                            first = Ty::Inst { class: c, exact: false };
                        }
                    }
                }
                if text.contains("list[") || text.contains("List[") {
                    first = Ty::List(Box::new(first));
                }
                first
            }
            _ => Ty::Unknown,
        }
    }

    /// PEP 695 type parameter of an enclosing class or function.
    fn is_type_param(&self, file: usize, n: Node<'a>, name: &str) -> bool {
        let mut cur = n.parent();
        while let Some(p) = cur {
            if matches!(p.kind(), "class_definition" | "function_definition")
                && let Some(tp) = p.child_by_field_name("type_parameters")
                && named(tp).iter().any(|t| {
                    self.text(file, *t).split(':').next().unwrap_or("").trim() == name
                })
            {
                return true;
            }
            cur = p.parent();
        }
        false
    }

    pub fn depends_arg(&self, call: Node<'a>, file: usize) -> Option<Node<'a>> {
        args(call).into_iter().find_map(|a| {
            if a.kind() != "keyword_argument" {
                return Some(a);
            }
            let k = a.child_by_field_name("name")?;
            if self.text(file, k) == "dependency" { a.child_by_field_name("value") } else { None }
        })
    }

    /// The value FastAPI injects for `Depends(x)`.
    pub fn provided(&self, dep: Node<'a>, env: &Env) -> Ty {
        match self.infer(dep, env) {
            Ty::Func { ids, .. } => {
                let Some(f) = ids.first() else { return Ty::Unknown };
                let t = self.return_ty(*f);
                if self.ix.funcs[*f].is_generator { t.entered() } else { t }
            }
            Ty::Cls(c) => Ty::Inst { class: c, exact: true },
            Ty::Inst { class, .. } => match self.ix.find_method(class, "__call__") {
                Some(f) => self.return_ty(f),
                None => Ty::Unknown,
            },
            Ty::Ext(s) => Ty::Ext(format!("{s}()")),
            _ => Ty::Unknown,
        }
    }

    pub fn param_ty(&self, func: usize, i: usize) -> Ty {
        let f = &self.ix.funcs[func];
        let p = &f.params[i];
        if i == 0
            && let Some(c) = f.class
            && !f.is_static
        {
            let is_cls = p.name == "cls";
            return if is_cls { Ty::Cls(c) } else { Ty::Inst { class: c, exact: false } };
        }
        let mut info = AnnInfo::default();
        let t = p.ann.map(|a| self.ann(a, f.file, &mut info)).unwrap_or(Ty::Unknown);
        let env = Env { file: f.file, func: f.parent, ..Default::default() };
        let dep = info.depends.first().copied().or_else(|| {
            let d = p.default?;
            if d.kind() == "call"
                && is_depends(self.text(f.file, d.child_by_field_name("function")?))
            {
                Some((self.depends_arg(d, f.file)?, f.file))
            } else {
                None
            }
        });
        let Some((d, file)) = dep else { return t };
        let given = self.provided(d, &Env { file, ..env });
        match (&t, &given) {
            (Ty::Unknown | Ty::TypeVar, _) => given,
            // The provider's body may show a concrete implementation of the
            // abstract type that was asked for.
            (Ty::Inst { class: a, .. }, Ty::Inst { class: b, .. })
                if self.ix.descendants(*a).contains(b) =>
            {
                given
            }
            (Ty::Inst { class: a, .. }, _) => {
                if let Ty::Func { ids, .. } = self.infer(d, &Env { file, ..Default::default() })
                    && let Some(id) = ids.first()
                    && let Ty::Inst { class: b, exact } = self.body_return(*id).entered()
                    && (b == *a || self.ix.descendants(*a).contains(&b))
                {
                    return Ty::Inst { class: b, exact };
                }
                t
            }
            _ => t,
        }
    }

    pub fn param_env(&self, func: usize) -> Env {
        let f = &self.ix.funcs[func];
        let mut env = match f.parent {
            Some(p) => self.fn_env(p),
            None => Env::default(),
        };
        env.file = f.file;
        env.func = Some(func);
        for i in 0..f.params.len() {
            let t = self.param_ty(func, i);
            env.vars.insert(f.params[i].name.clone(), t);
        }
        for (name, id) in &f.nested {
            env.vars
                .insert(name.clone(), Ty::Func { ids: vec![*id], certain: true });
        }
        env
    }

    /// Variables at the end of a function: good enough for what its nested
    /// functions close over.
    pub fn fn_env(&self, func: usize) -> Env {
        if let Some(e) = self.envs.borrow().get(&func) {
            return e.clone();
        }
        let file = self.ix.funcs[func].file;
        let fallback = Env { file, func: Some(func), ..Default::default() };
        let env = self.guarded(format!("e{func}"), fallback, || {
            let mut env = self.param_env(func);
            if let Some(b) = self.ix.funcs[func].node.child_by_field_name("body") {
                self.bind_all(b, &mut env, &mut Vec::new(), &mut Vec::new());
            }
            env
        });
        self.envs.borrow_mut().insert(func, env.clone());
        env
    }

    /// Walks statements purely for their bindings and returned types.
    pub fn bind_all(&self, n: Node<'a>, env: &mut Env, rets: &mut Vec<Ty>, yields: &mut Vec<Ty>) {
        match n.kind() {
            "function_definition" | "class_definition" | "lambda" => return,
            "return_statement" => {
                if let Some(c) = n.named_child(0) {
                    rets.push(self.infer(c, env));
                }
            }
            "yield" => {
                if let Some(c) = n.named_child(0) {
                    yields.push(self.infer(c, env));
                }
            }
            _ => {}
        }
        self.bind(n, env);
        for c in named(n) {
            self.bind_all(c, env, rets, yields);
        }
    }

    /// If `n` introduces variables, add them to `env`.
    pub fn bind(&self, n: Node<'a>, env: &mut Env) {
        match n.kind() {
            "assignment" => {
                let Some(l) = n.child_by_field_name("left") else { return };
                let v = n
                    .child_by_field_name("right")
                    .map(|r| self.infer(r, env))
                    .unwrap_or(Ty::Unknown);
                let t = match n.child_by_field_name("type") {
                    Some(a) if !matches!(v, Ty::Inst { .. } | Ty::Str(_) | Ty::Router(..)) => {
                        let t = self.ann(a, env.file, &mut AnnInfo::default());
                        if t.known() { t } else { v }
                    }
                    _ => v,
                };
                self.assign(l, t, env);
            }
            "augmented_assignment" => {
                if let (Some(l), Some(r)) =
                    (n.child_by_field_name("left"), n.child_by_field_name("right"))
                    && l.kind() == "identifier"
                {
                    let name = self.text(env.file, l);
                    if let Some(Ty::Str(a)) = env.vars.get(name).cloned()
                        && let Ty::Str(b) = self.infer(r, env)
                    {
                        env.vars.insert(name.to_string(), Ty::Str(format!("{a} {b}")));
                    }
                }
            }
            "named_expression" => {
                if let (Some(l), Some(r)) =
                    (n.child_by_field_name("name"), n.child_by_field_name("value"))
                {
                    let t = self.infer(r, env);
                    self.assign(l, t, env);
                }
            }
            "for_statement" | "for_in_clause" => {
                if let (Some(l), Some(r)) =
                    (n.child_by_field_name("left"), n.child_by_field_name("right"))
                {
                    let t = self.infer(r, env).elem();
                    self.assign(l, t, env);
                }
            }
            "with_item" => {
                if let Some(v) = n.child_by_field_name("value")
                    && v.kind() == "as_pattern"
                    && let Some(e) = v.named_child(0)
                    && let Some(a) = v.child_by_field_name("alias")
                {
                    let t = self.infer(e, env).entered();
                    let target = a.named_child(0).unwrap_or(a);
                    self.assign(target, t, env);
                }
            }
            _ => {}
        }
    }

    fn assign(&self, l: Node<'a>, t: Ty, env: &mut Env) {
        match l.kind() {
            "identifier" => {
                let name = self.text(env.file, l).to_string();
                // `x = None` or an untypeable reassignment should not forget
                // what we knew.
                if t.known() || !env.vars.contains_key(&name) {
                    env.vars.insert(name, t);
                }
            }
            "pattern_list" | "tuple_pattern" | "list_pattern" => {
                let targets = named(l);
                match t {
                    Ty::Tuple(v) if v.len() == targets.len() => {
                        for (x, t) in targets.into_iter().zip(v) {
                            self.assign(x, t, env);
                        }
                    }
                    t => {
                        let e = t.elem();
                        for x in targets {
                            self.assign(x, e.clone(), env);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn body_return(&self, func: usize) -> Ty {
        self.guarded(format!("b{func}"), Ty::Unknown, || {
            let mut env = self.param_env(func);
            let (mut r, mut y) = (Vec::new(), Vec::new());
            if let Some(b) = self.ix.funcs[func].node.child_by_field_name("body") {
                self.bind_all(b, &mut env, &mut r, &mut y);
            }
            if y.is_empty() { union(r) } else { Ty::List(Box::new(union(y))) }
        })
    }

    pub fn return_ty(&self, func: usize) -> Ty {
        if let Some(t) = self.returns.borrow().get(&func) {
            return t.clone();
        }
        let t = self.guarded(format!("r{func}"), Ty::Unknown, || {
            let f = &self.ix.funcs[func];
            let t = f
                .node
                .child_by_field_name("return_type")
                .map(|a| self.ann(a, f.file, &mut AnnInfo::default()))
                .unwrap_or(Ty::Unknown);
            let vague = match &t {
                Ty::Unknown | Ty::TypeVar => true,
                Ty::Ext(s) => is_router_ctor(s.trim_end_matches("()")) || s.contains("Any"),
                _ => false,
            };
            if !vague {
                return t;
            }
            let b = self.body_return(func);
            if b.known() { b } else { t }
        });
        self.returns.borrow_mut().insert(func, t.clone());
        t
    }

    // ---- attributes --------------------------------------------------------

    /// The functions a method call may reach on an instance of `class`.
    pub fn dispatch(&self, class: usize, exact: bool, name: &str) -> Option<Ty> {
        let base = self.ix.find_method(class, name);
        if exact && let Some(b) = base {
            return Some(Ty::Func { ids: vec![b], certain: true });
        }
        let mut ids: Vec<usize> = Vec::new();
        for d in self.ix.descendants(class) {
            if let Some(m) = self.ix.classes[d].methods.get(name)
                && !self.ix.funcs[*m].is_abstract
                && !ids.contains(m)
            {
                ids.push(*m);
            }
        }
        if let Some(b) = base
            && (ids.is_empty() || !self.ix.funcs[b].is_abstract)
        {
            ids.insert(0, b);
        }
        if ids.is_empty() {
            return None;
        }
        let certain = ids.len() == 1;
        Some(Ty::Func { ids, certain })
    }

    pub fn class_attr(&self, class: usize, name: &str) -> Ty {
        let key = (class, name.to_string());
        if let Some(t) = self.attrs.borrow().get(&key) {
            return t.clone();
        }
        let t = self.guarded(format!("c{class}:{name}"), Ty::Unknown, || {
            for k in self.ix.mro(class) {
                let c = &self.ix.classes[k];
                for a in c.attrs.iter().chain(&c.self_attrs).filter(|a| a.name == name) {
                    let mut env = match a.func {
                        Some(f) => self.param_env(f),
                        None => Env { file: c.file, ..Default::default() },
                    };
                    if let (Some(f), Some(v)) = (a.func, a.value)
                        && v.kind() == "identifier"
                        && !env.vars.contains_key(self.text(c.file, v))
                    {
                        env = self.fn_env(f);
                    }
                    let v = a.value.map(|v| self.infer(v, &env)).unwrap_or(Ty::Unknown);
                    let t = match a.ann {
                        Some(n) if !matches!(v, Ty::Str(_) | Ty::Router(..)) => {
                            let t = self.ann(n, c.file, &mut AnnInfo::default());
                            let better = matches!(v, Ty::Inst { .. });
                            if t.known() && !better { t } else { v }
                        }
                        _ => v,
                    };
                    if t.known() {
                        return t;
                    }
                }
            }
            Ty::Unknown
        });
        self.attrs.borrow_mut().insert(key, t.clone());
        t
    }

    pub fn attr(&self, obj: &Ty, name: &str) -> Ty {
        match obj {
            Ty::Module(m) => {
                if let ModRef::File(i) = m {
                    let t = self.name_ty(*i, name);
                    if t.known() || self.ix.syms[*i].contains_key(name) {
                        return t;
                    }
                }
                let full = format!("{}.{}", self.mod_path(m), name);
                match self.ix.submodule(full.trim_start_matches('.')) {
                    Some(r) => Ty::Module(r),
                    None => Ty::Unknown,
                }
            }
            Ty::Inst { class, exact } => {
                if let Some(t) = self.dispatch(*class, *exact, name) {
                    if let Ty::Func { ids, .. } = &t
                        && self.ix.funcs[ids[0]].is_property
                    {
                        return self.return_ty(ids[0]);
                    }
                    return t;
                }
                self.class_attr(*class, name)
            }
            Ty::Cls(c) => {
                if let Some(m) = self.ix.find_method(*c, name) {
                    return Ty::Func { ids: vec![m], certain: true };
                }
                if name == "__table__"
                    && let Some(t) = &self.ix.classes[*c].table
                {
                    return Ty::Table(t.clone());
                }
                if self.ix.classes[*c].kind == crate::ir::ClassKind::Enum {
                    return Ty::Inst { class: *c, exact: true };
                }
                self.class_attr(*c, name)
            }
            Ty::Ext(s) => {
                // Anything stashed on app.state is the app's own object.
                if s.len() > 200 || name == "state" || s.contains(".state") {
                    Ty::Unknown
                } else {
                    Ty::Ext(format!("{s}.{name}"))
                }
            }
            Ty::Table(t) if matches!(name, "c" | "columns") => Ty::Table(t.clone()),
            Ty::Union(v) => union(v.iter().map(|t| self.attr(t, name)).collect()),
            _ => Ty::Unknown,
        }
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
                self.name_ty(env.file, name)
            }
            "attribute" => {
                let (Some(o), Some(a)) =
                    (n.child_by_field_name("object"), n.child_by_field_name("attribute"))
                else {
                    return Ty::Unknown;
                };
                let obj = self.infer(o, env);
                self.attr(&obj, self.text(env.file, a))
            }
            "await" | "parenthesized_expression" | "as_pattern" => n
                .named_child(0)
                .map(|c| self.infer(c, env))
                .unwrap_or(Ty::Unknown),
            "call" => self.infer_call(n, env),
            "string" | "concatenated_string" => Ty::Str(self.const_str(n, env)),
            "conditional_expression" => {
                let c = named(n);
                let v = [0, 2]
                    .iter()
                    .filter_map(|i| c.get(*i))
                    .map(|x| self.infer(*x, env))
                    .collect();
                union(v)
            }
            "boolean_operator" => {
                let v = ["left", "right"]
                    .iter()
                    .filter_map(|k| n.child_by_field_name(k))
                    .map(|x| self.infer(x, env))
                    .collect();
                union(v)
            }
            "binary_operator" => {
                let l = n.child_by_field_name("left").map(|x| self.infer(x, env));
                let r = n.child_by_field_name("right").map(|x| self.infer(x, env));
                match (l, r) {
                    (Some(Ty::Str(a)), Some(Ty::Str(b))) => Ty::Str(format!("{a}{b}")),
                    (Some(Ty::Str(a)), _) => Ty::Str(a),
                    (Some(t), _) => t,
                    _ => Ty::Unknown,
                }
            }
            "list" | "set" => {
                let v = named(n).into_iter().take(20).map(|x| self.infer(x, env)).collect();
                Ty::List(Box::new(union(v)))
            }
            "tuple" | "expression_list" => Ty::Tuple(
                named(n).into_iter().take(20).map(|x| self.infer(x, env)).collect(),
            ),
            "list_comprehension" | "set_comprehension" | "generator_expression" => {
                let mut e = env.clone();
                for c in named(n) {
                    self.bind(c, &mut e);
                }
                let t = n
                    .child_by_field_name("body")
                    .map(|b| self.infer(b, &e))
                    .unwrap_or(Ty::Unknown);
                Ty::List(Box::new(t))
            }
            "named_expression" => n
                .child_by_field_name("value")
                .map(|v| self.infer(v, env))
                .unwrap_or(Ty::Unknown),
            "subscript" => {
                let Some(v) = n.child_by_field_name("value") else { return Ty::Unknown };
                match self.infer(v, env) {
                    Ty::List(t) => *t,
                    Ty::Cls(c) => Ty::Cls(c),
                    Ty::Tuple(v) => union(v),
                    Ty::Ext(s) if s.len() < 200 => {
                        // Mongo-style `client["db"]["users"]` reads like attributes.
                        let key = n
                            .child_by_field_name("subscript")
                            .map(|k| self.const_str(k, env))
                            .unwrap_or_default();
                        Ty::Ext(format!("{s}.{}", key.replace('.', "·")))
                    }
                    _ => Ty::Unknown,
                }
            }
            _ => Ty::Unknown,
        }
    }

    fn infer_call(&self, n: Node<'a>, env: &Env) -> Ty {
        let Some(f) = n.child_by_field_name("function") else { return Ty::Unknown };
        let ft = self.infer(f, env);
        let a = args(n);
        let method = f
            .child_by_field_name("attribute")
            .map(|x| self.text(env.file, x))
            .unwrap_or("");
        let first = || a.first().map(|x| self.infer(*x, env)).unwrap_or(Ty::Unknown);
        match ft {
            Ty::Func { ids, .. } => {
                let Some(id) = ids.first() else { return Ty::Unknown };
                union(ids.iter().take(4).map(|i| self.return_ty(*i)).collect::<Vec<_>>())
                    .pipe(|t| if self.ix.funcs[*id].is_property { Ty::Unknown } else { t })
            }
            Ty::Cls(c) => {
                if self.ix.has_ext_base(c, is_router_ctor) {
                    Ty::Router(env.file, n.start_byte())
                } else {
                    Ty::Inst { class: c, exact: true }
                }
            }
            Ty::Inst { class, .. } => match self.ix.find_method(class, "__call__") {
                Some(m) => self.return_ty(m),
                None => Ty::Unknown,
            },
            Ty::Ext(s) => {
                if is_router_ctor(&s) {
                    return Ty::Router(env.file, n.start_byte());
                }
                let last = last_seg(&s);
                if is_sqlalchemy(&s) {
                    match last {
                        "select" | "insert" | "update" | "delete" | "query" => {
                            return Ty::Query(a.iter().find_map(|x| self.orm_class(*x, env)));
                        }
                        "Table" => {
                            if let Ty::Str(t) = first() {
                                return Ty::Table(t);
                            }
                        }
                        "get" | "get_one" | "merge" => {
                            if let Some(c) = a.first().and_then(|x| self.orm_class(*x, env)) {
                                return Ty::Inst { class: c, exact: false };
                            }
                        }
                        "exec" | "execute" | "scalars" | "stream" | "stream_scalars" => {
                            if let Ty::Query(q) = first() {
                                return Ty::Query(q);
                            }
                        }
                        "scalar" => {
                            if let Ty::Query(Some(c)) = first() {
                                return Ty::Inst { class: c, exact: false };
                            }
                        }
                        "text" => return first(),
                        _ => {}
                    }
                }
                if matches!(last, "get_collection" | "get_database" | "collection")
                    && let Some(x) = a.first()
                {
                    let base = &s[..s.len() - last.len() - 1];
                    let key = self.const_str(*x, env).replace('.', "·");
                    return Ty::Ext(format!("{base}.{key}"));
                }
                if last == "get_default_database" {
                    let base = &s[..s.len() - last.len() - 1];
                    return Ty::Ext(format!("{base}.default"));
                }
                if last == "Depends"
                    && let Some(x) = a.first()
                {
                    return self.provided(*x, env);
                }
                if last == "cast" && s.starts_with("typing") && let Some(x) = a.first() {
                    return self.ann(*x, env.file, &mut AnnInfo::default());
                }
                Ty::Ext(format!("{s}()"))
            }
            _ => {
                let Some(o) = f.child_by_field_name("object") else { return Ty::Unknown };
                match self.infer(o, env) {
                    Ty::Inst { class, .. }
                        if matches!(method, "copy" | "model_copy" | "__enter__" | "__aenter__") =>
                    {
                        Ty::Inst { class, exact: false }
                    }
                    Ty::Cls(c) if is_validator(method) => Ty::Inst { class: c, exact: true },
                    Ty::Query(q) => match (method, q) {
                        (
                            "first" | "one" | "one_or_none" | "scalar" | "scalar_one"
                            | "scalar_one_or_none" | "get" | "fetchone",
                            Some(c),
                        ) => Ty::Inst { class: c, exact: false },
                        ("all" | "fetchall" | "unique_all" | "fetchmany", Some(c)) => {
                            Ty::List(Box::new(Ty::Inst { class: c, exact: false }))
                        }
                        (_, q) => Ty::Query(q),
                    },
                    Ty::Table(_) if matches!(method, "select" | "insert" | "update" | "delete") => {
                        Ty::Query(None)
                    }
                    Ty::Str(s) => match method {
                        "format" | "strip" | "lstrip" | "rstrip" | "replace" => Ty::Str(s),
                        _ => Ty::Unknown,
                    },
                    Ty::Unknown => match first() {
                        Ty::Query(q) => Ty::Query(q),
                        Ty::Cls(c) if method == "query" && self.ix.classes[c].table.is_some() => {
                            Ty::Query(Some(c))
                        }
                        Ty::Cls(c) if method == "get" && self.ix.classes[c].table.is_some() => {
                            Ty::Inst { class: c, exact: false }
                        }
                        _ => Ty::Unknown,
                    },
                    _ => Ty::Unknown,
                }
            }
        }
    }

    /// The mapped class an expression such as `User` or `User.id` belongs to.
    pub fn orm_class(&self, n: Node<'a>, env: &Env) -> Option<usize> {
        match n.kind() {
            "identifier" => match self.infer(n, env) {
                Ty::Cls(c) if self.ix.classes[c].table.is_some() => Some(c),
                _ => None,
            },
            "attribute" => match self.infer(n, env) {
                Ty::Cls(c) if self.ix.classes[c].table.is_some() => Some(c),
                _ => self.orm_class(n.child_by_field_name("object")?, env),
            },
            _ => None,
        }
    }

    /// Text of a string expression, with anything dynamic left as `{expr}`.
    pub fn const_str(&self, n: Node<'a>, env: &Env) -> String {
        let dynamic = || {
            let t = self.text(env.file, n);
            let t: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{{{t}}}")
        };
        match n.kind() {
            "string" => {
                let mut out = String::new();
                let mut c = n.walk();
                for part in n.children(&mut c) {
                    match part.kind() {
                        "string_content" => out.push_str(self.text(env.file, part)),
                        "interpolation" => {
                            if let Some(e) = part.named_child(0) {
                                out.push_str(&self.const_str(e, env));
                            }
                        }
                        _ => {}
                    }
                }
                out
            }
            "concatenated_string" => {
                named(n).into_iter().map(|c| self.const_str(c, env)).collect()
            }
            "parenthesized_expression" => n
                .named_child(0)
                .map(|c| self.const_str(c, env))
                .unwrap_or_default(),
            "integer" | "float" => self.text(env.file, n).to_string(),
            "identifier" | "attribute" | "binary_operator" | "call" => match self.infer(n, env) {
                Ty::Str(s) => s,
                _ => dynamic(),
            },
            _ => dynamic(),
        }
    }

    /// Tables a generic repository class may be bound to, from its subclasses'
    /// type arguments: `class UserRepo(BaseRepo[User])`.
    pub fn generic_tables(&self, class: usize) -> Vec<String> {
        if let Some(t) = self.generic_tables.borrow().get(&class) {
            return t.clone();
        }
        let mut out: Vec<String> = Vec::new();
        for k in std::iter::once(class).chain(self.ix.descendants(class)) {
            let c = &self.ix.classes[k];
            let env = Env { file: c.file, ..Default::default() };
            for b in &c.bases {
                if !matches!(b.kind(), "subscript" | "generic_type") {
                    continue;
                }
                for x in named(*b).into_iter().skip(1) {
                    if let Some(t) = self.orm_class(x, &env)
                        && let Some(t) = &self.ix.classes[t].table
                        && !out.contains(t)
                    {
                        out.push(t.clone());
                    }
                }
            }
        }
        self.generic_tables.borrow_mut().insert(class, out.clone());
        out
    }
}

trait Pipe: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}
impl Pipe for Ty {}

pub fn is_sqlalchemy(s: &str) -> bool {
    s.starts_with("sqlalchemy") || s.starts_with("sqlmodel") || s.starts_with("flask_sqlalchemy")
}

pub fn is_validator(m: &str) -> bool {
    matches!(
        m,
        "model_validate" | "model_validate_json" | "model_construct" | "parse_obj" | "parse_raw"
            | "from_orm" | "construct"
    )
}

fn push(v: &mut Vec<usize>, c: usize) {
    if !v.contains(&c) {
        v.push(c);
    }
}

fn is_typevar(v: Node, f: &PyFile) -> bool {
    v.kind() == "call"
        && v.child_by_field_name("function")
            .is_some_and(|x| last_seg(f.text(x)) == "TypeVar")
}
