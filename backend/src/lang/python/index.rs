//! Symbol table: every module, function and class in the repo's Python code, and
//! how names resolve between them.

use crate::ir::ClassKind;
use std::collections::HashMap;
use tree_sitter::{Node, Tree};

pub struct PyFile {
    pub path: String,
    pub src: String,
    pub tree: Tree,
    /// Path split into package parts, `__init__` dropped.
    pub parts: Vec<String>,
    pub is_init: bool,
}

#[derive(Debug, Clone)]
pub struct ImportPath {
    pub level: usize,
    pub parts: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum Sym<'a> {
    Func(usize),
    Class(usize),
    /// `import a.b` binds `a`; `import a.b as c` binds the whole path.
    ImportModule { path: ImportPath, aliased: bool },
    ImportName { path: ImportPath, name: String },
    Var { ann: Option<Node<'a>>, value: Option<Node<'a>> },
}

#[derive(Debug)]
pub struct ParamInfo<'a> {
    pub name: String,
    pub ann: Option<Node<'a>>,
    pub default: Option<Node<'a>>,
}

pub struct FnInfo<'a> {
    pub id: String,
    pub name: String,
    pub file: usize,
    pub class: Option<usize>,
    pub parent: Option<usize>,
    pub node: Node<'a>,
    /// Decorator expressions, `@` stripped.
    pub decorators: Vec<Node<'a>>,
    pub params: Vec<ParamInfo<'a>>,
    pub nested: HashMap<String, usize>,
    pub is_property: bool,
    pub is_static: bool,
    pub is_abstract: bool,
    pub is_generator: bool,
}

pub struct Attr<'a> {
    pub name: String,
    pub ann: Option<Node<'a>>,
    pub value: Option<Node<'a>>,
    /// Function the assignment lives in (`self.x = ...`), or None for the class body.
    pub func: Option<usize>,
}

pub struct ClassInfo<'a> {
    pub id: String,
    pub name: String,
    pub file: usize,
    pub node: Node<'a>,
    pub bases: Vec<Node<'a>>,
    pub keywords: Vec<(String, Node<'a>)>,
    pub decorators: Vec<Node<'a>>,
    pub methods: HashMap<String, usize>,
    pub attrs: Vec<Attr<'a>>,
    pub self_attrs: Vec<Attr<'a>>,
    // Filled in once every file is indexed.
    pub base_ids: Vec<usize>,
    pub ext_bases: Vec<String>,
    pub subclasses: Vec<usize>,
    pub kind: ClassKind,
    pub table: Option<String>,
}

pub struct Index<'a> {
    pub files: &'a [PyFile],
    pub syms: Vec<HashMap<String, Sym<'a>>>,
    pub stars: Vec<Vec<ImportPath>>,
    pub funcs: Vec<FnInfo<'a>>,
    pub classes: Vec<ClassInfo<'a>>,
    pub methods_by_name: HashMap<String, Vec<usize>>,
    by_path: HashMap<String, usize>,
    by_last: HashMap<String, Vec<usize>>,
    ids: HashMap<String, usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModRef {
    File(usize),
    /// A directory without `__init__.py`, as its full dotted path.
    Package(String),
    External(String),
}

#[derive(Clone, Copy)]
struct Scope {
    file: usize,
    class: Option<usize>,
    func: Option<usize>,
}

pub fn named<'a>(n: Node<'a>) -> Vec<Node<'a>> {
    let mut c = n.walk();
    n.named_children(&mut c).filter(|x| x.kind() != "comment").collect()
}

impl PyFile {
    pub fn text(&self, n: Node) -> &str {
        n.utf8_text(self.src.as_bytes()).unwrap_or("")
    }
}

impl<'a> Index<'a> {
    pub fn build(files: &'a [PyFile]) -> Self {
        let mut ix = Index {
            files,
            syms: vec![HashMap::new(); files.len()],
            stars: vec![Vec::new(); files.len()],
            funcs: Vec::new(),
            classes: Vec::new(),
            methods_by_name: HashMap::new(),
            by_path: HashMap::new(),
            by_last: HashMap::new(),
            ids: HashMap::new(),
        };
        for (i, f) in files.iter().enumerate() {
            ix.by_path.insert(f.parts.join("."), i);
            if let Some(l) = f.parts.last() {
                ix.by_last.entry(l.clone()).or_default().push(i);
            }
        }
        for (i, f) in files.iter().enumerate() {
            let scope = Scope { file: i, class: None, func: None };
            ix.block(f.tree.root_node(), scope, "");
        }
        for (i, f) in ix.funcs.iter().enumerate() {
            if f.class.is_some() {
                ix.methods_by_name.entry(f.name.clone()).or_default().push(i);
            }
        }
        ix
    }

    fn unique(&mut self, id: String) -> String {
        let n = self.ids.entry(id.clone()).or_insert(0);
        *n += 1;
        if *n == 1 { id } else { format!("{id}#{n}") }
    }

    fn block(&mut self, block: Node<'a>, s: Scope, qual: &str) {
        for n in named(block) {
            self.statement(n, s, qual, Vec::new());
        }
    }

    fn statement(&mut self, n: Node<'a>, s: Scope, qual: &str, decorators: Vec<Node<'a>>) {
        match n.kind() {
            "decorated_definition" => {
                let decs = named(n)
                    .into_iter()
                    .filter(|c| c.kind() == "decorator")
                    .filter_map(|c| c.named_child(0))
                    .collect();
                if let Some(d) = n.child_by_field_name("definition") {
                    self.statement(d, s, qual, decs);
                }
            }
            "function_definition" => self.function(n, s, qual, decorators),
            "class_definition" => self.class(n, s, qual, decorators),
            "import_statement" => self.import(n, s.file),
            "import_from_statement" => self.import_from(n, s.file),
            "type_alias_statement" => {
                let c = named(n);
                if let (Some(l), Some(r)) = (c.first(), c.get(1)) {
                    let name = self.files[s.file].text(*l).to_string();
                    self.syms[s.file].insert(name, Sym::Var { ann: None, value: Some(*r) });
                }
            }
            "expression_statement" => {
                for c in named(n) {
                    if c.kind() == "assignment" {
                        self.assignment(c, s);
                    }
                }
            }
            // if / try / with / for / while / match: same scope, keep looking
            _ => self.block(n, s, qual),
        }
    }

    fn assignment(&mut self, n: Node<'a>, s: Scope) {
        let (ann, value) = (n.child_by_field_name("type"), n.child_by_field_name("right"));
        let Some(left) = n.child_by_field_name("left") else { return };
        // a = b = c
        if let Some(v) = value
            && v.kind() == "assignment"
        {
            self.assignment(v, s);
        }
        let f = &self.files[s.file];
        match (left.kind(), s.func, s.class) {
            ("identifier", None, None) => {
                let name = f.text(left).to_string();
                let keep = match self.syms[s.file].get(&name) {
                    Some(Sym::Func(_) | Sym::Class(_)) => true,
                    Some(Sym::Var { value: Some(old), .. }) => {
                        value.is_none_or(|v| v.kind() == "none") && old.kind() != "none"
                    }
                    Some(Sym::ImportName { .. } | Sym::ImportModule { .. }) => {
                        value.is_none_or(|v| v.kind() == "none")
                    }
                    _ => false,
                };
                if !keep {
                    self.syms[s.file].insert(name, Sym::Var { ann, value });
                }
            }
            ("identifier", None, Some(c)) => {
                let name = f.text(left).to_string();
                self.classes[c].attrs.push(Attr { name, ann, value, func: None });
            }
            ("attribute", Some(func), Some(c)) => {
                let obj = left.child_by_field_name("object");
                let is_self = obj.is_some_and(|o| {
                    let t = f.text(o);
                    self.funcs[func].params.first().is_some_and(|p| p.name == t)
                });
                if is_self && let Some(a) = left.child_by_field_name("attribute") {
                    let name = f.text(a).to_string();
                    let attrs = &mut self.classes[c].self_attrs;
                    let dull = value.is_none_or(|v| v.kind() == "none") && ann.is_none();
                    match attrs.iter().position(|x| x.name == name) {
                        None => attrs.push(Attr { name, ann, value, func: Some(func) }),
                        Some(i) => {
                            let old = &attrs[i];
                            let old_dull =
                                old.ann.is_none() && old.value.is_none_or(|v| v.kind() == "none");
                            if old_dull && !dull {
                                attrs[i] = Attr { name, ann, value, func: Some(func) };
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn function(&mut self, n: Node<'a>, s: Scope, qual: &str, decorators: Vec<Node<'a>>) {
        let f = &self.files[s.file];
        let Some(nn) = n.child_by_field_name("name") else { return };
        let name = f.text(nn).to_string();
        let q = if qual.is_empty() { name.clone() } else { format!("{qual}.{name}") };
        let dec_has = |k: &str| {
            decorators.iter().any(|d| {
                let t = f.text(*d);
                t == k || t.ends_with(&format!(".{k}")) || t.starts_with(&format!("{k}("))
            })
        };
        let is_property = dec_has("property") || dec_has("cached_property") || dec_has("computed_field");
        let is_static = dec_has("staticmethod");
        let body = n.child_by_field_name("body");
        let is_abstract = dec_has("abstractmethod") || body.is_some_and(|b| is_stub_body(b, f));
        let is_generator = body.is_some_and(has_yield);
        // `class` on a FnInfo means "is a method", so a function nested in a method is not one.
        let class = if s.func.is_none() { s.class } else { None };
        let id = self.unique(format!("fn:{}::{}", f.path, q));
        let idx = self.funcs.len();
        self.funcs.push(FnInfo {
            id,
            name: name.clone(),
            file: s.file,
            class,
            parent: s.func,
            node: n,
            decorators,
            params: params(n, f),
            nested: HashMap::new(),
            is_property,
            is_static,
            is_abstract,
            is_generator,
        });
        match (s.func, s.class) {
            (Some(p), _) => {
                self.funcs[p].nested.insert(name, idx);
            }
            (None, Some(c)) => {
                // keep the getter when a setter redefines the name
                self.classes[c].methods.entry(name).or_insert(idx);
            }
            (None, None) => {
                self.syms[s.file].insert(name, Sym::Func(idx));
            }
        }
        if let Some(b) = body {
            self.block(b, Scope { func: Some(idx), ..s }, &q);
        }
    }

    fn class(&mut self, n: Node<'a>, s: Scope, qual: &str, decorators: Vec<Node<'a>>) {
        let f = &self.files[s.file];
        let Some(nn) = n.child_by_field_name("name") else { return };
        let name = f.text(nn).to_string();
        let q = if qual.is_empty() { name.clone() } else { format!("{qual}.{name}") };
        let (mut bases, mut keywords) = (Vec::new(), Vec::new());
        if let Some(sup) = n.child_by_field_name("superclasses") {
            for c in named(sup) {
                if c.kind() == "keyword_argument" {
                    if let (Some(k), Some(v)) =
                        (c.child_by_field_name("name"), c.child_by_field_name("value"))
                    {
                        keywords.push((f.text(k).to_string(), v));
                    }
                } else {
                    bases.push(c);
                }
            }
        }
        let id = self.unique(format!("class:{}::{}", f.path, q));
        let idx = self.classes.len();
        self.classes.push(ClassInfo {
            id,
            name: name.clone(),
            file: s.file,
            node: n,
            bases,
            keywords,
            decorators,
            methods: HashMap::new(),
            attrs: Vec::new(),
            self_attrs: Vec::new(),
            base_ids: Vec::new(),
            ext_bases: Vec::new(),
            subclasses: Vec::new(),
            kind: ClassKind::Class,
            table: None,
        });
        if s.func.is_none() && s.class.is_none() {
            self.syms[s.file].insert(name, Sym::Class(idx));
        }
        if let Some(b) = n.child_by_field_name("body") {
            self.block(b, Scope { class: Some(idx), func: None, ..s }, &q);
        }
    }

    // Imports inside functions are registered on the module too: names rarely
    // clash, and it keeps lookups simple.
    fn import(&mut self, n: Node<'a>, file: usize) {
        let f = &self.files[file];
        for c in named(n) {
            let (dotted, alias) = match c.kind() {
                "aliased_import" => (
                    c.child_by_field_name("name"),
                    c.child_by_field_name("alias").map(|a| f.text(a).to_string()),
                ),
                _ => (Some(c), None),
            };
            let Some(d) = dotted else { continue };
            let parts: Vec<String> = f.text(d).split('.').map(str::to_string).collect();
            let aliased = alias.is_some();
            let bind = alias.unwrap_or_else(|| parts[0].clone());
            let path = ImportPath { level: 0, parts };
            self.syms[file]
                .entry(bind)
                .or_insert(Sym::ImportModule { path, aliased });
        }
    }

    fn import_from(&mut self, n: Node<'a>, file: usize) {
        let f = &self.files[file];
        let Some(m) = n.child_by_field_name("module_name") else { return };
        let text = f.text(m);
        let level = text.chars().take_while(|c| *c == '.').count();
        let rest = text.trim_start_matches('.').trim();
        let parts: Vec<String> = if rest.is_empty() {
            Vec::new()
        } else {
            rest.split('.').map(|p| p.trim().to_string()).collect()
        };
        let path = ImportPath { level, parts };
        for c in named(n) {
            if c.id() == m.id() {
                continue;
            }
            let (name, alias) = match c.kind() {
                "wildcard_import" => {
                    self.stars[file].push(path.clone());
                    continue;
                }
                "aliased_import" => (
                    c.child_by_field_name("name").map(|x| f.text(x)).unwrap_or(""),
                    c.child_by_field_name("alias").map(|x| f.text(x)).unwrap_or(""),
                ),
                _ => (f.text(c), f.text(c)),
            };
            let sym = Sym::ImportName { path: path.clone(), name: name.to_string() };
            let slot = self.syms[file].entry(alias.to_string());
            slot.or_insert(sym);
        }
    }

    /// Where an import written in `from` points.
    pub fn resolve_module(&self, from: usize, p: &ImportPath) -> ModRef {
        let me = &self.files[from];
        if p.level > 0 {
            let drop = if me.is_init { p.level - 1 } else { p.level };
            let keep = me.parts.len().saturating_sub(drop);
            let mut full = me.parts[..keep].to_vec();
            full.extend(p.parts.iter().cloned());
            return self.exact(&full.join("."));
        }
        let Some(last) = p.parts.last() else {
            return ModRef::External(String::new());
        };
        let dir_len = if me.is_init { me.parts.len() } else { me.parts.len().saturating_sub(1) };
        let dir = &me.parts[..dir_len];
        // Score a candidate by how close the import root sits to the importer.
        let score = |full: &[String]| -> Option<usize> {
            if !full.ends_with(&p.parts) {
                return None;
            }
            let root = &full[..full.len() - p.parts.len()];
            let common = root.iter().zip(dir).take_while(|(a, b)| a == b).count();
            let is_ancestor = common == root.len();
            let ends_src = root.last().is_some_and(|r| r == "src" || r == "lib");
            if is_ancestor {
                Some(1000 + common)
            } else if ends_src || p.parts.len() >= 2 {
                Some(common)
            } else {
                None
            }
        };
        let best = self
            .by_last
            .get(last)
            .into_iter()
            .flatten()
            .filter_map(|i| score(&self.files[*i].parts).map(|s| (s, *i)))
            .max();
        if let Some((_, i)) = best {
            return ModRef::File(i);
        }
        // Namespace package: some file lives below that directory.
        let mut best: Option<(usize, String)> = None;
        for f in self.files {
            for w in f.parts.windows(p.parts.len()).enumerate() {
                if w.1 == p.parts.as_slice() && w.0 + p.parts.len() < f.parts.len() {
                    let full = &f.parts[..w.0 + p.parts.len()];
                    if let Some(s) = score(full)
                        && best.as_ref().is_none_or(|b| s > b.0)
                    {
                        best = Some((s, full.join(".")));
                    }
                }
            }
        }
        match best {
            Some((_, full)) => ModRef::Package(full),
            None => ModRef::External(p.parts.join(".")),
        }
    }

    pub fn exact(&self, full: &str) -> ModRef {
        match self.by_path.get(full) {
            Some(i) => ModRef::File(*i),
            None => ModRef::Package(full.to_string()),
        }
    }

    pub fn submodule(&self, full: &str) -> Option<ModRef> {
        if let Some(i) = self.by_path.get(full) {
            return Some(ModRef::File(*i));
        }
        let pre = format!("{full}.");
        self.by_path
            .keys()
            .any(|k| k.starts_with(&pre))
            .then(|| ModRef::Package(full.to_string()))
    }

    /// Ancestors of a class in lookup order, itself first.
    pub fn mro(&self, c: usize) -> Vec<usize> {
        let mut out = vec![c];
        let mut i = 0;
        while i < out.len() {
            for b in &self.classes[out[i]].base_ids {
                if !out.contains(b) {
                    out.push(*b);
                }
            }
            i += 1;
        }
        out
    }

    pub fn descendants(&self, c: usize) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        let mut stack = self.classes[c].subclasses.clone();
        while let Some(x) = stack.pop() {
            if x != c && !out.contains(&x) {
                out.push(x);
                stack.extend(&self.classes[x].subclasses);
            }
        }
        out.sort();
        out
    }

    pub fn find_method(&self, c: usize, name: &str) -> Option<usize> {
        self.mro(c)
            .into_iter()
            .find_map(|k| self.classes[k].methods.get(name).copied())
    }

    pub fn has_ext_base(&self, c: usize, pred: impl Fn(&str) -> bool) -> bool {
        self.mro(c)
            .into_iter()
            .any(|k| self.classes[k].ext_bases.iter().any(|b| pred(b)))
    }
}

fn is_stub_body(b: Node, f: &PyFile) -> bool {
    let body: Vec<_> = named(b)
        .into_iter()
        .filter(|n| {
            !(n.kind() == "expression_statement"
                && n.named_child(0).is_some_and(|c| c.kind() == "string"))
        })
        .collect();
    match body.as_slice() {
        [n] => match n.kind() {
            "pass_statement" => true,
            "expression_statement" => n.named_child(0).is_some_and(|c| c.kind() == "ellipsis"),
            "raise_statement" => f.text(*n).contains("NotImplementedError"),
            _ => false,
        },
        _ => false,
    }
}

fn has_yield(n: Node) -> bool {
    if n.kind() == "yield" {
        return true;
    }
    if matches!(n.kind(), "function_definition" | "class_definition" | "lambda") {
        return false;
    }
    named(n).into_iter().any(has_yield)
}

fn params<'a>(n: Node<'a>, f: &PyFile) -> Vec<ParamInfo<'a>> {
    let Some(list) = n.child_by_field_name("parameters") else { return Vec::new() };
    let mut out = Vec::new();
    for p in named(list) {
        let ann = p.child_by_field_name("type");
        let default = p.child_by_field_name("value");
        let name = match p.kind() {
            "identifier" | "list_splat_pattern" | "dictionary_splat_pattern" => f.text(p),
            "default_parameter" | "typed_default_parameter" => {
                p.child_by_field_name("name").map(|x| f.text(x)).unwrap_or("")
            }
            "typed_parameter" => p.named_child(0).map(|x| f.text(x)).unwrap_or(""),
            _ => continue,
        };
        if !name.is_empty() {
            out.push(ParamInfo { name: name.to_string(), ann, default });
        }
    }
    out
}
