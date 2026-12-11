//! Symbol table: every package, function, method and type in the repo's Go code.

pub use crate::lang::named;
use std::collections::HashMap;
use tree_sitter::{Node, Tree};

pub struct GoFile {
    pub path: String,
    pub src: String,
    pub tree: Tree,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PkgRef {
    Repo(usize),
    /// Import path of a package outside the repo.
    Ext(String),
}

/// A package-level variable or constant: where it is, its type and its value.
#[derive(Clone, Copy)]
pub struct Var<'a> {
    pub file: usize,
    pub ty: Option<Node<'a>>,
    pub value: Option<Node<'a>>,
}

#[derive(Default)]
pub struct Pkg<'a> {
    pub name: String,
    pub funcs: HashMap<String, usize>,
    pub types: HashMap<String, usize>,
    pub vars: HashMap<String, Var<'a>>,
}

pub struct FnInfo<'a> {
    pub id: String,
    pub label: String,
    pub name: String,
    pub file: usize,
    /// Receiver variable and type, for methods.
    pub recv: Option<(String, usize)>,
    /// For a function literal: the function it is written in.
    pub parent: Option<usize>,
    pub node: Node<'a>,
    pub params: Vec<(String, Node<'a>)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shape {
    Struct,
    Interface,
    /// `type Status string`, `type Users []User`, `type A = B`.
    Other,
}

pub struct TypeInfo<'a> {
    pub id: String,
    pub name: String,
    pub file: usize,
    /// The `type_spec`.
    pub node: Node<'a>,
    pub shape: Shape,
    /// What comes after the name.
    pub body: Node<'a>,
    pub fields: Vec<(String, Node<'a>)>,
    pub embeds: Vec<Node<'a>>,
    pub methods: HashMap<String, usize>,
    /// Interfaces: the methods they ask for.
    pub specs: Vec<(String, Node<'a>)>,
    /// `const X Status = "x"` values of this type.
    pub consts: Vec<(String, String)>,
    // Filled in by `link`.
    pub embed_ids: Vec<usize>,
    pub impls: Vec<usize>,
}

pub struct Index<'a> {
    pub files: &'a [GoFile],
    pub pkgs: Vec<Pkg<'a>>,
    pub file_pkg: Vec<usize>,
    pub imports: Vec<HashMap<String, PkgRef>>,
    pub funcs: Vec<FnInfo<'a>>,
    pub types: Vec<TypeInfo<'a>>,
    /// Function literals that are handed to a router, by node id.
    pub literals: HashMap<(usize, usize), usize>,
    pub methods_by_name: HashMap<String, Vec<usize>>,
    ids: HashMap<String, usize>,
}

/// Router methods whose function-literal arguments are handlers.
const ROUTING: &[&str] = &[
    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "Any", "Match", "Handle",
    "HandleFunc", "Use", "Group",
];

impl GoFile {
    pub fn text(&self, n: Node) -> &str {
        n.utf8_text(self.src.as_bytes()).unwrap_or("")
    }
}

pub fn unquote(s: &str) -> &str {
    s.trim_matches(['"', '`'])
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map(|x| x.0).unwrap_or("")
}

/// The name an import is used under when the code does not give one.
fn default_name(path: &str) -> String {
    let mut it = path.rsplit('/');
    let mut last = it.next().unwrap_or(path);
    let is_version =
        last.len() > 1 && last.starts_with('v') && last[1..].chars().all(|c| c.is_ascii_digit());
    if is_version {
        last = it.next().unwrap_or(last);
    }
    // gopkg.in/yaml.v3, go-redis, redis-go
    let last = last.split(".v").next().unwrap_or(last);
    let last = last.strip_prefix("go-").unwrap_or(last);
    last.strip_suffix("-go").unwrap_or(last).replace('-', "_")
}

pub fn field<'a>(n: Node<'a>, name: &str) -> Option<Node<'a>> {
    n.child_by_field_name(name)
}

pub fn field_all<'a>(n: Node<'a>, name: &str) -> Vec<Node<'a>> {
    let mut c = n.walk();
    n.children_by_field_name(name, &mut c).filter(|x| x.is_named()).collect()
}

/// `(a, b int, c ...string)` as name/type pairs; unnamed parameters get "".
pub fn params<'a>(list: Option<Node<'a>>, f: &GoFile) -> Vec<(String, Node<'a>)> {
    let mut out = Vec::new();
    for p in list.map(named).unwrap_or_default() {
        let Some(ty) = field(p, "type") else { continue };
        let names = field_all(p, "name");
        if names.is_empty() {
            out.push((String::new(), ty));
        }
        for n in names {
            out.push((f.text(n).to_string(), ty));
        }
    }
    out
}

/// Types of a function's results.
pub fn results<'a>(n: Node<'a>) -> Vec<Node<'a>> {
    let Some(r) = field(n, "result") else { return Vec::new() };
    if r.kind() != "parameter_list" {
        return vec![r];
    }
    let mut out = Vec::new();
    for p in named(r) {
        if let Some(t) = field(p, "type") {
            for _ in 0..field_all(p, "name").len().max(1) {
                out.push(t);
            }
        }
    }
    out
}

impl<'a> Index<'a> {
    /// `modules`: directory of every go.mod, and the module path it declares.
    pub fn build(files: &'a [GoFile], modules: &[(String, String)]) -> Self {
        let mut ix = Index {
            files,
            pkgs: Vec::new(),
            file_pkg: Vec::new(),
            imports: Vec::new(),
            funcs: Vec::new(),
            types: Vec::new(),
            literals: HashMap::new(),
            methods_by_name: HashMap::new(),
            ids: HashMap::new(),
        };
        let mut dirs: HashMap<&str, usize> = HashMap::new();
        for f in files {
            let p = *dirs.entry(dir_of(&f.path)).or_insert_with(|| {
                ix.pkgs.push(Pkg::default());
                ix.pkgs.len() - 1
            });
            ix.file_pkg.push(p);
            let name = named(f.tree.root_node())
                .into_iter()
                .find(|n| n.kind() == "package_clause")
                .and_then(|n| n.named_child(0))
                .map(|n| f.text(n).to_string());
            if let Some(n) = name {
                ix.pkgs[p].name = n;
            }
        }

        // Import path of every package in the repo.
        let mut by_import: HashMap<String, usize> = HashMap::new();
        for (dir, p) in &dirs {
            let home = modules
                .iter()
                .filter(|(m, _)| m.is_empty() || dir == m || dir.starts_with(&format!("{m}/")))
                .max_by_key(|(m, _)| m.len());
            if let Some((m, module)) = home {
                let rest = dir[m.len()..].trim_start_matches('/');
                let path =
                    if rest.is_empty() { module.clone() } else { format!("{module}/{rest}") };
                by_import.insert(path, *p);
            }
        }
        for f in files {
            let mut map = HashMap::new();
            for d in named(f.tree.root_node()) {
                if d.kind() != "import_declaration" {
                    continue;
                }
                let mut specs = Vec::new();
                for c in named(d) {
                    if c.kind() == "import_spec" { specs.push(c) } else { specs.extend(named(c)) }
                }
                for s in specs {
                    let Some(p) = field(s, "path") else { continue };
                    let path = unquote(f.text(p)).to_string();
                    let target = match by_import.get(&path) {
                        Some(i) => PkgRef::Repo(*i),
                        None => PkgRef::Ext(path.clone()),
                    };
                    let name = match (field(s, "name"), &target) {
                        (Some(n), _) => f.text(n).to_string(),
                        (None, PkgRef::Repo(i)) => ix.pkgs[*i].name.clone(),
                        (None, _) => default_name(&path),
                    };
                    map.insert(name, target);
                }
            }
            ix.imports.push(map);
        }

        for (i, f) in files.iter().enumerate() {
            for d in named(f.tree.root_node()) {
                match d.kind() {
                    "type_declaration" => named(d).into_iter().for_each(|s| ix.add_type(i, s)),
                    "var_declaration" | "const_declaration" => {
                        for s in named(d) {
                            if s.kind() == "var_spec_list" {
                                named(s).into_iter().for_each(|s| ix.add_vars(i, s));
                            } else {
                                ix.add_vars(i, s);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // Methods need their types to exist.
        for (i, f) in files.iter().enumerate() {
            for d in named(f.tree.root_node()) {
                if matches!(d.kind(), "function_declaration" | "method_declaration") {
                    ix.add_func(i, d);
                }
            }
        }
        for (i, f) in files.iter().enumerate() {
            for d in named(f.tree.root_node()) {
                if d.kind() == "const_declaration" {
                    ix.add_consts(i, d);
                }
            }
        }
        for (i, f) in ix.funcs.iter().enumerate() {
            if f.recv.is_some() {
                ix.methods_by_name.entry(f.name.clone()).or_default().push(i);
            }
        }
        ix.link();
        ix
    }

    fn unique(&mut self, id: String) -> String {
        let n = self.ids.entry(id.clone()).or_insert(0);
        *n += 1;
        if *n == 1 { id } else { format!("{id}#{n}") }
    }

    fn add_type(&mut self, file: usize, spec: Node<'a>) {
        let f = &self.files[file];
        let (Some(n), Some(body)) = (field(spec, "name"), field(spec, "type")) else { return };
        let name = f.text(n).to_string();
        let (mut fields, mut embeds, mut specs) = (Vec::new(), Vec::new(), Vec::new());
        let shape = match body.kind() {
            "struct_type" => {
                for d in named(body).into_iter().flat_map(named) {
                    let Some(ty) = field(d, "type") else { continue };
                    let names = field_all(d, "name");
                    if names.is_empty() {
                        embeds.push(ty);
                    }
                    for n in names {
                        fields.push((f.text(n).to_string(), ty));
                    }
                }
                Shape::Struct
            }
            "interface_type" => {
                for m in named(body) {
                    match m.kind() {
                        "method_elem" => {
                            if let Some(n) = field(m, "name") {
                                specs.push((f.text(n).to_string(), m));
                            }
                        }
                        "type_elem" => embeds.extend(named(m)),
                        _ => {}
                    }
                }
                Shape::Interface
            }
            _ => Shape::Other,
        };
        let id = self.unique(format!("class:{}::{name}", f.path));
        let pkg = self.file_pkg[file];
        self.pkgs[pkg].types.insert(name.clone(), self.types.len());
        self.types.push(TypeInfo {
            id,
            name,
            file,
            node: spec,
            shape,
            body,
            fields,
            embeds,
            methods: HashMap::new(),
            specs,
            consts: Vec::new(),
            embed_ids: Vec::new(),
            impls: Vec::new(),
        });
    }

    fn add_vars(&mut self, file: usize, spec: Node<'a>) {
        let f = &self.files[file];
        let ty = field(spec, "type");
        let values = field(spec, "value").map(named).unwrap_or_default();
        for (i, n) in field_all(spec, "name").into_iter().enumerate() {
            // `var a, b = f()` gives both names the one call
            let value = values.get(i).or(values.first()).copied();
            let name = f.text(n).to_string();
            let pkg = self.file_pkg[file];
            self.pkgs[pkg].vars.insert(name, Var { file, ty, value });
        }
    }

    /// Collects `const ( A Status = iota; B; C )` under the type `Status`.
    fn add_consts(&mut self, file: usize, decl: Node<'a>) {
        let f = &self.files[file];
        let mut current: Option<usize> = None;
        for s in named(decl) {
            let value = field(s, "value");
            if let Some(t) = field(s, "type") {
                current = self.pkgs[self.file_pkg[file]].types.get(f.text(t)).copied();
            } else if value.is_some() {
                current = None;
            }
            let Some(t) = current else { continue };
            for n in field_all(s, "name") {
                let v = value.map(|v| f.text(v).to_string()).unwrap_or_default();
                let name = f.text(n).to_string();
                if name != "_" {
                    self.types[t].consts.push((name, v));
                }
            }
        }
    }

    fn add_func(&mut self, file: usize, n: Node<'a>) {
        let f = &self.files[file];
        let pkg = self.file_pkg[file];
        let Some(nn) = field(n, "name") else { return };
        let name = f.text(nn).to_string();
        let recv = field(n, "receiver").and_then(|r| {
            let (var, ty) = params(Some(r), f).into_iter().next()?;
            let t = *self.pkgs[pkg].types.get(base_name(f, ty)?)?;
            Some((var, t))
        });
        let label = match &recv {
            Some((_, t)) => format!("{}.{name}", self.types[*t].name),
            None => name.clone(),
        };
        let id = self.unique(format!("fn:{}::{label}", f.path));
        let idx = self.funcs.len();
        match &recv {
            Some((_, t)) => {
                self.types[*t].methods.entry(name.clone()).or_insert(idx);
            }
            None if n.kind() == "function_declaration" => {
                self.pkgs[pkg].funcs.entry(name.clone()).or_insert(idx);
            }
            None => {}
        }
        self.funcs.push(FnInfo {
            id,
            label: label.clone(),
            name,
            file,
            recv,
            parent: None,
            node: n,
            params: params(field(n, "parameters"), f),
        });
        if let Some(b) = field(n, "body") {
            self.find_literals(file, idx, &label, b);
        }
    }

    /// Gives inline route handlers an identity of their own.
    fn find_literals(&mut self, file: usize, parent: usize, outer: &str, n: Node<'a>) {
        let f = &self.files[file];
        if n.kind() == "call_expression" {
            let routes = field(n, "function").is_some_and(|x| {
                field(x, "field").is_some_and(|m| ROUTING.contains(&f.text(m)))
            });
            if routes && let Some(args) = field(n, "arguments") {
                let mut found = Vec::new();
                literals_in(args, &mut found);
                for l in found {
                    let id = self.unique(format!("fn:{}::{outer}.func", f.path));
                    let idx = self.funcs.len();
                    self.literals.insert((file, l.id()), idx);
                    self.funcs.push(FnInfo {
                        id,
                        label: "inline handler".into(),
                        name: String::new(),
                        file,
                        recv: None,
                        parent: Some(parent),
                        node: l,
                        params: params(field(l, "parameters"), f),
                    });
                }
            }
        }
        for c in named(n) {
            self.find_literals(file, parent, outer, c);
        }
    }

    // ---- types -------------------------------------------------------------

    /// The repo type a type expression names, pointers and generics aside.
    pub fn type_of(&self, file: usize, n: Node<'a>) -> Option<usize> {
        let f = &self.files[file];
        match n.kind() {
            "type_identifier" | "identifier" => {
                self.pkgs[self.file_pkg[file]].types.get(f.text(n)).copied()
            }
            "qualified_type" => {
                let p = self.imports[file].get(f.text(field(n, "package")?))?;
                match p {
                    PkgRef::Repo(p) => {
                        self.pkgs[*p].types.get(f.text(field(n, "name")?)).copied()
                    }
                    PkgRef::Ext(_) => None,
                }
            }
            "pointer_type" | "parenthesized_type" => self.type_of(file, n.named_child(0)?),
            "generic_type" => self.type_of(file, field(n, "type")?),
            _ => None,
        }
    }

    fn link(&mut self) {
        for i in 0..self.types.len() {
            let t = &self.types[i];
            let ids: Vec<usize> = t
                .embeds
                .iter()
                .filter_map(|e| self.type_of(t.file, *e))
                .filter(|x| *x != i)
                .collect();
            self.types[i].embed_ids = ids;
        }
        // Go interfaces are satisfied by having the methods.
        let wanted: Vec<(usize, Vec<(String, String)>)> = (0..self.types.len())
            .filter(|i| self.types[*i].shape == Shape::Interface)
            .map(|i| (i, self.spec_signatures(i, 0)))
            .filter(|(_, s)| !s.is_empty())
            .collect();
        for (i, specs) in wanted {
            let impls: Vec<usize> = (0..self.types.len())
                .filter(|t| *t != i && self.types[*t].shape != Shape::Interface)
                .filter(|t| {
                    specs.iter().all(|(name, sig)| {
                        self.method_signature(*t, name, 0).is_some_and(|s| s == *sig)
                    })
                })
                .collect();
            self.types[i].impls = impls;
        }
    }

    fn spec_signatures(&self, i: usize, depth: usize) -> Vec<(String, String)> {
        let t = &self.types[i];
        let mut out: Vec<(String, String)> =
            t.specs.iter().map(|(n, m)| (n.clone(), self.signature(t.file, *m))).collect();
        if depth < 6 {
            for e in &t.embed_ids {
                out.extend(self.spec_signatures(*e, depth + 1));
            }
        }
        out
    }

    fn method_signature(&self, t: usize, name: &str, depth: usize) -> Option<String> {
        let info = &self.types[t];
        if let Some(m) = info.methods.get(name) {
            return Some(self.signature(self.funcs[*m].file, self.funcs[*m].node));
        }
        if let Some((_, m)) = info.specs.iter().find(|s| s.0 == name) {
            return Some(self.signature(info.file, *m));
        }
        if depth > 5 {
            return None;
        }
        info.embed_ids.iter().find_map(|e| self.method_signature(*e, name, depth + 1))
    }

    /// Parameter and result types, without package names: `User` and
    /// `model.User` are the same type seen from different packages.
    fn signature(&self, file: usize, n: Node<'a>) -> String {
        let f = &self.files[file];
        let clean = |t: Node| -> String {
            let mut out = String::new();
            let mut word = String::new();
            for c in f.text(t).chars() {
                match c {
                    '.' if !word.is_empty() => word.clear(),
                    c if c.is_alphanumeric() || c == '_' => word.push(c),
                    c => {
                        out.push_str(&word);
                        word.clear();
                        if !c.is_whitespace() {
                            out.push(c);
                        }
                    }
                }
            }
            out.push_str(&word);
            out.replace("interface{}", "any")
        };
        let p: Vec<String> =
            params(field(n, "parameters"), f).into_iter().map(|p| clean(p.1)).collect();
        let r: Vec<String> = results(n).into_iter().map(clean).collect();
        format!("({})({})", p.join(","), r.join(","))
    }

    /// A type's own or promoted method.
    pub fn find_method(&self, t: usize, name: &str) -> Option<usize> {
        self.find_method_at(t, name, 0)
    }

    fn find_method_at(&self, t: usize, name: &str, depth: usize) -> Option<usize> {
        let info = &self.types[t];
        if let Some(m) = info.methods.get(name) {
            return Some(*m);
        }
        if depth > 5 {
            return None;
        }
        info.embed_ids.iter().find_map(|e| self.find_method_at(*e, name, depth + 1))
    }

    /// The interface method `t` has, itself or through an embedded interface:
    /// the interface it is declared in, and its declaration.
    pub fn find_spec(&self, t: usize, name: &str, depth: usize) -> Option<(usize, Node<'a>)> {
        let info = &self.types[t];
        if let Some((_, m)) = info.specs.iter().find(|s| s.0 == name) {
            return Some((t, *m));
        }
        if depth > 5 {
            return None;
        }
        info.embed_ids.iter().find_map(|e| self.find_spec(*e, name, depth + 1))
    }

    /// A struct's own or promoted field, and the file its type is written in.
    pub fn find_field(&self, t: usize, name: &str, depth: usize) -> Option<(usize, Node<'a>)> {
        let info = &self.types[t];
        if let Some((_, ty)) = info.fields.iter().find(|f| f.0 == name) {
            return Some((info.file, *ty));
        }
        // an embedded type is a field named after itself
        for e in &info.embeds {
            if base_name(&self.files[info.file], *e) == Some(name) {
                return Some((info.file, *e));
            }
        }
        if depth > 5 {
            return None;
        }
        info.embed_ids.iter().find_map(|e| self.find_field(*e, name, depth + 1))
    }
}

/// `User` in `*pkg.User[T]`.
pub fn base_name<'f>(f: &'f GoFile, n: Node) -> Option<&'f str> {
    match n.kind() {
        "type_identifier" | "identifier" => Some(f.text(n)),
        "qualified_type" => n.child_by_field_name("name").map(|x| f.text(x)),
        "generic_type" => base_name(f, n.child_by_field_name("type")?),
        _ => base_name(f, n.named_child(0)?),
    }
}

fn literals_in<'a>(n: Node<'a>, out: &mut Vec<Node<'a>>) {
    if n.kind() == "func_literal" {
        out.push(n);
        return;
    }
    for c in named(n) {
        literals_in(c, out);
    }
}
