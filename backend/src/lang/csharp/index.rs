//! Symbol table: every type and member in the repo's C# code, and how names
//! resolve between them.

pub use crate::lang::named;
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Tree};

pub struct CsFile {
    pub path: String,
    pub src: String,
    pub tree: Tree,
}

impl CsFile {
    pub fn text(&self, n: Node) -> &str {
        n.utf8_text(self.src.as_bytes()).unwrap_or("")
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shape {
    Class,
    Interface,
    Enum,
}

/// A field or property.
pub struct Member<'a> {
    pub name: String,
    pub file: usize,
    pub ty: Option<Node<'a>>,
    pub value: Option<Node<'a>>,
    /// Function index of the getter, when it has code.
    pub getter: Option<usize>,
    /// Worth listing as part of a model.
    pub listed: bool,
}

pub struct TypeInfo<'a> {
    pub id: String,
    pub name: String,
    pub full: String,
    pub namespace: String,
    pub outer: Option<usize>,
    pub file: usize,
    pub node: Node<'a>,
    pub shape: Shape,
    pub is_abstract: bool,
    pub type_params: Vec<String>,
    /// Base class and interfaces as written, with their file.
    pub bases: Vec<(usize, Node<'a>)>,
    pub attrs: Vec<(usize, Node<'a>)>,
    pub methods: HashMap<String, Vec<usize>>,
    pub ctors: Vec<usize>,
    pub members: Vec<Member<'a>>,
    pub by_member: HashMap<String, usize>,
    pub values: Vec<(String, String)>,
}

pub struct ParamInfo<'a> {
    pub name: String,
    pub ty: Option<Node<'a>>,
    pub default: Option<Node<'a>>,
    pub attrs: Vec<Node<'a>>,
    pub is_this: bool,
    /// `params T[] rest`
    pub rest: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Role {
    Method,
    Ctor,
    Getter,
}

pub struct FnInfo<'a> {
    pub id: String,
    pub label: String,
    pub name: String,
    pub file: usize,
    pub class: usize,
    pub node: Node<'a>,
    pub params: Vec<ParamInfo<'a>>,
    pub ret: Option<Node<'a>>,
    pub type_params: Vec<String>,
    pub role: Role,
    pub attrs: Vec<Node<'a>>,
    pub has_body: bool,
    pub is_empty: bool,
    pub is_static: bool,
    pub is_public: bool,
}

impl FnInfo<'_> {
    pub fn is_extension(&self) -> bool {
        self.params.first().is_some_and(|p| p.is_this)
    }
}

pub struct Index<'a> {
    pub files: &'a [CsFile],
    pub types: Vec<TypeInfo<'a>>,
    pub funcs: Vec<FnInfo<'a>>,
    pub by_name: HashMap<String, Vec<usize>>,
    /// Extension methods by name.
    pub extensions: HashMap<String, Vec<usize>>,
    /// Properties with code in their getter, by name.
    pub getters: HashSet<String>,
    usings: Vec<Vec<String>>,
    aliases: Vec<HashMap<String, Node<'a>>>,
    global_usings: Vec<String>,
    by_full: HashMap<String, usize>,
    ids: HashMap<String, usize>,
}

pub fn field<'a>(n: Node<'a>, name: &str) -> Option<Node<'a>> {
    n.child_by_field_name(name)
}

pub fn child<'a>(n: Node<'a>, kind: &str) -> Option<Node<'a>> {
    named(n).into_iter().find(|c| c.kind() == kind)
}

fn has_modifier(n: Node, f: &CsFile, m: &str) -> bool {
    named(n).iter().any(|c| c.kind() == "modifier" && f.text(*c) == m)
}

pub fn attributes<'a>(n: Node<'a>) -> Vec<Node<'a>> {
    named(n)
        .into_iter()
        .filter(|c| c.kind() == "attribute_list")
        .flat_map(named)
        .filter(|c| c.kind() == "attribute")
        .collect()
}

/// `Route` in `[Route("x")]`, `[My.RouteAttribute]`, `[Produces<T>]`.
pub fn attr_name<'f>(f: &'f CsFile, a: Node) -> &'f str {
    let Some(n) = a.child_by_field_name("name") else { return "" };
    let t = simple_name(f, n);
    t.strip_suffix("Attribute").unwrap_or(t)
}

/// Last identifier of a possibly qualified, possibly generic name.
pub fn simple_name<'f>(f: &'f CsFile, n: Node) -> &'f str {
    match n.kind() {
        "qualified_name" | "alias_qualified_name" => {
            n.child_by_field_name("name").map(|x| simple_name(f, x)).unwrap_or("")
        }
        "generic_name" => n.named_child(0).map(|x| f.text(x)).unwrap_or(""),
        _ => f.text(n),
    }
}

/// All identifiers of a qualified name: `A.B<C>.D` -> A, B, D.
pub fn name_parts(f: &CsFile, n: Node, out: &mut Vec<String>) {
    match n.kind() {
        "qualified_name" => {
            if let Some(q) = n.child_by_field_name("qualifier") {
                name_parts(f, q, out);
            }
            if let Some(x) = n.child_by_field_name("name") {
                name_parts(f, x, out);
            }
        }
        "generic_name" => {
            if let Some(x) = n.named_child(0) {
                out.push(f.text(x).to_string());
            }
        }
        "alias_qualified_name" => {
            if let Some(x) = n.child_by_field_name("name") {
                name_parts(f, x, out);
            }
        }
        _ => out.push(f.text(n).to_string()),
    }
}

pub fn type_args<'a>(n: Node<'a>) -> Vec<Node<'a>> {
    match n.kind() {
        "generic_name" => child(n, "type_argument_list").map(named).unwrap_or_default(),
        "qualified_name" => field(n, "name").map(type_args).unwrap_or_default(),
        _ => Vec::new(),
    }
}

const TYPES: &[&str] = &[
    "class_declaration", "record_declaration", "struct_declaration", "record_struct_declaration",
    "interface_declaration", "enum_declaration",
];

impl<'a> Index<'a> {
    pub fn build(files: &'a [CsFile]) -> Self {
        let mut ix = Index {
            files,
            types: Vec::new(),
            funcs: Vec::new(),
            by_name: HashMap::new(),
            extensions: HashMap::new(),
            getters: HashSet::new(),
            usings: vec![Vec::new(); files.len()],
            aliases: vec![HashMap::new(); files.len()],
            global_usings: Vec::new(),
            by_full: HashMap::new(),
            ids: HashMap::new(),
        };
        for (i, f) in files.iter().enumerate() {
            let mut ns = String::new();
            ix.scan(i, f.tree.root_node(), &mut ns, None);
        }
        for (i, f) in ix.funcs.iter().enumerate() {
            if f.is_extension() {
                ix.extensions.entry(f.name.clone()).or_default().push(i);
            }
        }
        ix
    }

    fn unique(&mut self, id: String) -> String {
        let n = self.ids.entry(id.clone()).or_insert(0);
        *n += 1;
        if *n == 1 { id } else { format!("{id}#{n}") }
    }

    fn scan(&mut self, file: usize, n: Node<'a>, ns: &mut String, outer: Option<usize>) {
        let f = &self.files[file];
        for c in named(n) {
            match c.kind() {
                "using_directive" => self.using(file, c),
                // a file-scoped namespace covers what follows it
                "file_scoped_namespace_declaration" => {
                    if let Some(x) = field(c, "name") {
                        *ns = f.text(x).to_string();
                    }
                    self.scan(file, c, ns, outer);
                }
                "namespace_declaration" => {
                    let name = field(c, "name").map(|x| f.text(x)).unwrap_or("");
                    let mut inner =
                        if ns.is_empty() { name.to_string() } else { format!("{ns}.{name}") };
                    if let Some(b) = field(c, "body") {
                        self.scan(file, b, &mut inner, outer);
                    }
                }
                k if TYPES.contains(&k) => self.add_type(file, c, ns, outer),
                k if k.starts_with("preproc") || k == "ERROR" => self.scan(file, c, ns, outer),
                _ => {}
            }
        }
    }

    fn using(&mut self, file: usize, n: Node<'a>) {
        let f = &self.files[file];
        let text = f.text(n);
        let parts = named(n);
        let Some(target) = parts.last().copied() else { return };
        if let Some(a) = field(n, "name") {
            self.aliases[file].insert(f.text(a).to_string(), target);
        } else if text.trim_start().starts_with("global") {
            self.global_usings.push(f.text(target).to_string());
        } else {
            self.usings[file].push(f.text(target).to_string());
        }
    }

    fn add_type(&mut self, file: usize, n: Node<'a>, ns: &str, outer: Option<usize>) {
        let f = &self.files[file];
        let Some(nn) = field(n, "name") else { return };
        let name = f.text(nn).to_string();
        let full = match outer {
            Some(o) => format!("{}.{name}", self.types[o].full),
            None if ns.is_empty() => name.clone(),
            None => format!("{ns}.{name}"),
        };
        let type_params: Vec<String> = child(n, "type_parameter_list")
            .map(named)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| field(p, "name").map(|x| f.text(x).to_string()))
            .collect();
        let shape = match n.kind() {
            "interface_declaration" => Shape::Interface,
            "enum_declaration" => Shape::Enum,
            _ => Shape::Class,
        };
        // Parts of a partial class share one entry.
        let key = format!("{full}`{}", type_params.len());
        let t = match self.by_full.get(&key) {
            Some(t) => *t,
            None => {
                let t = self.types.len();
                let id = self.unique(format!("class:{}::{full}", f.path));
                self.by_full.insert(key, t);
                self.by_name.entry(name.clone()).or_default().push(t);
                self.types.push(TypeInfo {
                    id,
                    name: name.clone(),
                    full: full.clone(),
                    namespace: ns.to_string(),
                    outer,
                    file,
                    node: n,
                    shape,
                    is_abstract: false,
                    type_params,
                    bases: Vec::new(),
                    attrs: Vec::new(),
                    methods: HashMap::new(),
                    ctors: Vec::new(),
                    members: Vec::new(),
                    by_member: HashMap::new(),
                    values: Vec::new(),
                });
                t
            }
        };
        self.types[t].is_abstract |= has_modifier(n, f, "abstract");
        self.types[t].attrs.extend(attributes(n).into_iter().map(|a| (file, a)));
        if let Some(b) = child(n, "base_list") {
            for c in named(b) {
                let c = if c.kind() == "primary_constructor_base_type" {
                    field(c, "type").or(c.named_child(0)).unwrap_or(c)
                } else {
                    c
                };
                if c.kind() != "argument_list" && shape != Shape::Enum {
                    self.types[t].bases.push((file, c));
                }
            }
        }
        // Primary constructor and positional record parameters act as members.
        if let Some(p) = child(n, "parameter_list") {
            let is_record = n.kind().starts_with("record");
            for p in params(p, f) {
                self.add_member(t, Member {
                    name: p.name,
                    file,
                    ty: p.ty,
                    value: None,
                    getter: None,
                    listed: is_record,
                });
            }
        }
        if let Some(b) = field(n, "body") {
            self.body(file, b, t, ns);
        }
    }

    fn body(&mut self, file: usize, b: Node<'a>, t: usize, ns: &str) {
        for c in named(b) {
            match c.kind() {
                "enum_member_declaration" => {
                    let f = &self.files[file];
                    let name = field(c, "name").map(|x| f.text(x)).unwrap_or("").to_string();
                    let value = field(c, "value").map(|x| f.text(x)).unwrap_or("").to_string();
                    self.types[t].values.push((name, value));
                }
                "method_declaration" => self.add_func(file, c, t, Role::Method),
                "constructor_declaration" => self.add_func(file, c, t, Role::Ctor),
                "property_declaration" => self.property(file, c, t),
                "field_declaration" | "event_field_declaration" => self.fields(file, c, t),
                k if TYPES.contains(&k) => self.add_type(file, c, ns, Some(t)),
                k if k.starts_with("preproc") || k == "ERROR" => self.body(file, c, t, ns),
                _ => {}
            }
        }
    }

    fn add_member(&mut self, t: usize, m: Member<'a>) {
        let info = &mut self.types[t];
        if !info.by_member.contains_key(&m.name) {
            info.by_member.insert(m.name.clone(), info.members.len());
            info.members.push(m);
        }
    }

    fn fields(&mut self, file: usize, n: Node<'a>, t: usize) {
        let f = &self.files[file];
        let Some(d) = child(n, "variable_declaration") else { return };
        let listed = has_modifier(n, f, "public") && !has_modifier(n, f, "const");
        let ty = field(d, "type");
        for v in named(d).into_iter().filter(|c| c.kind() == "variable_declarator") {
            let Some(nn) = field(v, "name") else { continue };
            let value = named(v).into_iter().find(|c| c.id() != nn.id());
            let name = f.text(nn).to_string();
            self.add_member(t, Member { name, file, ty, value, getter: None, listed });
        }
    }

    fn property(&mut self, file: usize, n: Node<'a>, t: usize) {
        let f = &self.files[file];
        let Some(nn) = field(n, "name") else { return };
        let name = f.text(nn).to_string();
        let value = field(n, "value");
        let arrow = value.filter(|v| v.kind() == "arrow_expression_clause");
        let get = field(n, "accessors").map(named).unwrap_or_default().into_iter().find(|a| {
            field(*a, "name").is_some_and(|x| f.text(x) == "get")
        });
        let code = arrow.or(get.filter(|g| field(*g, "body").is_some()));
        let getter = code.map(|_| {
            self.getters.insert(name.clone());
            self.funcs.len()
        });
        let is_static = has_modifier(n, f, "static");
        if code.is_some() {
            let label = format!("{}.{name}", self.shown_name(t));
            let id =
                self.unique(format!("fn:{}::{}.{name}", f.path, self.types[t].full));
            self.funcs.push(FnInfo {
                id,
                label,
                name: name.clone(),
                file,
                class: t,
                node: n,
                params: Vec::new(),
                ret: field(n, "type"),
                type_params: Vec::new(),
                role: Role::Getter,
                attrs: Vec::new(),
                has_body: true,
                is_empty: false,
                is_static,
                is_public: false,
            });
        }
        self.add_member(t, Member {
            name,
            file,
            ty: field(n, "type"),
            value: value.filter(|_| arrow.is_none()),
            getter,
            listed: !is_static,
        });
    }

    /// `Create.Handler`: a nested class is told apart by what it is nested in.
    fn shown_name(&self, t: usize) -> String {
        match self.types[t].outer {
            Some(o) => format!("{}.{}", self.types[o].name, self.types[t].name),
            None => self.types[t].name.clone(),
        }
    }

    fn add_func(&mut self, file: usize, n: Node<'a>, t: usize, role: Role) {
        let f = &self.files[file];
        let Some(nn) = field(n, "name") else { return };
        let name = f.text(nn).to_string();
        let params = field(n, "parameters").map(|p| params(p, f)).unwrap_or_default();
        let sig: Vec<String> = params
            .iter()
            .map(|p| {
                let t = p.ty.map(|t| f.text(t)).unwrap_or("");
                t.split_whitespace().collect()
            })
            .collect();
        let info = &self.types[t];
        let shown = self.shown_name(t);
        let label = match role {
            Role::Ctor => format!("new {shown}"),
            _ => format!("{shown}.{name}"),
        };
        // Overloads are told apart by their parameter types, so that adding one
        // does not look like a change to the others.
        let id = format!("fn:{}::{}.{name}({})", f.path, info.full, sig.join(","));
        let id = self.unique(id);
        let idx = self.funcs.len();
        // `{ }` is nothing to call
        let body = field(n, "body");
        let has_body = body.is_some();
        let is_empty = body.is_some_and(|b| b.kind() == "block" && named(b).is_empty());
        let is_interface = self.types[t].shape == Shape::Interface;
        let func = FnInfo {
            id,
            label,
            name: name.clone(),
            file,
            class: t,
            node: n,
            params,
            ret: field(n, "returns"),
            type_params: child(n, "type_parameter_list")
                .map(named)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|p| field(p, "name").map(|x| f.text(x).to_string()))
                .collect(),
            role,
            attrs: attributes(n),
            has_body,
            is_empty,
            is_static: has_modifier(n, f, "static"),
            is_public: is_interface || has_modifier(n, f, "public"),
        };
        self.funcs.push(func);
        match role {
            Role::Ctor => self.types[t].ctors.push(idx),
            _ => self.types[t].methods.entry(name).or_default().push(idx),
        }
    }

    // ---- names -------------------------------------------------------------

    /// The repo type a name refers to, seen from a file and a class.
    pub fn resolve(
        &self,
        file: usize,
        class: Option<usize>,
        parts: &[String],
        arity: usize,
    ) -> Option<usize> {
        self.resolve_at(file, class, parts, arity, 0)
    }

    fn resolve_at(
        &self,
        file: usize,
        class: Option<usize>,
        parts: &[String],
        arity: usize,
        depth: usize,
    ) -> Option<usize> {
        let last = parts.last()?;
        if depth < 3
            && let Some(a) = self.aliases[file].get(&parts[0])
        {
            let mut p = Vec::new();
            name_parts(&self.files[file], *a, &mut p);
            p.extend(parts[1..].iter().cloned());
            if p.as_slice() != parts {
                return self.resolve_at(file, class, &p, arity, depth + 1);
            }
        }
        let candidates = self.by_name.get(last)?;
        let dotted = parts.join(".");
        let here = class.map(|c| self.types[c].namespace.as_str()).unwrap_or("");
        // enclosing types, innermost first
        let mut around = Vec::new();
        let mut cur = class;
        while let Some(c) = cur {
            around.push(c);
            cur = self.types[c].outer;
        }
        let path = &self.files[file].path;
        let score = |t: usize| -> Option<i64> {
            let info = &self.types[t];
            let suffix = info.full == dotted || info.full.ends_with(&format!(".{dotted}"));
            if !suffix {
                return None;
            }
            // Where the first part of the name would have to live.
            let home = info.full.strip_suffix(&dotted).unwrap_or("").trim_end_matches('.');
            let shared = path
                .split('/')
                .zip(self.files[info.file].path.split('/'))
                .take_while(|(a, b)| a == b)
                .count() as i64;
            let mut s = shared + if info.type_params.len() == arity { 2000 } else { 0 };
            if let Some(i) = around.iter().position(|a| self.types[*a].full == home) {
                s += 1000 - i as i64;
            } else if home.is_empty() {
                s += 300;
            } else if here == home || here.starts_with(&format!("{home}.")) {
                s += 600 + home.len() as i64;
            } else if self.usings[file].iter().any(|u| u == home) {
                s += 500;
            } else if self.global_usings.iter().any(|u| u == home) {
                s += 400;
            } else if parts.len() > 1 {
                s += 200;
            } else if info.outer.is_some() {
                // nested in some unrelated class
                return None;
            } else if candidates.len() > 1 || COMMON.contains(&last.as_str()) {
                return None;
            }
            Some(s)
        };
        candidates
            .iter()
            .filter_map(|t| score(*t).map(|s| (s, std::cmp::Reverse(*t))))
            .max()
            .map(|(_, t)| t.0)
    }
}

/// Framework types a repo type of the same name should not be mistaken for.
const COMMON: &[&str] = &[
    "Task", "ValueTask", "List", "Dictionary", "Controller", "ControllerBase", "DbContext", "DbSet",
    "HttpClient", "IMediator", "ISender", "ILogger", "IActionResult", "ActionResult", "Path", "File",
    "Type", "Uri", "Guid", "DateTime", "Exception", "Attribute", "Request", "Response", "Result",
];

pub fn params<'a>(list: Node<'a>, f: &CsFile) -> Vec<ParamInfo<'a>> {
    let mut out: Vec<ParamInfo<'a>> = named(list)
        .into_iter()
        .filter(|p| p.kind() == "parameter")
        .filter_map(|p| {
            let nn = field(p, "name")?;
            let ty = field(p, "type");
            let default = named(p).into_iter().find(|c| {
                c.id() != nn.id()
                    && Some(c.id()) != ty.map(|t| t.id())
                    && !matches!(c.kind(), "attribute_list" | "modifier")
            });
            Some(ParamInfo {
                name: f.text(nn).to_string(),
                ty,
                default,
                attrs: attributes(p),
                is_this: has_modifier(p, f, "this"),
                rest: false,
            })
        })
        .collect();
    // The grammar puts `params T[] rest` directly in the list.
    if let (Some(n), Some(ty)) = (field(list, "name"), field(list, "type")) {
        out.push(ParamInfo {
            name: f.text(n).to_string(),
            ty: Some(ty),
            default: None,
            attrs: Vec::new(),
            is_this: false,
            rest: true,
        });
    }
    out
}
