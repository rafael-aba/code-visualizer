package project_test

import (
	"testing"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	. "github.com/rafael-aba/code-visualizer/server/internal/testkit"
)

func TestEngines(t *testing.T) {
	for source, want := range map[string]ir.Engine{
		`URL = "postgres://x"`:                   ir.Postgresql,
		`URL = "postgresql+asyncpg://x"`:         ir.Postgresql,
		`URL = f"MySQL+pymysql://{x}"`:           ir.Mysql,
		`create("mariadb+mariadbconnector", 1)`:  ir.Mariadb,
		`url: PostgresDsn`:                       ir.Postgresql,
		`a = "sqlite:///x"; b = "postgresql://"`: ir.Postgresql,
		`a = "mysql://x"; b = "postgresql://x"`:  "",
		`a = "https://x"; b = 1+2`:               "",
		`a = "notpostgres://x"`:                  "",
		`a = "1"+"mysql"+"2"`:                    "",
		`image = "postgis://x"`:                  "",
	} {
		p, _ := Read(t, Files{"app.py": source})
		if got := p.SQLEngine("repo"); got != want {
			t.Errorf("%s: got %q, want %q", source, got, want)
		}
	}
}

func TestServices(t *testing.T) {
	p, _ := Read(t, Files{
		"a/pyproject.toml":          "",
		"a/x.py":                    "",
		"a/b/requirements.txt":      "",
		"a/b/y.py":                  "",
		"c/z.py":                    "",
		"docs/requirements.txt":     "",
		"crates/Cargo.toml":         "",
		"crates/one/Cargo.toml":     "",
		"crates/one/src/lib.rs":     "",
		"web/Web.csproj":            `<Project Sdk="Microsoft.NET.Sdk.Web"><ProjectReference Include="..\lib\Lib.csproj" />`,
		"web/C.cs":                  "class C : ControllerBase {}",
		"lib/Lib.csproj":            "",
		"lib/L.cs":                  "",
		"env/pyvenv.cfg":            "",
		"env/lib/python/library.py": "",
	})
	for path, want := range map[string]string{
		"a/x.py":                "a",
		"a/b/y.py":              "a/b",
		"c/z.py":                "repo",
		"crates/one/src/lib.rs": "crates",
		"lib/L.cs":              "web",
	} {
		if got := p.ServiceOf(path); got != want {
			t.Errorf("%s: got %s, want %s", path, got, want)
		}
	}
	for _, path := range p.Paths {
		if path == "env/lib/python/library.py" {
			t.Error("read a virtualenv")
		}
	}
}
