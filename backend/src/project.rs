//! What is in the checkout: source files, service boundaries, and hints about
//! which database engines are in use.

use crate::ir::Engine;
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use walkdir::WalkDir;

const MAX_FILE: u64 = 2 * 1024 * 1024;
const SKIP_DIRS: &[&str] = &[
    ".git", "node_modules", "venv", ".venv", "site-packages", "__pycache__", "vendor", ".tox",
];
/// Languages that can be charted, by file extension.
const CODE: &[&str] = &["py", "go", "cs", "rs"];
const MANIFESTS: &[&str] = &[
    "pyproject.toml", "requirements.txt", "setup.py", "setup.cfg", "Pipfile", "go.mod", "Cargo.toml",
];

pub struct Project {
    /// Repo-relative paths, `/`-separated, with contents.
    pub files: BTreeMap<String, String>,
    service_dirs: Vec<String>,
    /// Directory of each C# project, longest first, and the service it is part of.
    dotnet: Vec<(String, Option<String>)>,
    name: String,
}

fn interesting(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("");
    matches!(
        ext,
        "py" | "go" | "cs" | "rs" | "csproj" | "mod" | "toml" | "ini" | "cfg" | "yml" | "yaml" | "txt" | "env" | "sql"
    ) || name.starts_with(".env")
        || name == "Pipfile"
        || name.starts_with("Dockerfile")
}

/// Tests, and the stand-ins they use: not part of the service.
pub fn is_test_path(path: &str) -> bool {
    let mut parts: Vec<&str> = path.split('/').collect();
    let file = parts.pop().unwrap_or("");
    let dirs = ["tests", "test", "testing", "__tests__", "testdata", "mock", "mocks", "benches"];
    // Foo.Tests, Foo.UnitTests: C# test projects
    let dotnet = |p: &&str| p.ends_with(".Tests") || p.ends_with(".Test") || p.ends_with("UnitTests")
        || p.ends_with("IntegrationTests") || p.ends_with("Tests");
    parts.iter().any(|p| dirs.contains(p) || (dotnet(p) && path.ends_with(".cs")))
        || file.starts_with("test_")
        || file.ends_with("_test.py")
        || file.ends_with("_test.go")
        || file == "conftest.py"
}

fn extension(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or("")
}

impl Project {
    pub fn load(root: &Path, name: &str) -> Self {
        let mut files = BTreeMap::new();
        let walker = WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                // `env` is a fine name for a package, unless it is a virtualenv
                let skip = SKIP_DIRS.contains(&n.as_ref()) || e.path().join("pyvenv.cfg").exists();
                e.depth() == 0 || !(e.file_type().is_dir() && skip)
            });
        for e in walker.flatten() {
            // Regular files only: a symlink could point out of the checkout.
            if !e.file_type().is_file() || !interesting(&e.file_name().to_string_lossy()) {
                continue;
            }
            if e.metadata().map(|m| m.len()).unwrap_or(u64::MAX) > MAX_FILE {
                continue;
            }
            let Ok(rel) = e.path().strip_prefix(root) else { continue };
            let Ok(bytes) = std::fs::read(e.path()) else { continue };
            let Ok(text) = String::from_utf8(bytes) else { continue };
            files.insert(rel.to_string_lossy().replace('\\', "/"), text);
        }
        let mut dirs: BTreeSet<String> = BTreeSet::new();
        for p in files.keys().filter(|p| !is_test_path(p)) {
            let (dir, file) = p.rsplit_once('/').unwrap_or(("", p));
            if MANIFESTS.contains(&file) {
                dirs.insert(dir.to_string());
            }
        }
        // A manifest only marks a service if there is code under it.
        let mut service_dirs: Vec<String> = dirs
            .into_iter()
            .filter(|d| files.keys().any(|p| CODE.contains(&extension(p)) && under(p, d)))
            .collect();
        service_dirs.sort_by_key(|d| std::cmp::Reverse(d.len()));
        let dotnet = dotnet_services(&files);
        Project { files, service_dirs, dotnet, name: name.to_string() }
    }

    /// The service a file belongs to: the nearest directory with a manifest.
    pub fn service_of(&self, path: &str) -> String {
        if path.ends_with(".cs") {
            let home = self.dotnet.iter().find(|(d, _)| under(path, d)).and_then(|d| d.1.clone());
            return home.filter(|h| !h.is_empty()).unwrap_or_else(|| self.name.clone());
        }
        // A Rust workspace is one service, however many crates it is split into.
        if path.ends_with(".rs") {
            let top = self
                .service_dirs
                .iter()
                .rfind(|d| under(path, d) && self.files.contains_key(&at(d, "Cargo.toml")));
            return match top {
                Some(d) if !d.is_empty() => d.clone(),
                _ => self.name.clone(),
            };
        }
        match self.service_dirs.iter().find(|d| under(path, d)) {
            Some(d) if !d.is_empty() => d.clone(),
            _ => self.name.clone(),
        }
    }

    /// Best guess at the SQL engine of a service, or None when the repo does
    /// not say, or says several things.
    pub fn sql_engine(&self, service: &str) -> Option<Engine> {
        let mine = |p: &str| !is_test_path(p) && (self.service_of(p) == service || is_shared(p));
        let url = Regex::new(
            r"(?i)\b(postgres|postgresql|mysql|mariadb|sqlite|mssql|oracle)(?:\+\w+)?://",
        )
        .unwrap();
        let scheme =
            Regex::new(r#"(?i)["'](postgresql|postgres|mysql|mariadb|sqlite|mssql|oracle)\+\w+["']"#)
                .unwrap();
        let dsn = Regex::new(r"\b(Postgres|MySQL|MariaDB)Dsn\b").unwrap();

        let mut found: BTreeSet<Engine> = BTreeSet::new();
        for (p, t) in self.files.iter().filter(|(p, _)| mine(p)) {
            let file = p.rsplit('/').next().unwrap_or(p);
            if file.ends_with(".sql") || file.ends_with(".md") {
                continue;
            }
            for re in [&url, &scheme, &dsn] {
                for c in re.captures_iter(t) {
                    found.extend(engine_named(&c[1]));
                }
            }
        }
        if let Some(e) = pick(&found) {
            return Some(e);
        }
        if !found.is_empty() {
            return None;
        }

        // C#: the provider a DbContext is given, or the connection class used.
        let dotnet = Regex::new(
            r"\b(?:Use(SqlServer|Npgsql|Sqlite|MySql|MySQL|Oracle)\s*\(|new\s+(Sql|Npgsql|MySql|Sqlite|Oracle)Connection\b)",
        )
        .unwrap();
        for (_, t) in self.files.iter().filter(|(p, _)| mine(p) && p.ends_with(".cs")) {
            for c in dotnet.captures_iter(t) {
                let kind = c.get(1).or(c.get(2)).map(|m| m.as_str()).unwrap_or("");
                found.insert(match kind {
                    "SqlServer" | "Sql" => Engine::Sqlserver,
                    "Npgsql" => Engine::Postgresql,
                    "Sqlite" => Engine::Sqlite,
                    "Oracle" => Engine::Oracle,
                    _ => Engine::Mysql,
                });
            }
        }
        if let Some(e) = pick(&found) {
            return Some(e);
        }
        if !found.is_empty() {
            return None;
        }

        // Rust: driver types in the code, then features in the manifests.
        let types = Regex::new(
            r"\b(?:(Pg)(?:Pool|Connection|PoolOptions)|AsyncPgConnection|(MySql|Mysql|AsyncMysql)(?:Pool|Connection)|(Sqlite)(?:Pool|Connection))\b",
        )
        .unwrap();
        for (_, t) in self.files.iter().filter(|(p, _)| mine(p) && p.ends_with(".rs")) {
            for c in types.captures_iter(t) {
                found.insert(if c.get(2).is_some() {
                    Engine::Mysql
                } else if c.get(3).is_some() {
                    Engine::Sqlite
                } else {
                    Engine::Postgresql
                });
            }
        }
        if found.is_empty() {
            let feature = Regex::new(
                r#""(?:sqlx-|deadpool-)?(postgres|mysql|sqlite|mariadb)(?:_backend)?"|^tokio-(postgres)\b"#,
            )
            .unwrap();
            let uses = Regex::new(r"(?m)^\s*(?:sqlx|diesel|sea-orm|tokio-postgres)\b").unwrap();
            for (_, t) in self.files.iter().filter(|(p, _)| mine(p) && p.ends_with("Cargo.toml")) {
                if uses.is_match(t) {
                    for c in feature.captures_iter(t) {
                        let name = c.get(1).or(c.get(2)).map(|m| m.as_str()).unwrap_or("");
                        found.extend(engine_named(name));
                    }
                }
            }
        }
        if let Some(e) = pick(&found) {
            return Some(e);
        }
        if !found.is_empty() {
            return None;
        }

        let deps = Regex::new(
            r#"(?im)^[\s"']*(psycopg2?|psycopg2-binary|asyncpg|pymysql|mysqlclient|aiomysql|asyncmy|mysql-connector-python|aiosqlite|pyodbc|pymssql|oracledb|cx_oracle)\b"#,
        )
        .unwrap();
        let go = Regex::new(
            r"(?m)^\s*(?:require\s+)?(\S*(?:jackc/pgx|lib/pq|driver/postgres|dialects/postgres|go-sql-driver/mysql|driver/mysql|dialects/mysql|go-sqlite3|modernc\.org/sqlite|glebarez/sqlite|driver/sqlite|go-mssqldb|driver/sqlserver|godror|go-ora)\S*)\s+v[^\n]*$",
        )
        .unwrap();
        for (_, t) in self.files.iter().filter(|(p, _)| mine(p) && p.ends_with("go.mod")) {
            for c in go.captures_iter(t).filter(|c| !c[0].contains("// indirect")) {
                found.insert(match &c[1] {
                    d if d.contains("pgx") || d.contains("lib/pq") || d.contains("postgres") => {
                        Engine::Postgresql
                    }
                    d if d.contains("mysql") => Engine::Mysql,
                    d if d.contains("sqlite") => Engine::Sqlite,
                    d if d.contains("mssql") || d.contains("sqlserver") => Engine::Sqlserver,
                    _ => Engine::Oracle,
                });
            }
        }
        for (p, t) in self.files.iter().filter(|(p, _)| mine(p)) {
            let file = p.rsplit('/').next().unwrap_or(p);
            if !(file.starts_with("requirements") || file == "pyproject.toml" || file == "Pipfile") {
                continue;
            }
            for c in deps.captures_iter(t) {
                found.insert(match c[1].to_lowercase().as_str() {
                    d if d.starts_with("psycopg") || d == "asyncpg" => Engine::Postgresql,
                    "aiosqlite" => Engine::Sqlite,
                    "pyodbc" | "pymssql" => Engine::Sqlserver,
                    "oracledb" | "cx_oracle" => Engine::Oracle,
                    _ => Engine::Mysql,
                });
            }
        }
        if let Some(e) = pick(&found) {
            return Some(e);
        }
        if !found.is_empty() {
            return None;
        }

        let image = Regex::new(
            r"(?m)^\s*image:\s*\S*?(postgres|postgis|timescale|mysql|mariadb|mssql|oracle)",
        )
        .unwrap();
        for (p, t) in self.files.iter().filter(|(p, _)| mine(p)) {
            if p.contains("compose") {
                for c in image.captures_iter(t) {
                    found.extend(engine_named(&c[1]));
                }
            }
        }
        pick(&found)
    }
}

/// Groups C# projects into services. A web project is one; a library belongs to
/// the only web project that uses it, or to no service in particular.
fn dotnet_services(files: &BTreeMap<String, String>) -> Vec<(String, Option<String>)> {
    let refs = Regex::new(r#"<ProjectReference\s+Include="([^"]+)""#).unwrap();
    let mut projects: BTreeMap<String, (bool, BTreeSet<String>)> = BTreeMap::new();
    for (p, t) in files.iter().filter(|(p, _)| p.ends_with(".csproj") && !is_test_path(p)) {
        let dir = p.rsplit_once('/').map(|x| x.0).unwrap_or("").to_string();
        let e = projects.entry(dir.clone()).or_default();
        // a web project that serves controllers, rather than a tool or a site
        let serves = || {
            files.iter().any(|(f, src)| {
                f.ends_with(".cs")
                    && under(f, &dir)
                    && ["ControllerBase", ": Controller", "MapControllers", "AddControllers", "AddMvc"]
                        .iter()
                        .any(|k| src.contains(k))
            })
        };
        e.0 |= t.contains("Microsoft.NET.Sdk.Web") && serves();
        for c in refs.captures_iter(t) {
            let target = normalize(&dir, &c[1].replace('\\', "/"));
            e.1.insert(target.rsplit_once('/').map(|x| x.0).unwrap_or("").to_string());
        }
    }
    let webs: Vec<&String> = projects.iter().filter(|(_, p)| p.0).map(|(d, _)| d).collect();
    let reaches = |web: &String, lib: &String| {
        let (mut seen, mut todo) = (BTreeSet::new(), vec![web.clone()]);
        while let Some(d) = todo.pop() {
            if d == *lib {
                return true;
            }
            if seen.insert(d.clone()) && let Some(p) = projects.get(&d) {
                todo.extend(p.1.iter().cloned());
            }
        }
        false
    };
    let mut out: Vec<(String, Option<String>)> = projects
        .iter()
        .map(|(dir, (web, _))| {
            if *web {
                return (dir.clone(), Some(dir.clone()));
            }
            // the only service there is
            if let [one] = webs[..] {
                return (dir.clone(), Some(one.clone()));
            }
            let users: Vec<&&String> = webs.iter().filter(|w| reaches(w, dir)).collect();
            (dir.clone(), if let [one] = users[..] { Some((**one).clone()) } else { None })
        })
        .collect();
    out.sort_by_key(|(d, _)| std::cmp::Reverse(d.len()));
    out
}

/// `a/b` + `../c/x` -> `a/c/x`
fn normalize(dir: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for p in rel.split('/') {
        match p {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            p => parts.push(p),
        }
    }
    parts.join("/")
}

fn at(dir: &str, file: &str) -> String {
    if dir.is_empty() { file.to_string() } else { format!("{dir}/{file}") }
}

fn under(path: &str, dir: &str) -> bool {
    dir.is_empty() || path.starts_with(&format!("{dir}/"))
}

/// Root-level config that describes every service in the repo.
fn is_shared(p: &str) -> bool {
    !p.contains('/') && !CODE.contains(&extension(p))
}

/// One engine, ignoring SQLite when there is a "real" one next to it: that is
/// almost always a test or local fallback.
fn pick(found: &BTreeSet<Engine>) -> Option<Engine> {
    let mut v: Vec<Engine> = found.iter().copied().collect();
    if v.len() > 1 {
        v.retain(|e| *e != Engine::Sqlite);
    }
    if v.len() == 1 { Some(v[0]) } else { None }
}

fn engine_named(s: &str) -> Option<Engine> {
    Some(match s.to_lowercase().as_str() {
        "postgres" | "postgresql" | "postgis" | "timescale" => Engine::Postgresql,
        "mysql" => Engine::Mysql,
        "mariadb" => Engine::Mariadb,
        "sqlite" => Engine::Sqlite,
        "mssql" => Engine::Sqlserver,
        "oracle" => Engine::Oracle,
        _ => return None,
    })
}
