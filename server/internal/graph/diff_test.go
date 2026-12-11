package graph_test

import (
	"slices"
	"strings"
	"testing"

	"github.com/rafael-aba/code-visualizer/server/internal/graph"
	. "github.com/rafael-aba/code-visualizer/server/internal/testkit"
)

const mainPy = `from fastapi import FastAPI
from svc import make, In
app = FastAPI()
@app.post('/a')
def a(x: In): return make(x)
@app.get('/b')
def b(): return other()
def other(): return 1
`

const svcPy = `from pydantic import BaseModel
class In(BaseModel):
    n: int
def make(x: In) -> int:
    return 1
`

var base = Files{"main.py": mainPy, "svc.py": svcPy}

func pr(t *testing.T, old, new Files, moved map[string]string) *graph.Graph {
	t.Helper()
	p, after := Read(t, new)
	_, before := Read(t, old)
	before.MoveFiles(moved, p.ServiceOf)
	return graph.Diff(before, after)
}

// marks lists everything marked, as `added a` or `removed a -> b`.
func marks(g *graph.Graph) []string {
	var out []string
	for _, n := range g.Nodes {
		if n.Change != "" {
			out = append(out, string(n.Change)+" "+Label(g, n.ID))
		}
	}
	for _, e := range g.Edges {
		if e.Change != "" {
			out = append(out, string(e.Change)+" "+Label(g, e.Source)+" -> "+Label(g, e.Target))
		}
	}
	slices.Sort(out)
	return out
}

func swap(s, old, new string) string { return strings.ReplaceAll(s, old, new) }

func TestNothingChanged(t *testing.T) {
	Same(t, marks(pr(t, base, base, nil)))
	// moved down and re-indented at line ends only
	moved := "# a comment\n\n" + swap(svcPy, "\n", "  \r\n")
	Same(t, marks(pr(t, base, Files{"main.py": mainPy, "svc.py": moved}, nil)))
}

func TestAChangedBodyMarksOnlyThatBlock(t *testing.T) {
	svc := swap(svcPy, "return 1", "return 2")
	Same(t, marks(pr(t, base, Files{"main.py": mainPy, "svc.py": svc}, nil)), "changed make")
}

func TestAChangedModelMarksTheArrowsThatCarryIt(t *testing.T) {
	svc := swap(svcPy, "n: int", "n: int\n    extra: str")
	g := pr(t, base, Files{"main.py": mainPy, "svc.py": svc}, nil)
	// the API too: that is what its callers send
	Same(t, marks(g), "changed POST /a", "changed POST /a -> make")
	now, then := g.Models["class:svc.py::In"], g.ModelsBefore["class:svc.py::In"]
	if len(now.Fields) != 2 || len(then.Fields) != 1 {
		t.Errorf("now %v, then %v", now, then)
	}
}

func TestAChangedSignatureKeepsTheOldOne(t *testing.T) {
	svc := swap(svcPy, "def make(x: In)", "def make(x: In, n: int = 0)")
	g := pr(t, base, Files{"main.py": mainPy, "svc.py": svc}, nil)
	Same(t, marks(g), "changed POST /a -> make", "changed make")
	for _, e := range g.Edges {
		if e.Change != "" && (len(e.Params) != 2 || len(e.Before.Params) != 1) {
			t.Errorf("now %v, then %v", e.Params, e.Before.Params)
		}
	}
}

func TestRemovedThingsStay(t *testing.T) {
	svc, _, _ := strings.Cut(svcPy, "def make")
	main := swap(mainPy, "return make(x)", "return 0")
	Same(t, marks(pr(t, base, Files{"main.py": main, "svc.py": svc}, nil)),
		"changed POST /a", "removed POST /a -> make", "removed make")
}

func TestADroppedCallDoesNotRemoveTheFunction(t *testing.T) {
	main := swap(mainPy, "return other()", "return 0")
	Same(t, marks(pr(t, base, Files{"main.py": main, "svc.py": svcPy}, nil)),
		"changed GET /b", "removed GET /b -> other")
}

func TestANewlyCalledOldFunctionIsNotNew(t *testing.T) {
	before := swap(mainPy, "return make(x)", "return 0")
	after := swap(before, "def other(): return 1", "def other(): return make(None)")
	Same(t, marks(pr(t, Files{"main.py": before, "svc.py": svcPy}, Files{"main.py": after, "svc.py": svcPy}, nil)),
		"added other -> make", "changed other")
}

func TestRenamedFilesAreNotChanges(t *testing.T) {
	moved := Files{"main.py": swap(mainPy, "from svc", "from lib.svc"), "lib/svc.py": svcPy}
	Same(t, marks(pr(t, base, moved, map[string]string{"svc.py": "lib/svc.py"})))
	// the same move, when Git does not see it as one
	Has(t, marks(pr(t, base, moved, nil)), "removed make")
}

func TestARenamedServiceKeepsItsDatabase(t *testing.T) {
	code := `from fastapi import FastAPI
import sqlite3
app = FastAPI()
@app.get('/')
def home(): sqlite3.connect('x').execute('SELECT * FROM t')
`
	Same(t, marks(pr(t,
		Files{"old/main.py": code, "old/pyproject.toml": ""},
		Files{"new/main.py": code, "new/pyproject.toml": ""},
		map[string]string{"old/main.py": "new/main.py"})))
}

func TestDatabasesShowTableChanges(t *testing.T) {
	code := func(sql, column string) Files {
		return Files{"main.py": `from fastapi import FastAPI
from sqlmodel import SQLModel, Session, select
app = FastAPI()
class Item(SQLModel, table=True):
    id: int
` + column + `
@app.get('/')
def home(db: Session):
    db.exec(select(Item))
    db.execute('` + sql + `')
`}
	}
	g := pr(t, code("SELECT * FROM gone", ""), code("SELECT * FROM fresh", "    name: str"), nil)
	var tables []string
	for _, n := range g.Nodes {
		if n.Database == nil {
			continue
		}
		if n.Change != graph.Changed {
			t.Errorf("the database is %q", n.Change)
		}
		for _, x := range n.Tables {
			tables = append(tables, *x.Name+" "+string(x.Change))
		}
	}
	Same(t, tables, "fresh added", "gone removed", "item changed")
}

func TestAChangedAPIContractKeepsTheOldOne(t *testing.T) {
	main := swap(mainPy, "def a(x: In)", "def a(x: In, dry: bool = False)")
	g := pr(t, base, Files{"main.py": main, "svc.py": svcPy}, nil)
	Same(t, marks(g), "changed POST /a")
	for _, n := range g.Nodes {
		if n.Change != "" && (len(n.Request) != 2 || n.Endpoint.Before == nil || len(n.Endpoint.Before.Request) != 1) {
			t.Errorf("now %v, then %v", n.Request, n.Endpoint.Before)
		}
	}
}

func TestANewPathIsANewAPI(t *testing.T) {
	main := swap(mainPy, "'/b'", "'/c'")
	Same(t, marks(pr(t, base, Files{"main.py": main, "svc.py": svcPy}, nil)),
		"added GET /c", "added GET /c -> other", "removed GET /b", "removed GET /b -> other")
}
