//! Charts a pull request: the code after it, with what it changed marked, plus
//! whatever it removed.

use crate::graph::{Change, Contract, Edge, EndpointContract, EdgeKind, EdgeTable, Graph, Kind, Model, Table};
use crate::graph::{build, build_within, sort_tables};
use crate::ir::{ClassKind, Field, Program};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub fn chart(before: &Program, after: &Program) -> Graph {
    // Both charts cover every block that either version shows. Otherwise code
    // that merely stopped being called would look deleted.
    let universe: BTreeSet<String> = [before, after]
        .iter()
        .flat_map(|p| build(p).nodes)
        .map(|n| n.id)
        .collect();
    let old = build_within(before, Some(&universe));
    let new = build_within(after, Some(&universe));
    merge(old, new, &sources(before), &sources(after))
}

/// Fingerprint of every function, by id.
fn sources(p: &Program) -> HashMap<&str, u64> {
    p.functions.iter().map(|f| (f.id.as_str(), f.hash)).collect()
}

fn merge(old: Graph, new: Graph, was: &HashMap<&str, u64>, is: &HashMap<&str, u64>) -> Graph {
    let (old_models, mut models) = (old.models, new.models);
    let changed_models = changed_models(&old_models, &models);

    // ---- blocks
    let mut nodes = new.nodes;
    let at: HashMap<String, usize> =
        nodes.iter().enumerate().map(|(i, n)| (n.id.clone(), i)).collect();
    let old_ids: HashSet<String> = old.nodes.iter().map(|n| n.id.clone()).collect();
    for n in &mut nodes {
        // An endpoint is as changed as the function that handles it.
        let code = n.id.split_once('|').map(|x| x.1).unwrap_or(&n.id);
        n.change = match &mut n.kind {
            Kind::Database { .. } | Kind::Http { .. } | Kind::Endpoint { .. }
                if !old_ids.contains(&n.id) =>
            {
                mark_all(&mut n.kind, Change::Added);
                Some(Change::Added)
            }
            Kind::Database { .. } | Kind::Http { .. } => None,
            _ => match (was.get(code), is.get(code)) {
                (None, _) => Some(Change::Added),
                (a, b) if a != b => Some(Change::Changed),
                _ => None,
            },
        };
    }
    for mut n in old.nodes {
        let Some(i) = at.get(&n.id) else {
            n.change = Some(Change::Removed);
            mark_all(&mut n.kind, Change::Removed);
            nodes.push(n);
            continue;
        };
        let m = &mut nodes[*i];
        match (n.kind, &mut m.kind) {
            (Kind::Database { tables: old, .. }, Kind::Database { tables, .. }) => {
                if merge_tables(old, tables) {
                    m.change = Some(Change::Changed);
                }
            }
            (Kind::Http { requests: old }, Kind::Http { requests }) => {
                let key = |r: &crate::graph::Request| (r.method.clone(), r.url.clone());
                let had: HashSet<_> = old.iter().map(key).collect();
                let has: HashSet<_> = requests.iter().map(key).collect();
                for r in requests.iter_mut().filter(|r| !had.contains(&key(r))) {
                    r.change = Some(Change::Added);
                }
                for mut r in old.into_iter().filter(|r| !has.contains(&key(r))) {
                    r.change = Some(Change::Removed);
                    requests.push(r);
                }
                if had != has {
                    m.change = Some(Change::Changed);
                }
            }
            (
                Kind::Endpoint { contract: then, .. },
                Kind::Endpoint { contract: now, before, .. },
            ) => {
                // Its models are on no arrow, so the API itself says they changed.
                let of = |c: &EndpointContract| -> Vec<String> {
                    let sent = c.request.iter().flat_map(|p| p.ty.models.clone());
                    sent.chain(c.response.iter().flat_map(|r| r.models.clone())).collect()
                };
                let models = of(&then).iter().chain(&of(now)).any(|m| changed_models.contains(m));
                if then != *now || models {
                    m.change.get_or_insert(Change::Changed);
                }
                if then != *now {
                    *before = Some(then);
                }
            }
            _ => {}
        }
    }
    // Removed APIs go next to the ones they used to sit beside.
    nodes.sort_by_key(|n| match (&n.kind, &n.loc) {
        (Kind::Endpoint { .. }, Some(l)) => (false, n.service.clone(), l.file.clone(), l.line),
        _ => (true, String::new(), String::new(), 0),
    });

    // ---- arrows
    let mut changed_tables: HashSet<(&str, &str)> = HashSet::new();
    for n in &nodes {
        if let Kind::Database { tables, .. } = &n.kind {
            for t in tables.iter().filter(|t| t.change == Some(Change::Changed)) {
                changed_tables.extend(t.name.as_deref().map(|name| (n.id.as_str(), name)));
            }
        }
    }
    let mut edges = new.edges;
    let at: HashMap<String, usize> =
        edges.iter().enumerate().map(|(i, e)| (e.id.clone(), i)).collect();
    let old_ids: HashSet<String> = old.edges.iter().map(|e| e.id.clone()).collect();
    for e in edges.iter_mut().filter(|e| !old_ids.contains(&e.id)) {
        e.change = Some(Change::Added);
    }
    for mut o in old.edges {
        let Some(i) = at.get(&o.id) else {
            o.change = Some(Change::Removed);
            edges.push(o);
            continue;
        };
        let e = &mut edges[*i];
        let mut changed = match e.kind {
            EdgeKind::Call => mentioned(e).chain(mentioned(&o)).any(|m| changed_models.contains(m)),
            EdgeKind::Database => e.tables.iter().any(|t| {
                t.name.as_deref().is_some_and(|n| changed_tables.contains(&(e.target.as_str(), n)))
            }),
            EdgeKind::Http => false,
        };
        changed |= merge_edge_tables(&o.tables, &mut e.tables);
        changed |= merge_requests(&o, e);
        let (then, now) = (contract(&mut o), contract_ref(e));
        if then != now {
            changed = true;
            e.before = Some(then);
        }
        if changed {
            e.change = Some(Change::Changed);
        }
    }

    // ---- models
    let mut models_before = BTreeMap::new();
    for (id, m) in old_models {
        match models.get(&id) {
            Some(now) if now.fields != m.fields => {
                models_before.insert(id, m);
            }
            Some(_) => {}
            None => {
                models.insert(id, m);
            }
        }
    }
    Graph { nodes, edges, models, models_before, warnings: new.warnings }
}

fn mark_all(k: &mut Kind, c: Change) {
    match k {
        Kind::Database { tables, .. } => tables.iter_mut().for_each(|t| t.change = Some(c)),
        Kind::Http { requests } => requests.iter_mut().for_each(|r| r.change = Some(c)),
        _ => {}
    }
}

/// Marks tables the pull request starts using, stops using, or redefines.
fn merge_tables(old: Vec<Table>, new: &mut Vec<Table>) -> bool {
    let mut changed = false;
    let mut had: HashMap<Option<String>, Table> =
        old.into_iter().map(|t| (t.name.clone(), t)).collect();
    for t in new.iter_mut() {
        match had.remove(&t.name) {
            None => t.change = Some(Change::Added),
            Some(o) if o.fields != t.fields => {
                t.change = Some(Change::Changed);
                t.before = Some(o.fields);
            }
            Some(_) => {}
        }
        changed |= t.change.is_some();
    }
    for (_, mut t) in had {
        t.change = Some(Change::Removed);
        changed = true;
        new.push(t);
    }
    sort_tables(new);
    changed
}

fn merge_edge_tables(old: &[EdgeTable], new: &mut Vec<EdgeTable>) -> bool {
    let key = |t: &EdgeTable| (t.name.clone(), t.op);
    let had: HashSet<_> = old.iter().map(key).collect();
    let has: HashSet<_> = new.iter().map(key).collect();
    for t in new.iter_mut().filter(|t| !had.contains(&key(t))) {
        t.change = Some(Change::Added);
    }
    for t in old.iter().filter(|t| !has.contains(&key(t))) {
        new.push(EdgeTable { change: Some(Change::Removed), ..t.clone() });
    }
    had != has
}

fn merge_requests(old: &Edge, new: &mut Edge) -> bool {
    let key = |r: &crate::graph::Request| (r.method.clone(), r.url.clone());
    let had: HashSet<_> = old.requests.iter().map(key).collect();
    let has: HashSet<_> = new.requests.iter().map(key).collect();
    for r in new.requests.iter_mut().filter(|r| !had.contains(&key(r))) {
        r.change = Some(Change::Added);
    }
    for r in old.requests.iter().filter(|r| !has.contains(&key(r))) {
        let mut r = r.clone();
        r.change = Some(Change::Removed);
        new.requests.push(r);
    }
    had != has
}

fn contract(e: &mut Edge) -> Contract {
    Contract {
        params: std::mem::take(&mut e.params),
        returns: e.returns.take(),
    }
}

fn contract_ref(e: &Edge) -> Contract {
    Contract { params: e.params.clone(), returns: e.returns.clone() }
}

fn mentioned(e: &Edge) -> impl Iterator<Item = &String> {
    let params = e.params.iter().flat_map(|p| &p.ty.models);
    params.chain(e.returns.iter().flat_map(|r| &r.models))
}

/// Models whose own fields changed, or that carry one that did.
fn changed_models(old: &BTreeMap<String, Model>, new: &BTreeMap<String, Model>) -> HashSet<String> {
    let mut out: HashSet<String> = old
        .keys()
        .chain(new.keys())
        .filter(|id| match (old.get(*id), new.get(*id)) {
            (Some(a), Some(b)) => a.fields != b.fields,
            _ => true,
        })
        // An interface in a signature is a service being handed over. A new
        // method on it does not change what is sent.
        .filter(|id| new.get(*id).or(old.get(*id)).is_none_or(|m| m.kind != ClassKind::Interface))
        .cloned()
        .collect();
    // A payload changes when a model nested in it does. Database models are the
    // exception: their relationships link everything to everything, but nobody
    // sends a whole database.
    let carries = |f: &Field, out: &HashSet<String>| f.ty.models.iter().any(|m| out.contains(m));
    loop {
        let more: Vec<String> = new
            .iter()
            .filter(|(id, m)| !m.is_table && !out.contains(*id))
            .filter(|(_, m)| m.fields.iter().any(|f| carries(f, &out)))
            .map(|(id, _)| id.clone())
            .collect();
        if more.is_empty() {
            return out;
        }
        out.extend(more);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::read;

    const MAIN: &str = "from fastapi import FastAPI\nfrom svc import make, In\napp = FastAPI()\n\
                        @app.post('/a')\ndef a(x: In): return make(x)\n\
                        @app.get('/b')\ndef b(): return other()\ndef other(): return 1\n";
    const SVC: &str = "from pydantic import BaseModel\nclass In(BaseModel):\n    n: int\n\
                       def make(x: In) -> int:\n    return 1\n";

    fn pr(old: &[(&str, &str)], new: &[(&str, &str)]) -> Graph {
        pr_moving(old, new, &[])
    }

    fn pr_moving(old: &[(&str, &str)], new: &[(&str, &str)], moved: &[(&str, &str)]) -> Graph {
        let (project, after) = read(new);
        let mut before = read(old).1;
        let renames = moved.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        before.move_files(&renames, |f| project.service_of(f));
        chart(&before, &after)
    }

    /// Everything marked, as `Added a`, `Removed a -> b`.
    fn marks(g: &Graph) -> Vec<String> {
        let label = |id: &str| {
            let n = g.nodes.iter().find(|n| n.id == id).unwrap();
            match &n.kind {
                Kind::Endpoint { method, path, .. } => format!("{method} {path}"),
                _ => n.label.clone(),
            }
        };
        let nodes = g.nodes.iter().filter_map(|n| Some(format!("{:?} {}", n.change?, label(&n.id))));
        let edges = g.edges.iter().filter_map(|e| {
            Some(format!("{:?} {} -> {}", e.change?, label(&e.source), label(&e.target)))
        });
        let mut v: Vec<String> = nodes.chain(edges).collect();
        v.sort();
        v
    }

    #[test]
    fn nothing_changed() {
        let files = [("main.py", MAIN), ("svc.py", SVC)];
        let g = pr(&files, &files);
        assert!(marks(&g).is_empty(), "{:?}", marks(&g));
        // moved down and re-indented at line ends only
        let moved = format!("# a comment\n\n{}", SVC.replace('\n', "  \r\n"));
        assert!(marks(&pr(&files, &[("main.py", MAIN), ("svc.py", &moved)])).is_empty());
    }

    #[test]
    fn a_changed_body_marks_only_that_block() {
        let svc = SVC.replace("return 1", "return 2");
        let g = pr(&[("main.py", MAIN), ("svc.py", SVC)], &[("main.py", MAIN), ("svc.py", &svc)]);
        assert_eq!(marks(&g), ["Changed make"]);
    }

    #[test]
    fn a_changed_model_marks_the_arrows_that_carry_it() {
        let svc = SVC.replace("n: int", "n: int\n    extra: str");
        let g = pr(&[("main.py", MAIN), ("svc.py", SVC)], &[("main.py", MAIN), ("svc.py", &svc)]);
        // the API too: that is what its callers send
        assert_eq!(marks(&g), ["Changed POST /a", "Changed POST /a -> make"]);
        assert_eq!(g.models["class:svc.py::In"].fields.len(), 2);
        assert_eq!(g.models_before["class:svc.py::In"].fields.len(), 1);
    }

    #[test]
    fn a_changed_signature_keeps_the_old_one() {
        let svc = SVC.replace("def make(x: In)", "def make(x: In, n: int = 0)");
        let g = pr(&[("main.py", MAIN), ("svc.py", SVC)], &[("main.py", MAIN), ("svc.py", &svc)]);
        assert_eq!(marks(&g), ["Changed POST /a -> make", "Changed make"]);
        let e = g.edges.iter().find(|e| e.change.is_some()).unwrap();
        assert_eq!((e.params.len(), e.before.as_ref().unwrap().params.len()), (2, 1));
    }

    #[test]
    fn removed_things_stay() {
        let main = MAIN.replace("return make(x)", "return 0");
        let svc = SVC.split("def make").next().unwrap();
        let g = pr(&[("main.py", MAIN), ("svc.py", SVC)], &[("main.py", &main), ("svc.py", svc)]);
        assert_eq!(
            marks(&g),
            ["Changed POST /a", "Removed POST /a -> make", "Removed make"]
        );
    }

    #[test]
    fn a_dropped_call_does_not_remove_the_function() {
        let main = MAIN.replace("return other()", "return 0");
        let g = pr(&[("main.py", MAIN), ("svc.py", SVC)], &[("main.py", &main), ("svc.py", SVC)]);
        assert_eq!(marks(&g), ["Changed GET /b", "Removed GET /b -> other"]);
    }

    #[test]
    fn a_newly_called_old_function_is_not_new() {
        let main = MAIN.replace("def other(): return 1", "def other(): return make(None)");
        let before = MAIN.replace("return make(x)", "return 0");
        let after = main.replace("return make(x)", "return 0");
        let g = pr(&[("main.py", &before), ("svc.py", SVC)], &[("main.py", &after), ("svc.py", SVC)]);
        assert_eq!(marks(&g), ["Added other -> make", "Changed other"]);
    }

    #[test]
    fn renamed_files_are_not_changes() {
        let main = MAIN.replace("from svc", "from lib.svc");
        let old = [("main.py", MAIN), ("svc.py", SVC)];
        let new = [("main.py", main.as_str()), ("lib/svc.py", SVC)];
        assert_eq!(marks(&pr_moving(&old, &new, &[("svc.py", "lib/svc.py")])), Vec::<String>::new());
        // the same move, when Git does not see it as one
        assert!(marks(&pr(&old, &new)).contains(&"Removed make".to_string()));
    }

    #[test]
    fn a_renamed_service_keeps_its_database() {
        let code = "from fastapi import FastAPI\nimport sqlite3\napp = FastAPI()\n\
                    @app.get('/')\ndef home(): sqlite3.connect('x').execute('SELECT * FROM t')\n";
        let g = pr_moving(
            &[("old/main.py", code), ("old/pyproject.toml", "")],
            &[("new/main.py", code), ("new/pyproject.toml", "")],
            &[("old/main.py", "new/main.py")],
        );
        assert_eq!(marks(&g), Vec::<String>::new());
    }

    #[test]
    fn databases_show_table_changes() {
        let code = |sql: &str, col: &str| {
            format!(
                "from fastapi import FastAPI\nfrom sqlmodel import SQLModel, Session, select\napp = FastAPI()\n\
                 class Item(SQLModel, table=True):\n    id: int\n{col}\
                 @app.get('/')\ndef home(db: Session):\n    db.exec(select(Item))\n    db.execute('{sql}')\n"
            )
        };
        let old = code("SELECT * FROM gone", "");
        let new = code("SELECT * FROM fresh", "    name: str\n");
        let g = pr(&[("main.py", &old)], &[("main.py", &new)]);
        let tables: Vec<(String, Option<Change>)> = g
            .nodes
            .iter()
            .find_map(|n| match &n.kind {
                Kind::Database { tables, .. } => {
                    assert_eq!(n.change, Some(Change::Changed));
                    Some(tables.iter().map(|t| (t.name.clone().unwrap(), t.change)).collect())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            tables,
            [
                ("fresh".to_string(), Some(Change::Added)),
                ("gone".to_string(), Some(Change::Removed)),
                ("item".to_string(), Some(Change::Changed)),
            ]
        );
    }

    #[test]
    fn a_changed_api_contract_keeps_the_old_one() {
        let main = MAIN.replace("def a(x: In)", "def a(x: In, dry: bool = False)");
        let g = pr(&[("main.py", MAIN), ("svc.py", SVC)], &[("main.py", &main), ("svc.py", SVC)]);
        assert_eq!(marks(&g), ["Changed POST /a"]);
        let (now, then) = g
            .nodes
            .iter()
            .find_map(|n| match &n.kind {
                Kind::Endpoint { contract, before: Some(b), .. } => {
                    Some((contract.request.len(), b.request.len()))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!((now, then), (2, 1));
    }

    #[test]
    fn a_new_path_is_a_new_api() {
        let main = MAIN.replace("'/b'", "'/c'");
        let g = pr(&[("main.py", MAIN), ("svc.py", SVC)], &[("main.py", &main), ("svc.py", SVC)]);
        assert_eq!(
            marks(&g),
            ["Added GET /c", "Added GET /c -> other", "Removed GET /b", "Removed GET /b -> other"]
        );
    }
}
