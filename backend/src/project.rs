//! What is in the checkout: source files, service boundaries, and hints about
//! which database engines are in use.

use crate::ir::Engine;
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use walkdir::WalkDir;

const MAX_FILE: u64 = 2 * 1024 * 1024;
const SKIP_DIRS: &[&str] = &[
    ".git", "node_modules", "venv", ".venv", "env", "site-packages", "__pycache__", "vendor",
    "target", "dist", "build", ".tox", "bin", "obj",
];
const MANIFESTS: &[&str] = &[
    "pyproject.toml", "requirements.txt", "setup.py", "setup.cfg", "Pipfile", "go.mod", "Cargo.toml",
];

pub struct Project {
    /// Repo-relative paths, `/`-separated, with contents.
    pub files: BTreeMap<String, String>,
    service_dirs: Vec<String>,
    name: String,
}

fn interesting(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("");
    matches!(
        ext,
        "py" | "toml" | "ini" | "cfg" | "yml" | "yaml" | "txt" | "env" | "sql"
    ) || name.starts_with(".env")
        || name == "Pipfile"
        || name.starts_with("Dockerfile")
}

pub fn is_test_path(path: &str) -> bool {
    let mut parts: Vec<&str> = path.split('/').collect();
    let file = parts.pop().unwrap_or("");
    parts.iter().any(|p| matches!(*p, "tests" | "test" | "testing" | "__tests__"))
        || file.starts_with("test_")
        || file.ends_with("_test.py")
        || file == "conftest.py"
}

impl Project {
    pub fn load(root: &Path, name: &str) -> Self {
        let mut files = BTreeMap::new();
        let walker = WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                e.depth() == 0 || !(e.file_type().is_dir() && SKIP_DIRS.contains(&n.as_ref()))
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
            .filter(|d| files.keys().any(|p| p.ends_with(".py") && under(p, d)))
            .collect();
        service_dirs.sort_by_key(|d| std::cmp::Reverse(d.len()));
        Project { files, service_dirs, name: name.to_string() }
    }

    /// The service a file belongs to: the nearest directory with a manifest.
    pub fn service_of(&self, path: &str) -> String {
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

        let deps = Regex::new(
            r#"(?im)^[\s"']*(psycopg2?|psycopg2-binary|asyncpg|pymysql|mysqlclient|aiomysql|asyncmy|mysql-connector-python|aiosqlite|pyodbc|pymssql|oracledb|cx_oracle)\b"#,
        )
        .unwrap();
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

fn under(path: &str, dir: &str) -> bool {
    dir.is_empty() || path.starts_with(&format!("{dir}/"))
}

/// Root-level config that describes every service in the repo.
fn is_shared(p: &str) -> bool {
    !p.contains('/') && !p.ends_with(".py")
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
