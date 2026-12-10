//! Language-neutral facts. Every language front end produces a `Program`; the
//! graph builder only ever sees this.

use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct Program {
    pub functions: Vec<Function>,
    pub classes: Vec<Class>,
    pub endpoints: Vec<Endpoint>,
    pub warnings: Vec<String>,
    /// SQL engine of each service, where the repo says.
    pub engines: HashMap<String, Option<Engine>>,
}

#[derive(Debug, Clone, Default)]
pub struct Function {
    pub id: String,
    /// What the block says, e.g. `UserService.create`.
    pub label: String,
    pub file: String,
    pub line: usize,
    pub end_line: usize,
    /// Fingerprint of the source text, to tell whether a pull request changed it.
    pub hash: u64,
    pub service: String,
    pub params: Vec<Param>,
    pub returns: TypeRef,
    pub calls: Vec<Call>,
    pub class_uses: Vec<ClassUse>,
    pub db: Vec<DbAccess>,
    pub http: Vec<HttpCall>,
}

/// A type as written in the source, plus the repo classes it mentions.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct TypeRef {
    pub text: String,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Param {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: TypeRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Call {
    pub target: String,
    pub certain: bool,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum How {
    Takes,
    Returns,
    Creates,
}

#[derive(Debug, Clone)]
pub struct ClassUse {
    pub class: String,
    pub how: How,
    pub line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Read,
    Write,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Postgresql,
    Mysql,
    Mariadb,
    Sqlite,
    Sqlserver,
    Oracle,
    Mongodb,
    Redis,
    Unknown,
}

impl Engine {
    pub fn label(self) -> &'static str {
        match self {
            Engine::Postgresql => "PostgreSQL",
            Engine::Mysql => "MySQL",
            Engine::Mariadb => "MariaDB",
            Engine::Sqlite => "SQLite",
            Engine::Sqlserver => "SQL Server",
            Engine::Oracle => "Oracle",
            Engine::Mongodb => "MongoDB",
            Engine::Redis => "Redis",
            Engine::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DbAccess {
    /// `None` means "whatever SQL database this service uses".
    pub engine: Option<Engine>,
    /// `None` means the call hits the database but the table could not be read.
    pub table: Option<String>,
    pub op: Op,
    pub certain: bool,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct HttpCall {
    pub method: String,
    pub url: String,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClassKind {
    Class,
    Model,
    Enum,
}

#[derive(Debug, Clone)]
pub struct Class {
    pub id: String,
    pub name: String,
    pub kind: ClassKind,
    pub file: String,
    pub line: usize,
    pub end_line: usize,
    pub hash: u64,
    pub service: String,
    pub fields: Vec<Field>,
    pub table: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Field {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: TypeRef,
}

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub method: String,
    pub path: String,
    pub handler: String,
    pub service: String,
    /// Declared response type when it differs from the handler's return type.
    pub response: Option<TypeRef>,
    /// Calls made on behalf of the route but not written in the handler body
    /// (router-level dependencies, middleware).
    pub extra_calls: Vec<Call>,
}

/// Fingerprint of a piece of source. Ignores trailing whitespace and line
/// endings, which editors change on their own.
pub fn fingerprint(src: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    for l in src.lines() {
        l.trim_end().hash(&mut h);
    }
    h.finish()
}

impl Program {
    /// Rewrites every id for files that moved, so that the old and new versions
    /// of a moved function have the same id. Locations keep the old path.
    /// `service` names the service a (new) path belongs to.
    pub fn move_files(
        &mut self,
        renames: &HashMap<String, String>,
        service: impl Fn(&str) -> String,
    ) {
        let id = |s: &mut String| {
            let Some((kind, rest)) = s.split_once(':') else { return };
            let Some((file, name)) = rest.split_once("::") else { return };
            if let Some(to) = renames.get(file) {
                *s = format!("{kind}:{to}::{name}");
            }
        };
        let ty = |t: &mut TypeRef| t.models.iter_mut().for_each(id);
        let mut engines = HashMap::new();
        let mut serve = |file: &str, s: &mut String| {
            let new = service(renames.get(file).map(String::as_str).unwrap_or(file));
            if let Some(e) = self.engines.get(s.as_str()) {
                engines.insert(new.clone(), *e);
            }
            *s = new;
        };
        let mut homes: HashMap<String, String> = HashMap::new();
        for f in &mut self.functions {
            serve(&f.file, &mut f.service);
            homes.insert(f.id.clone(), f.service.clone());
            id(&mut f.id);
            f.params.iter_mut().for_each(|p| ty(&mut p.ty));
            ty(&mut f.returns);
            f.calls.iter_mut().for_each(|c| id(&mut c.target));
            f.class_uses.iter_mut().for_each(|u| id(&mut u.class));
        }
        for c in &mut self.classes {
            serve(&c.file, &mut c.service);
            id(&mut c.id);
            c.fields.iter_mut().for_each(|f| ty(&mut f.ty));
        }
        for e in &mut self.endpoints {
            if let Some(s) = homes.get(&e.handler) {
                e.service = s.clone();
            }
            id(&mut e.handler);
            e.response.iter_mut().for_each(ty);
            e.extra_calls.iter_mut().for_each(|c| id(&mut c.target));
        }
        self.engines = engines;
    }
}
