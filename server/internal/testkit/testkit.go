// Package testkit is shared by the tests: it analyzes files given as text.
package testkit

import (
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/rafael-aba/code-visualizer/server/internal/graph"
	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/lang"
	"github.com/rafael-aba/code-visualizer/server/internal/project"
)

// Files maps paths to contents.
type Files map[string]string

// Read analyzes a repository.
func Read(t testing.TB, files Files) (*project.Project, *ir.Program) {
	t.Helper()
	dir := t.TempDir()
	for p, s := range files {
		p = filepath.Join(dir, p)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(s), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	p := project.Load(dir, "repo")
	return p, lang.Analyze(p)
}

// Chart charts a repository.
func Chart(t testing.TB, files Files) *graph.Graph {
	t.Helper()
	_, p := Read(t, files)
	return graph.Build(p)
}

// Endpoints lists the APIs on a chart, as `GET /x`.
func Endpoints(g *graph.Graph) []string {
	var out []string
	for _, n := range g.Nodes {
		if n.Endpoint != nil {
			out = append(out, n.Method+" "+n.Path)
		}
	}
	slices.Sort(out)
	return out
}

// Label is what a block says; an API's is `GET /x`.
func Label(g *graph.Graph, id string) string {
	for _, n := range g.Nodes {
		if n.ID == id && n.Endpoint != nil {
			return n.Method + " " + n.Path
		}
		if n.ID == id {
			return n.Label
		}
	}
	return "?"
}

// Arrows lists what leaves a block, by its label or an API's handler:
// `-> x`, or `~> x` for a guess.
func Arrows(g *graph.Graph, from string) []string {
	var out []string
	for _, n := range g.Nodes {
		if n.Label != from && Label(g, n.ID) != from {
			continue
		}
		for _, e := range g.Edges {
			if e.Source != n.ID {
				continue
			}
			arrow := "~> "
			if e.Certain {
				arrow = "-> "
			}
			for _, t := range g.Nodes {
				if t.ID == e.Target {
					out = append(out, arrow+t.Label)
				}
			}
		}
	}
	slices.Sort(out)
	return out
}

// Databases lists every database on a chart, as `Engine: table, table`.
func Databases(g *graph.Graph) []string {
	var out []string
	for _, n := range g.Nodes {
		if n.Database == nil {
			continue
		}
		var tables []string
		for _, t := range n.Tables {
			if t.Name == nil {
				tables = append(tables, "?")
			} else {
				tables = append(tables, *t.Name)
			}
		}
		out = append(out, n.Engine.Label()+": "+strings.Join(tables, ", "))
	}
	slices.Sort(out)
	return out
}

// Same fails the test unless two lists are equal.
func Same(t testing.TB, got []string, want ...string) {
	t.Helper()
	if !slices.Equal(got, want) {
		t.Errorf("\n got %q\nwant %q", got, want)
	}
}

// Has fails the test unless a list contains all of these.
func Has(t testing.TB, got []string, want ...string) {
	t.Helper()
	for _, w := range want {
		if !slices.Contains(got, w) {
			t.Errorf("no %q in %q", w, got)
		}
	}
}

// Calls lists what an API or function calls, by label or `GET /x`. Guesses are
// marked `~`.
func Calls(g *graph.Graph, from string) []string {
	var out []string
	for _, e := range g.Edges {
		if e.Kind != "call" || Label(g, e.Source) != from {
			continue
		}
		mark := "~"
		if e.Certain {
			mark = ""
		}
		out = append(out, mark+Label(g, e.Target))
	}
	slices.Sort(out)
	return out
}

// Contract lists what an API receives, then what it returns.
func Contract(g *graph.Graph, api string) []string {
	var out []string
	for _, n := range g.Nodes {
		if n.Endpoint == nil || Label(g, n.ID) != api {
			continue
		}
		for _, p := range n.Request {
			out = append(out, p.Name+" "+p.Type.Text)
		}
		out = append(out, "->")
		for _, t := range n.Response {
			out = append(out, t.Text)
		}
	}
	return out
}

// Requests lists the HTTP requests on a chart.
func Requests(g *graph.Graph) []string {
	var out []string
	for _, e := range g.Edges {
		for _, r := range e.Requests {
			out = append(out, r.Method+" "+r.URL)
		}
	}
	slices.Sort(out)
	return out
}

// Written lists the tables a chart's APIs write to.
func Written(g *graph.Graph) []string {
	var out []string
	for _, n := range g.Nodes {
		if n.Database == nil {
			continue
		}
		for _, x := range n.Tables {
			if x.Name != nil && slices.ContainsFunc(x.Uses, func(u graph.TableUse) bool { return u.Op == ir.Write }) {
				out = append(out, *x.Name)
			}
		}
	}
	slices.Sort(out)
	return out
}
