package project

import (
	"regexp"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
)

var (
	dsnType = regexp.MustCompile(`\b(Postgres|MySQL|MariaDB)Dsn\b`)
	// C#: the provider a DbContext is given, or the connection class used.
	dotnetProvider = regexp.MustCompile(
		`\b(?:Use(SqlServer|Npgsql|Sqlite|MySql|MySQL|Oracle)\s*\(|new\s+(Sql|Npgsql|MySql|Sqlite|Oracle)Connection\b)`)
	// Rust: driver types in the code, then features in the manifests.
	rustType = regexp.MustCompile(
		`\b(?:(Pg)(?:Pool|Connection|PoolOptions)|AsyncPgConnection|(MySql|Mysql|AsyncMysql)(?:Pool|Connection)|(Sqlite)(?:Pool|Connection))\b`)
	rustFeature = regexp.MustCompile(
		`"(?:sqlx-|deadpool-)?(postgres|mysql|sqlite|mariadb)(?:_backend)?"|^tokio-(postgres)\b`)
	rustUses = regexp.MustCompile(`(?m)^\s*(?:sqlx|diesel|sea-orm|tokio-postgres)\b`)
	goDriver = regexp.MustCompile(
		`(?m)^\s*(?:require\s+)?(\S*(?:jackc/pgx|lib/pq|driver/postgres|dialects/postgres|go-sql-driver/mysql|driver/mysql|dialects/mysql|go-sqlite3|modernc\.org/sqlite|glebarez/sqlite|driver/sqlite|go-mssqldb|driver/sqlserver|godror|go-ora)\S*)\s+v[^\n]*$`)
	pythonDriver = regexp.MustCompile(
		`(?im)^[\s"']*(psycopg2?|psycopg2-binary|asyncpg|pymysql|mysqlclient|aiomysql|asyncmy|mysql-connector-python|aiosqlite|pyodbc|pymssql|oracledb|cx_oracle)\b`)
	composeImage = regexp.MustCompile(
		`(?m)^\s*image:\s*\S*?(postgres|postgis|timescale|mysql|mariadb|mssql|oracle)`)
)

func engineNamed(s string) ir.Engine {
	switch strings.ToLower(s) {
	case "postgres", "postgresql", "postgis", "timescale":
		return ir.Postgresql
	case "mysql":
		return ir.Mysql
	case "mariadb":
		return ir.Mariadb
	case "sqlite":
		return ir.Sqlite
	case "mssql":
		return ir.Sqlserver
	case "oracle":
		return ir.Oracle
	}
	return ""
}

// found is the set of engines there are signs of.
type found map[ir.Engine]bool

func (f found) add(e ir.Engine) {
	if e != "" {
		f[e] = true
	}
}

// pick settles on one engine, ignoring SQLite when there is a "real" one next
// to it: that is almost always a test or local fallback.
func (f found) pick() ir.Engine {
	if len(f) > 1 {
		delete(f, ir.Sqlite)
	}
	if len(f) == 1 {
		for e := range f {
			return e
		}
	}
	return ""
}

func isWordByte(c byte) bool {
	return c == '_' || '0' <= c && c <= '9' || 'a' <= c && c <= 'z' || 'A' <= c && c <= 'Z'
}

// word returns the word that ends at i, and where it starts.
func word(t string, i int) (string, int) {
	start := i
	for start > 0 && isWordByte(t[start-1]) {
		start--
	}
	return t[start:i], start
}

// urls looks for `postgres://` and `postgresql+asyncpg://`.
func (f found) urls(t string) {
	for at := 0; ; at += 3 {
		i := strings.Index(t[at:], "://")
		if i < 0 {
			return
		}
		at += i
		w, start := word(t, at)
		if w != "" && start > 0 && t[start-1] == '+' {
			if w, _ := word(t, start-1); engineNamed(w) != "" && !isImage(w) {
				f.add(engineNamed(w))
				continue
			}
		}
		if !isImage(w) {
			f.add(engineNamed(w))
		}
	}
}

// isImage: names that only Docker images go by.
func isImage(w string) bool {
	w = strings.ToLower(w)
	return w == "postgis" || w == "timescale"
}

// schemes looks for "postgresql+asyncpg" as a string of its own.
func (f found) schemes(t string) {
	quote := func(i int) bool { return i >= 0 && i < len(t) && (t[i] == '"' || t[i] == '\'') }
	for at := 0; ; at++ {
		i := strings.IndexByte(t[at:], '+')
		if i < 0 {
			return
		}
		at += i
		w, start := word(t, at)
		end := at + 1
		for end < len(t) && isWordByte(t[end]) {
			end++
		}
		if end > at+1 && quote(start-1) && quote(end) && !isImage(w) {
			f.add(engineNamed(w))
		}
	}
}

func containsAny(t string, of ...string) bool {
	for _, s := range of {
		if strings.Contains(t, s) {
			return true
		}
	}
	return false
}

// isShared: root-level config, which describes every service in the repo.
func isShared(p string) bool {
	if strings.Contains(p, "/") {
		return false
	}
	for _, c := range code {
		if extension(p) == c {
			return false
		}
	}
	return true
}

// SQLEngine is a best guess at the SQL engine of a service. It is empty when
// the repo does not say, or says several things.
func (p *Project) SQLEngine(service string) ir.Engine {
	var mine []string
	for _, f := range p.Paths {
		if !IsTest(f) && (p.ServiceOf(f) == service || isShared(f)) {
			mine = append(mine, f)
		}
	}
	// The first kind of evidence there is any of settles it.
	for _, look := range []func(f, file, t string, e found){
		func(f, file, t string, e found) {
			if strings.HasSuffix(file, ".sql") {
				return
			}
			e.urls(t)
			e.schemes(t)
			if strings.Contains(t, "Dsn") {
				for _, m := range dsnType.FindAllStringSubmatch(t, -1) {
					e.add(engineNamed(m[1]))
				}
			}
		},
		func(f, file, t string, e found) {
			if !strings.HasSuffix(f, ".cs") || !containsAny(t, "Connection", "UseSql", "UseNpgsql", "UseMy", "UseOracle") {
				return
			}
			for _, m := range dotnetProvider.FindAllStringSubmatch(t, -1) {
				switch m[1] + m[2] {
				case "SqlServer", "Sql":
					e.add(ir.Sqlserver)
				case "Npgsql":
					e.add(ir.Postgresql)
				case "Sqlite":
					e.add(ir.Sqlite)
				case "Oracle":
					e.add(ir.Oracle)
				default:
					e.add(ir.Mysql)
				}
			}
		},
		func(f, file, t string, e found) {
			if !strings.HasSuffix(f, ".rs") || !containsAny(t, "Pool", "Connection") {
				return
			}
			for _, m := range rustType.FindAllStringSubmatch(t, -1) {
				switch {
				case m[2] != "":
					e.add(ir.Mysql)
				case m[3] != "":
					e.add(ir.Sqlite)
				default:
					e.add(ir.Postgresql)
				}
			}
		},
		func(f, file, t string, e found) {
			if strings.HasSuffix(f, "Cargo.toml") && rustUses.MatchString(t) {
				for _, m := range rustFeature.FindAllStringSubmatch(t, -1) {
					e.add(engineNamed(m[1] + m[2]))
				}
			}
		},
		func(f, file, t string, e found) {
			switch {
			case strings.HasSuffix(f, "go.mod"):
				for _, m := range goDriver.FindAllStringSubmatch(t, -1) {
					if strings.Contains(m[0], "// indirect") {
						continue
					}
					switch d := m[1]; {
					case containsAny(d, "pgx", "lib/pq", "postgres"):
						e.add(ir.Postgresql)
					case strings.Contains(d, "mysql"):
						e.add(ir.Mysql)
					case strings.Contains(d, "sqlite"):
						e.add(ir.Sqlite)
					case containsAny(d, "mssql", "sqlserver"):
						e.add(ir.Sqlserver)
					default:
						e.add(ir.Oracle)
					}
				}
			case strings.HasPrefix(file, "requirements"), file == "pyproject.toml", file == "Pipfile":
				for _, m := range pythonDriver.FindAllStringSubmatch(t, -1) {
					switch d := strings.ToLower(m[1]); {
					case strings.HasPrefix(d, "psycopg"), d == "asyncpg":
						e.add(ir.Postgresql)
					case d == "aiosqlite":
						e.add(ir.Sqlite)
					case d == "pyodbc", d == "pymssql":
						e.add(ir.Sqlserver)
					case d == "oracledb", d == "cx_oracle":
						e.add(ir.Oracle)
					default:
						e.add(ir.Mysql)
					}
				}
			}
		},
		func(f, file, t string, e found) {
			if strings.Contains(f, "compose") {
				for _, m := range composeImage.FindAllStringSubmatch(t, -1) {
					e.add(engineNamed(m[1]))
				}
			}
		},
	} {
		e := found{}
		for _, f := range mine {
			_, file := split(f)
			look(f, file, p.files[f], e)
		}
		if len(e) > 0 {
			return e.pick()
		}
	}
	return ""
}
