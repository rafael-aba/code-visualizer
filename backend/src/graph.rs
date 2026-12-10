//! Turns a `Program` into the chart: everything reachable from an endpoint.

use crate::ir::*;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

/// What a pull request did to something. Absent when nothing, or when this is
/// not a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Added,
    Changed,
    Removed,
}

#[derive(Debug, Serialize)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    /// Every class any contract on the chart mentions, by id.
    pub models: BTreeMap<String, Model>,
    /// How the models a pull request changed looked before it.
    #[serde(rename = "modelsBefore", skip_serializing_if = "BTreeMap::is_empty")]
    pub models_before: BTreeMap<String, Model>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Model {
    pub name: String,
    pub kind: ClassKind,
    pub file: String,
    pub line: usize,
    pub fields: Vec<Field>,
    /// Maps to a database table.
    #[serde(skip)]
    pub is_table: bool,
}

#[derive(Debug, Serialize)]
pub struct Node {
    pub id: String,
    pub label: String,
    pub service: String,
    #[serde(flatten)]
    pub loc: Option<Loc>,
    #[serde(flatten)]
    pub kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Change>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Loc {
    pub file: String,
    pub line: usize,
    pub end_line: usize,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Kind {
    Endpoint { method: String, path: String },
    Function,
    Class {
        #[serde(rename = "classKind")]
        class_kind: ClassKind,
    },
    Database { engine: Engine, tables: Vec<Table> },
    Http { requests: Vec<Request> },
}

#[derive(Debug, Serialize)]
pub struct Table {
    /// Absent when the analyzer could not tell which table is hit.
    pub name: Option<String>,
    pub fields: Vec<Field>,
    pub uses: Vec<TableUse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Change>,
    /// Columns before the pull request, if it changed them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Vec<Field>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableUse {
    /// Block that touches the table.
    pub node: String,
    pub op: Op,
    pub certain: bool,
    pub file: String,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Request {
    pub node: String,
    pub method: String,
    pub url: String,
    pub file: String,
    pub line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Change>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    Call,
    Class,
    Database,
    Http,
}

#[derive(Debug, Serialize)]
pub struct Edge {
    pub id: String,
    pub source: String,
    pub target: String,
    pub kind: EdgeKind,
    /// False when the target is a guess; drawn dashed.
    pub certain: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<Param>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returns: Option<TypeRef>,
    /// For class edges: how the function uses the class.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<How>,
    /// For database edges.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<EdgeTable>,
    /// For HTTP edges.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<Request>,
    pub sites: Vec<Site>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Change>,
    /// The contract before the pull request, if it changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Contract>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Contract {
    pub params: Vec<Param>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returns: Option<TypeRef>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<How>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EdgeTable {
    pub name: Option<String>,
    pub op: Op,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Change>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Site {
    pub file: String,
    pub line: usize,
    pub text: String,
}

struct Builder<'a> {
    functions: HashMap<&'a str, &'a Function>,
    classes: HashMap<&'a str, &'a Class>,
    /// Handler function id -> its endpoint block ids.
    handlers: HashMap<&'a str, Vec<String>>,
    by_table: HashMap<(&'a str, &'a str), &'a Class>,
    engines: &'a HashMap<String, Option<Engine>>,
    /// When set, nothing outside it goes on the chart.
    universe: Option<&'a BTreeSet<String>>,
    nodes: BTreeMap<String, Node>,
    order: Vec<String>,
    edges: Vec<Edge>,
    edge_ix: HashMap<(String, String), usize>,
}

pub fn build(p: &Program) -> Graph {
    build_within(p, None)
}

/// Charts everything reachable from an endpoint or, given a universe of block
/// ids, exactly those blocks (as far as they exist) and what connects them.
pub fn build_within(p: &Program, universe: Option<&BTreeSet<String>>) -> Graph {
    let mut b = Builder {
        functions: p.functions.iter().map(|f| (f.id.as_str(), f)).collect(),
        classes: p.classes.iter().map(|c| (c.id.as_str(), c)).collect(),
        handlers: HashMap::new(),
        by_table: HashMap::new(),
        engines: &p.engines,
        universe,
        nodes: BTreeMap::new(),
        order: Vec::new(),
        edges: Vec::new(),
        edge_ix: HashMap::new(),
    };
    for c in &p.classes {
        if let Some(t) = &c.table {
            b.by_table.insert((c.service.as_str(), t.as_str()), c);
        }
    }
    let mut eps: Vec<&Endpoint> = p.endpoints.iter().collect();
    eps.sort_by_key(|e| {
        let f = b.functions.get(e.handler.as_str());
        (
            e.service.clone(),
            f.map(|f| f.file.clone()),
            f.map(|f| f.line),
            e.path.clone(),
            e.method.clone(),
        )
    });
    let ep_id = |e: &Endpoint| format!("ep:{} {}|{}", e.method, e.path, e.handler);
    for e in &eps {
        b.handlers.entry(e.handler.as_str()).or_default().push(ep_id(e));
        let Some(f) = b.functions.get(e.handler.as_str()).copied() else { continue };
        b.add(Node {
            id: ep_id(e),
            label: f.label.clone(),
            service: e.service.clone(),
            loc: Some(loc(f)),
            kind: Kind::Endpoint { method: e.method.clone(), path: e.path.clone() },
            change: None,
        });
    }

    let mut queue: VecDeque<String> = VecDeque::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for e in &eps {
        let Some(f) = b.functions.get(e.handler.as_str()).copied() else { continue };
        let id = ep_id(e);
        b.expand(&id, f, &mut queue);
        for c in &e.extra_calls {
            b.call(&id, f, c, &mut queue);
        }
        if let Some(r) = &e.response {
            for m in &r.models {
                b.class(&id, f, m, How::Returns, f.line);
            }
        }
    }
    // Blocks asked for that no endpoint leads to any more.
    for f in &p.functions {
        let wanted = universe.is_some_and(|u| u.contains(&f.id));
        if wanted && !b.handlers.contains_key(f.id.as_str()) {
            queue.push_back(f.id.clone());
        }
    }
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(f) = b.functions.get(id.as_str()).copied() else { continue };
        if !b.allowed(&id) {
            continue;
        }
        b.add(Node {
            id: id.clone(),
            label: f.label.clone(),
            service: f.service.clone(),
            loc: Some(loc(f)),
            kind: Kind::Function,
            change: None,
        });
        b.expand(&id, f, &mut queue);
    }
    b.finish(p)
}

fn loc(f: &Function) -> Loc {
    Loc { file: f.file.clone(), line: f.line, end_line: f.end_line }
}

impl<'a> Builder<'a> {
    fn allowed(&self, id: &str) -> bool {
        self.universe.is_none_or(|u| u.contains(id))
    }

    fn add(&mut self, n: Node) {
        if self.allowed(&n.id) && !self.nodes.contains_key(&n.id) {
            self.order.push(n.id.clone());
            self.nodes.insert(n.id.clone(), n);
        }
    }

    fn edge(&mut self, source: &str, target: &str, kind: EdgeKind, certain: bool) -> Option<&mut Edge> {
        if !self.allowed(target) {
            return None;
        }
        let key = (source.to_string(), target.to_string());
        let i = match self.edge_ix.get(&key) {
            Some(i) => *i,
            None => {
                let i = self.edges.len();
                self.edges.push(Edge {
                    id: format!("{source}=>{target}"),
                    source: source.to_string(),
                    target: target.to_string(),
                    kind,
                    certain: false,
                    params: Vec::new(),
                    returns: None,
                    uses: Vec::new(),
                    tables: Vec::new(),
                    requests: Vec::new(),
                    sites: Vec::new(),
                    change: None,
                    before: None,
                });
                self.edge_ix.insert(key, i);
                i
            }
        };
        let e = &mut self.edges[i];
        e.certain |= certain;
        Some(e)
    }

    fn call(&mut self, from: &str, f: &Function, c: &Call, queue: &mut VecDeque<String>) {
        let Some(target) = self.functions.get(c.target.as_str()).copied() else { return };
        // Another endpoint's handler is that endpoint's block, not a new one.
        let targets = match self.handlers.get(c.target.as_str()) {
            Some(eps) => eps.clone(),
            None => {
                queue.push_back(c.target.clone());
                vec![c.target.clone()]
            }
        };
        for t in targets {
            if t == from {
                continue;
            }
            let Some(e) = self.edge(from, &t, EdgeKind::Call, c.certain) else { continue };
            e.params = target.params.clone();
            e.returns = Some(target.returns.clone());
            push_site(e, &f.file, c.line, &c.text);
        }
    }

    fn class(&mut self, from: &str, f: &Function, id: &str, how: How, line: usize) {
        let Some(c) = self.classes.get(id).copied() else { return };
        self.add(Node {
            id: c.id.clone(),
            label: c.name.clone(),
            service: c.service.clone(),
            loc: Some(Loc { file: c.file.clone(), line: c.line, end_line: c.end_line }),
            kind: Kind::Class { class_kind: c.kind },
            change: None,
        });
        let Some(e) = self.edge(from, &c.id, EdgeKind::Class, true) else { return };
        if !e.uses.contains(&how) {
            e.uses.push(how);
        }
        push_site(e, &f.file, line, "");
    }

    /// Adds everything one function touches.
    fn expand(&mut self, from: &str, f: &'a Function, queue: &mut VecDeque<String>) {
        for c in &f.calls {
            if c.target != f.id {
                self.call(from, f, c, queue);
            }
        }
        for u in &f.class_uses {
            self.class(from, f, &u.class, u.how, u.line);
        }
        for a in &f.db {
            self.database(from, f, a);
        }
        for h in &f.http {
            self.http(from, f, h);
        }
    }

    fn database(&mut self, from: &str, f: &Function, a: &DbAccess) {
        let engine = a
            .engine
            .or_else(|| self.engines.get(&f.service).copied().flatten())
            .unwrap_or(Engine::Unknown);
        let id = format!("db:{}:{:?}", f.service, engine);
        self.add(Node {
            id: id.clone(),
            label: engine.label().to_string(),
            service: f.service.clone(),
            loc: None,
            kind: Kind::Database { engine, tables: Vec::new() },
            change: None,
        });
        let fields = a
            .table
            .as_deref()
            .and_then(|t| self.by_table.get(&(f.service.as_str(), t)))
            .map(|c| c.fields.clone())
            .unwrap_or_default();
        if let Some(Node { kind: Kind::Database { tables, .. }, .. }) = self.nodes.get_mut(&id) {
            let i = match tables.iter().position(|t| t.name == a.table) {
                Some(i) => i,
                None => {
                    tables.push(Table {
                        name: a.table.clone(),
                        fields,
                        uses: Vec::new(),
                        change: None,
                        before: None,
                    });
                    tables.len() - 1
                }
            };
            tables[i].uses.push(TableUse {
                node: from.to_string(),
                op: a.op,
                certain: a.certain,
                file: f.file.clone(),
                line: a.line,
                text: a.text.clone(),
            });
        }
        let Some(e) = self.edge(from, &id, EdgeKind::Database, a.certain) else { return };
        if !e.tables.iter().any(|t| t.name == a.table && t.op == a.op) {
            e.tables.push(EdgeTable { name: a.table.clone(), op: a.op, change: None });
        }
        push_site(e, &f.file, a.line, &a.text);
    }

    fn http(&mut self, from: &str, f: &Function, h: &HttpCall) {
        let host = host_of(&h.url);
        let id = format!("http:{}:{host}", f.service);
        self.add(Node {
            id: id.clone(),
            label: host,
            service: f.service.clone(),
            loc: None,
            kind: Kind::Http { requests: Vec::new() },
            change: None,
        });
        let r = Request {
            node: from.to_string(),
            method: h.method.clone(),
            url: h.url.clone(),
            file: f.file.clone(),
            line: h.line,
            change: None,
        };
        if let Some(Node { kind: Kind::Http { requests }, .. }) = self.nodes.get_mut(&id) {
            requests.push(r.clone());
        }
        let Some(e) = self.edge(from, &id, EdgeKind::Http, true) else { return };
        e.requests.push(r);
        push_site(e, &f.file, h.line, &h.text);
    }

    fn finish(mut self, p: &Program) -> Graph {
        for n in self.nodes.values_mut() {
            if let Kind::Database { tables, .. } = &mut n.kind {
                sort_tables(tables);
            }
        }
        // Models reachable from any contract shown, following field types.
        let mut want: Vec<String> = Vec::new();
        for e in &self.edges {
            want.extend(e.params.iter().flat_map(|p| p.ty.models.clone()));
            want.extend(e.returns.iter().flat_map(|r| r.models.clone()));
            if e.kind == EdgeKind::Class {
                want.push(e.target.clone());
            }
        }
        let mut models = BTreeMap::new();
        while let Some(id) = want.pop() {
            if models.contains_key(&id) {
                continue;
            }
            let Some(c) = self.classes.get(id.as_str()) else { continue };
            want.extend(c.fields.iter().flat_map(|f| f.ty.models.clone()));
            models.insert(
                id,
                Model {
                    name: c.name.clone(),
                    kind: c.kind,
                    file: c.file.clone(),
                    line: c.line,
                    fields: c.fields.clone(),
                    is_table: c.table.is_some(),
                },
            );
        }
        let mut nodes = Vec::new();
        for id in &self.order {
            nodes.extend(self.nodes.remove(id));
        }
        Graph {
            nodes,
            edges: self.edges,
            models,
            models_before: BTreeMap::new(),
            warnings: p.warnings.clone(),
        }
    }
}

/// Named tables alphabetically, the unknown one last.
pub fn sort_tables(tables: &mut [Table]) {
    tables.sort_by(|a, b| (a.name.is_none(), &a.name).cmp(&(b.name.is_none(), &b.name)));
}

fn push_site(e: &mut Edge, file: &str, line: usize, text: &str) {
    let s = Site { file: file.to_string(), line, text: text.to_string() };
    if !e.sites.contains(&s) {
        e.sites.push(s);
    }
}

const UNKNOWN_HOST: &str = "Unknown service";

/// `https://api.stripe.com/v1/x` -> `api.stripe.com`; `{settings.URL}/x` -> `settings.URL`.
fn host_of(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((_, r)) => (true, r),
        None => (false, url),
    };
    if let Some(r) = rest.strip_prefix('{') {
        // A setting name says which service it is; a local called `url` does not.
        let var = r.split('}').next().unwrap_or("");
        let is_path = var.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.');
        let telling = var.contains('.') || var.chars().any(|c| c.is_uppercase());
        return if is_path && telling { var.into() } else { UNKNOWN_HOST.into() };
    }
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or("");
    if !scheme || host.is_empty() {
        return UNKNOWN_HOST.into();
    }
    host.to_string()
}

#[cfg(test)]
mod tests {
    use super::host_of;

    #[test]
    fn hosts() {
        assert_eq!(host_of("https://api.stripe.com/v1"), "api.stripe.com");
        assert_eq!(host_of("{settings.API}/v1"), "settings.API");
        assert_eq!(host_of("{url}/v1"), "Unknown service");
        assert_eq!(host_of("{c[\"url\"]}/v1"), "Unknown service");
        assert_eq!(host_of("/relative"), "Unknown service");
    }
}
