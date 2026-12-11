//! Finds ASP.NET controllers, their actions and routes.

use super::index::*;
use super::infer::*;
use std::collections::HashMap;
use tree_sitter::Node;

pub struct Route {
    pub method: String,
    pub path: String,
    pub func: usize,
    /// The controller it is served by, which may inherit the action.
    pub controller: usize,
}

const VERBS: &[(&str, &str)] = &[
    ("HttpGet", "GET"),
    ("HttpPost", "POST"),
    ("HttpPut", "PUT"),
    ("HttpPatch", "PATCH"),
    ("HttpDelete", "DELETE"),
    ("HttpHead", "HEAD"),
    ("HttpOptions", "OPTIONS"),
];

const CONTROLLERS: &[&str] = &["Controller", "ControllerBase", "ApiController", "ODataController"];

/// Attributes of a class, its own first and then inherited ones.
pub fn class_attrs<'a>(t: &Infer<'a>, c: usize) -> Vec<(usize, Node<'a>)> {
    t.all_bases(c, &[])
        .into_iter()
        .filter(|(b, _)| t.ix.types[*b].shape != Shape::Interface)
        .flat_map(|(b, _)| t.ix.types[b].attrs.clone())
        .collect()
}

pub fn attr_args<'a>(a: Node<'a>) -> Vec<(Option<Node<'a>>, Node<'a>)> {
    child(a, "attribute_argument_list")
        .map(named)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|x| {
            let name = field(x, "name");
            let v = named(x).into_iter().rfind(|c| Some(c.id()) != name.map(|n| n.id()))?;
            Some((name, v))
        })
        .collect()
}

/// The unnamed string in `[HttpGet("{id}", Name = "x")]`.
fn template<'a>(t: &Infer<'a>, file: usize, class: usize, a: Node<'a>) -> Option<String> {
    let env = Env { file, class: Some(class), ..Default::default() };
    let v = attr_args(a).into_iter().find(|(name, _)| name.is_none())?.1;
    match t.infer(v, &env) {
        Ty::Str(s) => Some(s),
        _ => None,
    }
}

pub fn find(t: &Infer) -> Vec<Route> {
    let mut out: Vec<Route> = Vec::new();
    for c in 0..t.ix.types.len() {
        let info = &t.ix.types[c];
        if info.shape != Shape::Class || info.is_abstract {
            continue;
        }
        let attrs = class_attrs(t, c);
        let has = |n: &str| attrs.iter().any(|(f, a)| attr_name(&t.ix.files[*f], *a) == n);
        let is_controller = (t.is_a(c, CONTROLLERS) || has("ApiController")
            || (info.name.ends_with("Controller") && has("Route")))
            && !has("NonController");
        if !is_controller {
            continue;
        }
        controller(t, c, &attrs, &mut out);
    }
    out
}

fn controller<'a>(t: &Infer<'a>, c: usize, attrs: &[(usize, Node<'a>)], out: &mut Vec<Route>) {
    let info = &t.ix.types[c];
    // Routes on the class itself win over inherited ones.
    let routes_of = |list: &[(usize, Node<'a>)]| -> Vec<String> {
        list.iter()
            .filter(|(f, a)| attr_name(&t.ix.files[*f], *a) == "Route")
            .filter_map(|(f, a)| template(t, *f, c, *a))
            .collect()
    };
    let mut prefixes = routes_of(&info.attrs);
    if prefixes.is_empty() {
        prefixes = routes_of(attrs);
        prefixes.truncate(1);
    }
    let area = attrs
        .iter()
        .find(|(f, a)| attr_name(&t.ix.files[*f], *a) == "Area")
        .and_then(|(f, a)| template(t, *f, c, *a));

    // Its own actions, and those of base controllers it does not override.
    let mut actions: Vec<usize> = Vec::new();
    for (b, _) in t.all_bases(c, &[]) {
        if t.ix.types[b].shape == Shape::Interface {
            continue;
        }
        let mut own: Vec<usize> = t.ix.types[b].methods.values().flatten().copied().collect();
        own.sort();
        for m in own {
            let f = &t.ix.funcs[m];
            let hidden = actions.iter().any(|x| {
                let g = &t.ix.funcs[*x];
                g.class != f.class && g.name == f.name && g.params.len() == f.params.len()
            });
            if f.is_public && !f.is_static && f.role == Role::Method && !hidden {
                actions.push(m);
            }
        }
    }

    let short = info.name.strip_suffix("Controller").unwrap_or(&info.name);
    for m in actions {
        let f = &t.ix.funcs[m];
        let file = &t.ix.files[f.file];
        let names: Vec<(&str, Node<'a>)> =
            f.attrs.iter().map(|a| (attr_name(file, *a), *a)).collect();
        if names.iter().any(|(n, _)| *n == "NonAction") {
            continue;
        }
        // (method, template)
        let mut own: Vec<(String, Option<String>)> = Vec::new();
        for (n, a) in &names {
            if let Some((_, verb)) = VERBS.iter().find(|v| v.0 == *n) {
                own.push((verb.to_string(), template(t, f.file, f.class, *a)));
            } else if *n == "AcceptVerbs" {
                for (name, v) in attr_args(*a) {
                    if name.is_none() && let Ty::Str(s) = t.infer(v, &Env::default()) {
                        own.push((s.to_uppercase(), None));
                    }
                }
            }
        }
        let extra: Vec<String> = names
            .iter()
            .filter(|(n, _)| *n == "Route")
            .filter_map(|(_, a)| template(t, f.file, f.class, *a))
            .collect();
        if own.is_empty() {
            if extra.is_empty() {
                // plain MVC page, not an API
                continue;
            }
            own.push(("ANY".into(), None));
        }
        let mut pairs: Vec<(String, Option<String>)> = Vec::new();
        for (verb, tpl) in own {
            if tpl.is_none() && !extra.is_empty() {
                pairs.extend(extra.iter().map(|e| (verb.clone(), Some(e.clone()))));
            } else {
                pairs.push((verb, tpl));
            }
        }

        let action = f.name.strip_suffix("Async").unwrap_or(&f.name);
        let mut tokens = HashMap::from([("[controller]", short), ("[action]", action)]);
        if let Some(a) = &area {
            tokens.insert("[area]", a);
        }
        for (verb, tpl) in pairs {
            let absolute = tpl.as_deref().is_some_and(|p| p.starts_with('/') || p.starts_with("~/"));
            let bases: Vec<String> = if absolute {
                vec![String::new()]
            } else if prefixes.is_empty() {
                // conventional routing: {controller}/{action}
                if tpl.is_some() { vec![String::new()] } else { vec!["[controller]/[action]".into()] }
            } else {
                prefixes.clone()
            };
            for base in bases {
                let tpl = tpl.as_deref().unwrap_or("").trim_start_matches('~');
                let mut path = format!("{}/{}", base.trim_start_matches('~'), tpl);
                for (k, v) in &tokens {
                    path = path.replace(k, v);
                }
                let path = clean(&path);
                let dup = out.iter().any(|r| {
                    r.method == verb && r.path == path && r.func == m && r.controller == c
                });
                if !dup {
                    out.push(Route { method: verb.clone(), path, func: m, controller: c });
                }
            }
        }
    }
}

/// One leading slash, no doubled or trailing ones, and `{id:int}` as `{id}`.
fn clean(p: &str) -> String {
    let mut out = String::from("/");
    // Constraints can themselves contain braces, so go by the outermost pair.
    let (mut depth, mut skip) = (0, false);
    for c in p.chars() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    skip = false;
                }
            }
            ':' | '=' if depth > 0 => skip = true,
            _ => {}
        }
        if skip || (c == '/' && out.ends_with('/') && depth == 0) {
            continue;
        }
        out.push(c);
    }
    if out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn paths() {
        assert_eq!(clean("api/users/"), "/api/users");
        assert_eq!(clean("/api//{id:length(24)}/x"), "/api/{id}/x");
        assert_eq!(clean("/"), "/");
        assert_eq!(clean("a/{v:regex(^a{{2}}$)}"), "/a/{v}");
    }
}
