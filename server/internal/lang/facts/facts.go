// Package facts is shared by the language front ends. It collects what a piece
// of code does.
package facts

import (
	"slices"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/project"
	"github.com/rafael-aba/code-visualizer/server/internal/sqltext"
	"github.com/rafael-aba/code-visualizer/server/internal/syntax"
)

type Facts struct {
	Calls []ir.Call
	DB    []ir.DBAccess
	HTTP  []ir.HTTPCall
}

// Call records a call to a function in the repo.
func (f *Facts) Call(target string, certain bool, n *syntax.Node) {
	f.Calls = append(f.Calls, ir.Call{Target: target, Certain: certain, Line: n.Line(), Text: n.Snippet()})
}

// Access records a use of a database.
func (f *Facts) Access(engine ir.Engine, table string, op ir.Op, certain bool, n *syntax.Node) {
	x := ir.DBAccess{Engine: engine, Table: table, Op: op, Certain: certain, Line: n.Line()}
	if !slices.ContainsFunc(f.DB, func(o ir.DBAccess) bool {
		return o.Engine == x.Engine && o.Table == x.Table && o.Op == x.Op && o.Line == x.Line
	}) {
		x.Text = n.Snippet()
		f.DB = append(f.DB, x)
	}
}

// SQL records the uses a statement makes of a database.
func (f *Facts) SQL(engine ir.Engine, statement string, n *syntax.Node) {
	uses := sqltext.Tables(statement)
	for _, u := range uses {
		f.Access(engine, u.Table, u.Op, true, n)
	}
	if len(uses) == 0 {
		f.Access(engine, "", ir.Read, true, n)
	}
}

// Request records an HTTP request to another service.
func (f *Facts) Request(method, url string, n *syntax.Node) {
	f.HTTP = append(f.HTTP, ir.HTTPCall{Method: method, URL: url, Line: n.Line(), Text: n.Snippet()})
}

// Engines works out the SQL engine of each of these services.
func Engines(services []string, p *project.Project, out *ir.Program) {
	for _, s := range services {
		if _, ok := out.Engines[s]; !ok {
			out.Engines[s] = p.SQLEngine(s)
		}
	}
}

// Words is a set of the words in a text.
func Words(s string) map[string]bool {
	out := map[string]bool{}
	for w := range strings.FieldsSeq(s) {
		out[w] = true
	}
	return out
}

// Op says whether a method reads or writes, if either.
func Op(method string, reads, writes map[string]bool) (ir.Op, bool) {
	if reads[method] {
		return ir.Read, true
	}
	return ir.Write, writes[method]
}
