//! Symbol table: crates, modules and items in the repo's Rust code, and how
//! paths resolve between them.

pub use crate::lang::named;
use std::collections::HashMap;
use tree_sitter::{Node, Tree};

pub struct RsFile {
    pub path: String,
    pub src: String,
    pub tree: Tree,
    /// Parsed macro contents, by where the macro's tokens start.
    pub macros: Vec<(usize, Tree)>,
}

impl RsFile {
    pub fn text(&self, n: Node) -> &str {
        self.src.get(n.byte_range()).unwrap_or("")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Def {
    Fn(usize),
    Type(usize),
    Mod(usize),
    Const(usize),
    /// A variant of an enum.
    Variant(usize, String),
    /// Something a type has that we cannot see: derived or inherited.
    Member(usize, String),
    /// Diesel table.
    Table(String),
    /// What SeaORM derives next to a `Model`: `Entity`, `ActiveModel`, ...
    Sea { table: String, name: String },
    /// From outside the repo.
    Ext(String),
}

pub struct Module<'a> {
    pub krate: usize,
    pub path: Vec<String>,
    pub items: HashMap<String, Def>,
    pub uses: HashMap<String, Vec<String>>,
    pub globs: Vec<Vec<String>>,
    /// SeaORM table described by this module's `Model`.
    pub sea: Option<String>,
    _node: std::marker::PhantomData<&'a ()>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shape {
    Struct,
    Enum,
    Trait,
    Alias,
}

pub struct TypeInfo<'a> {
    pub id: String,
    pub name: String,
    pub file: usize,
    pub module: usize,
    pub node: Node<'a>,
    pub shape: Shape,
    pub params: Vec<String>,
    pub fields: Vec<(String, Node<'a>)>,
    /// Name and payload types.
    pub variants: Vec<(String, Vec<Node<'a>>)>,
    /// Inherent and trait methods alike.
    pub methods: HashMap<String, Vec<usize>>,
    pub attrs: Vec<Node<'a>>,
    /// Repo traits it implements; for a trait, the types that implement it.
    pub traits: Vec<usize>,
    pub implementors: Vec<usize>,
    /// Other traits it implements, by name, and where.
    pub ext_traits: HashMap<String, Vec<usize>>,
    /// `type Target = X` of its Deref impl, or the aliased type.
    pub target: Option<(usize, Node<'a>)>,
}

pub struct FnInfo<'a> {
    pub id: String,
    pub label: String,
    pub name: String,
    pub file: usize,
    pub module: usize,
    pub owner: Option<usize>,
    /// The impl or trait block it is in.
    pub block: Option<Node<'a>>,
    pub node: Node<'a>,
    pub params: Vec<(Node<'a>, Node<'a>)>,
    pub has_self: bool,
    pub ret: Option<Node<'a>>,
    pub attrs: Vec<Node<'a>>,
    pub has_body: bool,
}

pub struct ConstInfo<'a> {
    pub file: usize,
    pub module: usize,
    pub ty: Option<Node<'a>>,
    pub value: Option<Node<'a>>,
}

pub struct Index<'a> {
    pub files: &'a [RsFile],
    pub modules: Vec<Module<'a>>,
    pub file_module: Vec<usize>,
    pub types: Vec<TypeInfo<'a>>,
    pub funcs: Vec<FnInfo<'a>>,
    pub consts: Vec<ConstInfo<'a>>,
    /// Methods repo traits add to types from outside: name -> (function, type name).
    pub extensions: HashMap<String, Vec<(usize, String)>>,
    pub methods_by_name: HashMap<String, Vec<usize>>,
    pub tables: HashMap<String, ()>,
    crates: HashMap<String, usize>,
    by_path: HashMap<(usize, Vec<String>), usize>,
    ids: HashMap<String, usize>,
    impls: Vec<(usize, usize, Node<'a>)>,
}

pub fn field<'a>(n: Node<'a>, name: &str) -> Option<Node<'a>> {
    n.child_by_field_name(name)
}

/// `a::b::<T>::c` as ["a", "b", "c"].
pub fn path_of(f: &RsFile, n: Node, out: &mut Vec<String>) {
    match n.kind() {
        "scoped_identifier" | "scoped_type_identifier" => {
            if let Some(p) = n.child_by_field_name("path") {
                path_of(f, p, out);
            }
            if let Some(x) = n.child_by_field_name("name") {
                out.push(f.text(x).to_string());
            }
        }
        "generic_type" => {
            if let Some(t) = n.child_by_field_name("type") {
                path_of(f, t, out);
            }
        }
        "generic_function" => {
            if let Some(t) = n.child_by_field_name("function") {
                path_of(f, t, out);
            }
        }
        // `<T as Trait>::f`
        "bracketed_type" => {
            if let Some(t) = n.named_child(0) {
                let t = t.child_by_field_name("type").unwrap_or(t);
                path_of(f, t, out);
            }
        }
        _ => out.push(f.text(n).to_string()),
    }
}

pub fn path(f: &RsFile, n: Node) -> Vec<String> {
    let mut v = Vec::new();
    path_of(f, n, &mut v);
    v
}

/// The attributes right above an item.
pub fn attrs_of<'a>(n: Node<'a>) -> Vec<Node<'a>> {
    let mut out = Vec::new();
    let mut cur = n.prev_named_sibling();
    while let Some(p) = cur {
        match p.kind() {
            "attribute_item" => out.extend(p.named_child(0)),
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        cur = p.prev_named_sibling();
    }
    out.reverse();
    out
}

/// `get` in `#[get("/x")]` and `#[rocket::get("/x")]`.
pub fn attr_name<'f>(f: &'f RsFile, a: Node) -> &'f str {
    let t = a.named_child(0).map(|p| f.text(p)).unwrap_or("");
    t.rsplit("::").next().unwrap_or(t)
}

pub fn attr_args<'f>(f: &'f RsFile, a: Node) -> &'f str {
    a.child_by_field_name("arguments").map(|x| f.text(x)).unwrap_or("")
}

/// `x` in `(table_name = x)` or `(table_name = "x")`.
pub fn attr_value(args: &str, key: &str) -> Option<String> {
    let at = args.find(key)?;
    let rest = args[at + key.len()..].trim_start().strip_prefix('=')?.trim_start();
    let v: String = rest
        .trim_start_matches('"')
        .chars()
        .take_while(|c| c.is_alphanumeric() || "_:.".contains(*c))
        .collect();
    let v = v.rsplit("::").next().unwrap_or("").to_string();
    (!v.is_empty()).then_some(v)
}

fn is_test(f: &RsFile, attrs: &[Node]) -> bool {
    attrs.iter().any(|a| {
        let name = attr_name(f, *a);
        (name == "cfg" && attr_args(f, *a).replace(' ', "").starts_with("(test"))
            || name == "test" || name == "bench"
    })
}

impl<'a> Index<'a> {
    /// `crates`: directory and name of every package, longest directory first.
    pub fn build(files: &'a [RsFile], crates: &[(String, String)]) -> Self {
        let mut ix = Index {
            files,
            modules: Vec::new(),
            file_module: Vec::new(),
            types: Vec::new(),
            funcs: Vec::new(),
            consts: Vec::new(),
            extensions: HashMap::new(),
            methods_by_name: HashMap::new(),
            tables: HashMap::new(),
            crates: HashMap::new(),
            by_path: HashMap::new(),
            ids: HashMap::new(),
            impls: Vec::new(),
        };
        for (i, (_, name)) in crates.iter().enumerate() {
            let m = ix.module(i, Vec::new());
            ix.crates.insert(name.replace('-', "_"), m);
        }
        for f in files {
            let home = crates.iter().position(|(d, _)| {
                d.is_empty() || f.path.starts_with(&format!("{d}/"))
            });
            let krate = home.unwrap_or(crates.len());
            let dir = home.map(|h| crates[h].0.as_str()).unwrap_or("");
            let rel = f.path[dir.len()..].trim_start_matches('/');
            let rel = rel.strip_prefix("src/").unwrap_or(rel);
            let mut segs: Vec<String> =
                rel.trim_end_matches(".rs").split('/').map(str::to_string).collect();
            if matches!(segs.last().map(String::as_str), Some("mod" | "lib" | "main")) {
                segs.pop();
            }
            let m = ix.module(krate, segs);
            ix.file_module.push(m);
        }
        for (i, f) in files.iter().enumerate() {
            let m = ix.file_module[i];
            ix.scan(i, f.tree.root_node(), m, "");
        }
        ix.link();
        for (i, f) in ix.funcs.iter().enumerate() {
            if f.owner.is_some() && f.has_self {
                ix.methods_by_name.entry(f.name.clone()).or_default().push(i);
            }
        }
        ix
    }

    /// The module at a path, made along with its parents if new.
    fn module(&mut self, krate: usize, path: Vec<String>) -> usize {
        if let Some(m) = self.by_path.get(&(krate, path.clone())) {
            return *m;
        }
        let m = self.modules.len();
        self.modules.push(Module {
            krate,
            path: path.clone(),
            items: HashMap::new(),
            uses: HashMap::new(),
            globs: Vec::new(),
            sea: None,
            _node: std::marker::PhantomData,
        });
        self.by_path.insert((krate, path.clone()), m);
        if let Some((last, parent)) = path.split_last() {
            let p = self.module(krate, parent.to_vec());
            self.modules[p].items.entry(last.clone()).or_insert(Def::Mod(m));
        }
        m
    }

    fn unique(&mut self, id: String) -> String {
        let n = self.ids.entry(id.clone()).or_insert(0);
        *n += 1;
        if *n == 1 { id } else { format!("{id}#{n}") }
    }

    fn scan(&mut self, file: usize, n: Node<'a>, m: usize, qual: &str) {
        let f = &self.files[file];
        for c in named(n) {
            let attrs = attrs_of(c);
            if is_test(f, &attrs) {
                continue;
            }
            let name = field(c, "name").map(|x| f.text(x).to_string()).unwrap_or_default();
            match c.kind() {
                "use_declaration" => {
                    if let Some(a) = field(c, "argument") {
                        self.add_use(file, a, Vec::new(), m);
                    }
                }
                "mod_item" => {
                    let mut path = self.modules[m].path.clone();
                    path.push(name.clone());
                    let krate = self.modules[m].krate;
                    // `mod x;` just names a file that has its own turn
                    if let Some(b) = field(c, "body") {
                        let inner = self.module(krate, path);
                        self.scan(file, b, inner, &format!("{qual}{name}::"));
                    }
                }
                "function_item" => {
                    let i = self.add_fn(file, c, m, qual, None, None, attrs);
                    self.modules[m].items.insert(name, Def::Fn(i));
                }
                "struct_item" | "enum_item" | "trait_item" | "type_item" | "union_item" => {
                    self.add_type(file, c, m, qual, attrs);
                }
                "const_item" | "static_item" => {
                    let i = self.consts.len();
                    self.consts.push(ConstInfo {
                        file,
                        module: m,
                        ty: field(c, "type"),
                        value: field(c, "value"),
                    });
                    self.modules[m].items.insert(name, Def::Const(i));
                }
                "impl_item" => self.impls.push((file, m, c)),
                "macro_invocation" => self.item_macro(file, c, m),
                "expression_statement" => {
                    if let Some(x) = c.named_child(0).filter(|x| x.kind() == "macro_invocation") {
                        self.item_macro(file, x, m);
                    }
                }
                _ => {}
            }
        }
    }

    /// `diesel::table! { users (id) { ... } }`
    fn item_macro(&mut self, file: usize, n: Node<'a>, m: usize) {
        let f = &self.files[file];
        if super::macros::name(&f.src, n) != "table" {
            return;
        }
        let Some(tt) = super::macros::tokens(n) else { return };
        // the last identifier before the key or the columns, past any `use`s
        let mut last = None;
        let mut seen_use = false;
        for c in named(tt) {
            match c.kind() {
                "identifier" => last = Some(f.text(c).to_string()),
                "token_tree" if f.text(c).starts_with('(') || f.text(c).starts_with('{') => {
                    if last.is_some() && !seen_use {
                        break;
                    }
                    if last.is_some() && f.text(c).starts_with('(') {
                        break;
                    }
                    seen_use = false;
                }
                "use" => seen_use = true,
                _ => {}
            }
        }
        if let Some(t) = last {
            self.tables.insert(t.clone(), ());
            self.modules[m].items.insert(t.clone(), Def::Table(t));
        }
    }

    fn add_use(&mut self, file: usize, n: Node<'a>, mut prefix: Vec<String>, m: usize) {
        let f = &self.files[file];
        match n.kind() {
            "scoped_use_list" => {
                if let Some(p) = field(n, "path") {
                    path_of(f, p, &mut prefix);
                }
                if let Some(l) = field(n, "list") {
                    self.add_use(file, l, prefix, m);
                }
            }
            "use_list" => {
                for c in named(n) {
                    self.add_use(file, c, prefix.clone(), m);
                }
            }
            "use_as_clause" => {
                if let (Some(p), Some(a)) = (field(n, "path"), field(n, "alias")) {
                    path_of(f, p, &mut prefix);
                    let name = f.text(a).to_string();
                    self.modules[m].uses.entry(name).or_insert(prefix);
                }
            }
            "use_wildcard" => {
                if let Some(p) = n.named_child(0) {
                    path_of(f, p, &mut prefix);
                }
                self.modules[m].globs.push(prefix);
            }
            _ => {
                let mut full = prefix.clone();
                path_of(f, n, &mut full);
                // `use a::{self, b}`
                if full.last().is_some_and(|l| l == "self") {
                    full.pop();
                }
                if let Some(name) = full.last().cloned() {
                    self.modules[m].uses.entry(name).or_insert(full);
                }
            }
        }
    }

    fn add_type(&mut self, file: usize, n: Node<'a>, m: usize, qual: &str, attrs: Vec<Node<'a>>) {
        let f = &self.files[file];
        let Some(nn) = field(n, "name") else { return };
        let name = f.text(nn).to_string();
        let shape = match n.kind() {
            "enum_item" => Shape::Enum,
            "trait_item" => Shape::Trait,
            "type_item" => Shape::Alias,
            _ => Shape::Struct,
        };
        let params = field(n, "type_parameters")
            .map(named)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.kind() != "lifetime_parameter")
            .filter_map(|p| field(p, "name").map(|x| f.text(x).to_string()))
            .collect();
        let mut fields = Vec::new();
        let mut variants = Vec::new();
        if let Some(b) = field(n, "body") {
            match b.kind() {
                "field_declaration_list" => {
                    for d in named(b) {
                        if let (Some(x), Some(t)) = (field(d, "name"), field(d, "type")) {
                            fields.push((f.text(x).to_string(), t));
                        }
                    }
                }
                "ordered_field_declaration_list" => {
                    let mut c = b.walk();
                    for (i, t) in b.children_by_field_name("type", &mut c).enumerate() {
                        fields.push((i.to_string(), t));
                    }
                }
                "enum_variant_list" => {
                    for v in named(b).into_iter().filter(|v| v.kind() == "enum_variant") {
                        let Some(x) = field(v, "name") else { continue };
                        let mut types = Vec::new();
                        if let Some(p) = field(v, "body") {
                            let mut c = p.walk();
                            types.extend(p.children_by_field_name("type", &mut c));
                            types.extend(named(p).into_iter().filter_map(|d| field(d, "type")));
                        }
                        variants.push((f.text(x).to_string(), types));
                    }
                }
                _ => {}
            }
        }
        if shape == Shape::Struct {
            let sea = attrs
                .iter()
                .filter(|a| attr_name(f, **a) == "sea_orm")
                .find_map(|a| attr_value(attr_args(f, *a), "table_name"));
            if sea.is_some() {
                self.modules[m].sea = sea;
            }
        }
        let id = self.unique(format!("class:{}::{qual}{name}", f.path));
        let t = self.types.len();
        self.modules[m].items.insert(name.clone(), Def::Type(t));
        self.types.push(TypeInfo {
            id,
            name: name.clone(),
            file,
            module: m,
            node: n,
            shape,
            params,
            fields,
            variants,
            methods: HashMap::new(),
            attrs,
            traits: Vec::new(),
            implementors: Vec::new(),
            ext_traits: HashMap::new(),
            target: if shape == Shape::Alias { field(n, "type").map(|t| (file, t)) } else { None },
        });
        if shape == Shape::Trait && let Some(b) = field(n, "body") {
            for c in named(b) {
                if matches!(c.kind(), "function_item" | "function_signature_item") {
                    let name = field(c, "name").map(|x| f.text(x).to_string()).unwrap_or_default();
                    let i = self.add_fn(file, c, m, qual, Some(t), Some(n), attrs_of(c));
                    self.types[t].methods.entry(name).or_default().push(i);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_fn(
        &mut self,
        file: usize,
        n: Node<'a>,
        m: usize,
        qual: &str,
        owner: Option<usize>,
        block: Option<Node<'a>>,
        attrs: Vec<Node<'a>>,
    ) -> usize {
        let f = &self.files[file];
        let name = field(n, "name").map(|x| f.text(x).to_string()).unwrap_or_default();
        let list = field(n, "parameters").map(named).unwrap_or_default();
        let has_self = list.iter().any(|p| p.kind() == "self_parameter")
            || list.first().is_some_and(|p| {
                field(*p, "pattern").is_some_and(|x| f.text(x) == "self")
            });
        let params = list
            .into_iter()
            .filter(|p| p.kind() == "parameter")
            .filter_map(|p| Some((field(p, "pattern")?, field(p, "type")?)))
            .filter(|(p, _)| f.text(*p) != "self")
            .collect();
        // `articles::create`: modules tell Rust functions apart
        let home = self.modules[m].path.last();
        let (label, inner) = match (owner, home) {
            (Some(t), _) => {
                let t = &self.types[t].name;
                (format!("{t}::{name}"), format!("{t}::{name}"))
            }
            (None, Some(h)) => (format!("{h}::{name}"), name.clone()),
            (None, None) => (name.clone(), name.clone()),
        };
        let of_trait = block
            .and_then(|b| field(b, "trait"))
            .map(|t| format!("{} for ", f.text(t).split('<').next().unwrap_or("")))
            .unwrap_or_default();
        let id = self.unique(format!("fn:{}::{qual}{of_trait}{inner}", f.path));
        let i = self.funcs.len();
        self.funcs.push(FnInfo {
            id,
            label,
            name,
            file,
            module: m,
            owner,
            block,
            node: n,
            params,
            has_self,
            ret: field(n, "return_type"),
            attrs,
            has_body: field(n, "body").is_some(),
        });
        // items inside a function body: `use` and nested functions
        if let Some(b) = field(n, "body") {
            for c in named(b) {
                match c.kind() {
                    "use_declaration" => {
                        if let Some(a) = field(c, "argument") {
                            self.add_use(file, a, Vec::new(), m);
                        }
                    }
                    "function_item" => {
                        let inner = field(c, "name").map(|x| f.text(x).to_string());
                        let outer = format!("{qual}{}::", self.funcs[i].name);
                        let k = self.add_fn(file, c, m, &outer, None, None, attrs_of(c));
                        if let Some(x) = inner {
                            self.modules[m].items.entry(x).or_insert(Def::Fn(k));
                        }
                    }
                    _ => {}
                }
            }
        }
        i
    }

    /// Attaches impl blocks to their types, now that all of those are known.
    fn link(&mut self) {
        for (file, m, n) in std::mem::take(&mut self.impls) {
            let f = &self.files[file];
            let Some(ty) = field(n, "type") else { continue };
            let mut base = ty;
            while matches!(base.kind(), "reference_type") {
                let Some(t) = field(base, "type") else { break };
                base = t;
            }
            let of = path(f, base);
            let owner = match self.resolve(m, &of) {
                Def::Type(t) => Some(t),
                _ => None,
            };
            let tr = field(n, "trait").map(|t| {
                let p = path(f, t);
                let name = p.last().cloned().unwrap_or_default();
                (self.resolve(m, &p), name)
            });
            let mut made: Vec<usize> = Vec::new();
            for c in field(n, "body").map(named).unwrap_or_default() {
                match c.kind() {
                    "function_item" => {
                        let attrs = attrs_of(c);
                        if is_test(f, &attrs) {
                            continue;
                        }
                        let name = field(c, "name").map(|x| f.text(x).to_string()).unwrap_or_default();
                        let i = self.add_fn(file, c, m, "", owner, Some(n), attrs);
                        made.push(i);
                        match owner {
                            Some(t) => self.types[t].methods.entry(name).or_default().push(i),
                            None => {
                                let of = of.last().cloned().unwrap_or_default();
                                self.funcs[i].label = format!("{of}::{name}");
                                self.extensions.entry(name).or_default().push((i, of));
                            }
                        }
                    }
                    "type_item" => {
                        let is_target = field(c, "name").is_some_and(|x| f.text(x) == "Target");
                        if let (true, Some(t)) = (is_target, owner) {
                            self.types[t].target = field(c, "type").map(|x| (file, x));
                        }
                    }
                    _ => {}
                }
            }
            if let (Some(t), Some((def, name))) = (owner, tr) {
                match def {
                    Def::Type(x) if self.types[x].shape == Shape::Trait => {
                        self.types[t].traits.push(x);
                        self.types[x].implementors.push(t);
                    }
                    _ => {
                        self.types[t].ext_traits.entry(name).or_default().extend(made);
                    }
                }
            }
        }
    }

    // ---- names -------------------------------------------------------------

    pub fn resolve(&self, m: usize, segs: &[String]) -> Def {
        self.resolve_at(m, segs, 0)
    }

    fn resolve_at(&self, m: usize, segs: &[String], depth: usize) -> Def {
        let ext = || Def::Ext(segs.join("::"));
        let Some(first) = segs.first() else { return ext() };
        if depth > 14 {
            return ext();
        }
        let krate = self.modules[m].krate;
        let root = || self.by_path.get(&(krate, Vec::new())).copied().unwrap_or(m);
        let mut cur = match first.as_str() {
            "crate" => Def::Mod(root()),
            "self" => Def::Mod(m),
            "super" => Def::Mod(self.parent(m)),
            name => match self.lookup(m, name, depth) {
                Some(d) => d,
                None => match self.crates.get(name) {
                    Some(c) => Def::Mod(*c),
                    None => return ext(),
                },
            },
        };
        for (i, s) in segs.iter().enumerate().skip(1) {
            cur = match cur {
                Def::Mod(x) if s == "super" => Def::Mod(self.parent(x)),
                Def::Mod(x) => match self.lookup(x, s, depth) {
                    Some(d) => d,
                    None => return ext(),
                },
                Def::Type(t) => {
                    let info = &self.types[t];
                    if let Some(f) = self.method(t, s) {
                        Def::Fn(f)
                    } else if info.variants.iter().any(|v| v.0 == *s) {
                        Def::Variant(t, s.clone())
                    } else {
                        return Def::Member(t, s.clone());
                    }
                }
                // users::id, users::dsl::users
                Def::Table(t) => Def::Table(t),
                Def::Ext(p) => return Def::Ext(format!("{p}::{}", segs[i..].join("::"))),
                // a function and a crate of the same name: `rocket::build()`
                Def::Fn(_) | Def::Const(_) => return ext(),
                d => return d,
            };
        }
        cur
    }

    fn parent(&self, m: usize) -> usize {
        let x = &self.modules[m];
        let Some((_, p)) = x.path.split_last() else { return m };
        self.by_path.get(&(x.krate, p.to_vec())).copied().unwrap_or(m)
    }

    fn lookup(&self, m: usize, name: &str, depth: usize) -> Option<Def> {
        let x = &self.modules[m];
        if let Some(d) = x.items.get(name) {
            return Some(d.clone());
        }
        if let Some(p) = x.uses.get(name) {
            // `use foo::foo` would look itself up forever
            if depth < 14 {
                let d = self.resolve_use(m, p, depth + 1);
                // a derived SeaORM type, reached through its module
                if matches!(d, Def::Ext(_))
                    && let Some((last, home)) = p.split_last()
                    && !home.is_empty()
                    && let Def::Mod(h) = self.resolve_use(m, home, depth + 1)
                    && let Some(s) = self.sea(h, last)
                {
                    return Some(s);
                }
                return Some(d);
            }
        }
        if let Some(s) = self.sea(m, name) {
            return Some(s);
        }
        if depth < 8 {
            for g in &x.globs {
                match self.resolve_use(m, g, depth + 1) {
                    Def::Mod(h) if h != m => {
                        if let Some(d) = self.lookup(h, name, depth + 1) {
                            return Some(d);
                        }
                    }
                    // use schema::users::dsl::*
                    Def::Table(t) if t == name => return Some(Def::Table(t)),
                    Def::Type(t) if self.types[t].variants.iter().any(|v| v.0 == name) => {
                        return Some(Def::Variant(t, name.to_string()));
                    }
                    _ => {}
                }
            }
        }
        None
    }

    /// A path in a `use` starts from a crate or the current module, but not from
    /// other imports of the same name.
    fn resolve_use(&self, m: usize, p: &[String], depth: usize) -> Def {
        let first = p.first().map(String::as_str).unwrap_or("");
        let own = self.modules[m].uses.get(first).is_some_and(|u| u.as_slice() == p);
        if own && p.len() == 1 {
            return match self.crates.get(first) {
                Some(c) => Def::Mod(*c),
                None => Def::Ext(p.join("::")),
            };
        }
        if let Some(c) = self.crates.get(first)
            && !self.modules[m].items.contains_key(first)
        {
            let mut segs = vec!["crate".to_string()];
            segs.extend(p[1..].iter().cloned());
            return self.resolve_at(*c, &segs, depth);
        }
        self.resolve_at(m, p, depth)
    }

    /// A function that shares its name with the module it is re-exported from:
    /// `mod home; pub use home::*;`
    pub fn function_named_like(&self, m: usize) -> Option<usize> {
        let name = self.modules[m].path.last()?;
        match self.lookup(m, name, 0)? {
            Def::Fn(f) => Some(f),
            _ => None,
        }
    }

    fn sea(&self, m: usize, name: &str) -> Option<Def> {
        let table = self.modules[m].sea.clone()?;
        matches!(name, "Entity" | "ActiveModel" | "Column" | "PrimaryKey")
            .then(|| Def::Sea { table, name: name.to_string() })
    }

    /// A type's own method, or the default one of a trait it implements.
    pub fn method(&self, t: usize, name: &str) -> Option<usize> {
        let info = &self.types[t];
        if let Some(v) = info.methods.get(name) {
            // an implementation over a bare declaration
            return v.iter().copied().find(|f| self.funcs[*f].has_body).or(v.first().copied());
        }
        info.traits.iter().find_map(|x| {
            let v = self.types[*x].methods.get(name)?;
            v.iter().copied().find(|f| self.funcs[*f].has_body)
        })
    }
}
