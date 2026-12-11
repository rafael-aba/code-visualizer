// Package graph turns a Program into the chart: everything reachable from an
// endpoint.
package graph

import (
	"cmp"
	"slices"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
)

// Change is what a pull request did to something. Empty when nothing, or when
// this is not a pull request.
type Change string

const (
	Added   Change = "added"
	Changed Change = "changed"
	Removed Change = "removed"
)

type Graph struct {
	Nodes ir.List[*Node] `json:"nodes"`
	Edges ir.List[*Edge] `json:"edges"`
	// Models holds every class any contract on the chart mentions, by id.
	Models map[string]*ModelInfo `json:"models"`
	// ModelsBefore says how the models a pull request changed looked before it.
	ModelsBefore map[string]*ModelInfo `json:"modelsBefore,omitempty"`
	Warnings     ir.List[string]       `json:"warnings"`
}

type ModelInfo struct {
	Name   string            `json:"name"`
	Kind   ir.ClassKind      `json:"kind"`
	File   string            `json:"file"`
	Line   int               `json:"line"`
	Fields ir.List[ir.Field] `json:"fields"`
	// isTable: maps to a database table.
	isTable bool
}

// Node is a block. Exactly one of Endpoint, Database and HTTP is set, or none
// for a function.
type Node struct {
	ID      string `json:"id"`
	Label   string `json:"label"`
	Service string `json:"service"`
	*Loc
	Kind string `json:"kind"`
	*Endpoint
	*Database
	*HTTP
	Change Change `json:"change,omitempty"`
}

type Loc struct {
	File    string `json:"file"`
	Line    int    `json:"line"`
	EndLine int    `json:"endLine"`
}

type Endpoint struct {
	Method string `json:"method"`
	Path   string `json:"path"`
	EndpointContract
	// Before the pull request, if it changed.
	Before *EndpointContract `json:"before,omitempty"`
}

// EndpointContract is what an API's caller sends, and what it gets back.
type EndpointContract struct {
	Request  ir.List[ir.Param]   `json:"request"`
	Response ir.List[ir.TypeRef] `json:"response"`
}

type Database struct {
	Engine ir.Engine       `json:"engine"`
	Tables ir.List[*Table] `json:"tables"`
}

type HTTP struct {
	Requests ir.List[Request] `json:"requests"`
}

type Table struct {
	// Name is absent when the analyzer could not tell which table is hit.
	Name   *string           `json:"name"`
	Fields ir.List[ir.Field] `json:"fields"`
	Uses   ir.List[TableUse] `json:"uses"`
	Change Change            `json:"change,omitempty"`
	// Before holds the columns before the pull request, if it changed them.
	Before *ir.List[ir.Field] `json:"before,omitempty"`
}

func (t *Table) name() string { return deref(t.Name) }

type TableUse struct {
	// Node is the block that touches the table.
	Node    string `json:"node"`
	Op      ir.Op  `json:"op"`
	Certain bool   `json:"certain"`
	File    string `json:"file"`
	Line    int    `json:"line"`
	Text    string `json:"text"`
}

type Request struct {
	Node   string `json:"node"`
	Method string `json:"method"`
	URL    string `json:"url"`
	File   string `json:"file"`
	Line   int    `json:"line"`
	Change Change `json:"change,omitempty"`
}

type Edge struct {
	ID     string `json:"id"`
	Source string `json:"source"`
	Target string `json:"target"`
	// Kind is "call", "database" or "http".
	Kind string `json:"kind"`
	// Certain is false when the target is a guess; drawn dashed.
	Certain bool        `json:"certain"`
	Params  []ir.Param  `json:"params,omitempty"`
	Returns *ir.TypeRef `json:"returns,omitempty"`
	// Tables is for database edges, Requests for HTTP edges.
	Tables   []EdgeTable   `json:"tables,omitempty"`
	Requests []Request     `json:"requests,omitempty"`
	Sites    ir.List[Site] `json:"sites"`
	Change   Change        `json:"change,omitempty"`
	// Before is the contract before the pull request, if it changed.
	Before *Contract `json:"before,omitempty"`
}

type Contract struct {
	Params  ir.List[ir.Param] `json:"params"`
	Returns *ir.TypeRef       `json:"returns,omitempty"`
}

type EdgeTable struct {
	Name   *string `json:"name"`
	Op     ir.Op   `json:"op"`
	Change Change  `json:"change,omitempty"`
}

type Site struct {
	File string `json:"file"`
	Line int    `json:"line"`
	Text string `json:"text"`
}

func deref(s *string) string {
	if s == nil {
		return ""
	}
	return *s
}

func optional(s string) *string {
	if s == "" {
		return nil
	}
	return &s
}

type pair struct{ a, b string }

type builder struct {
	p         *ir.Program
	functions map[string]*ir.Function
	// handlers maps a handler function's id to its endpoint block ids.
	handlers map[string][]string
	// byTable finds the class of a service's table.
	byTable map[pair]*ir.Class
	// universe, when set, is all that goes on the chart.
	universe map[string]bool
	nodes    map[string]*Node
	order    []*Node
	edges    []*Edge
	edgeAt   map[pair]*Edge
	queue    []string
}

// Build charts everything reachable from an endpoint.
func Build(p *ir.Program) *Graph { return buildWithin(p, nil) }

// buildWithin charts everything reachable from an endpoint or, given a
// universe of block ids, exactly those blocks (as far as they exist) and what
// connects them.
func buildWithin(p *ir.Program, universe map[string]bool) *Graph {
	b := &builder{
		p:         p,
		functions: map[string]*ir.Function{},
		handlers:  map[string][]string{},
		byTable:   map[pair]*ir.Class{},
		universe:  universe,
		nodes:     map[string]*Node{},
		edgeAt:    map[pair]*Edge{},
	}
	for _, f := range p.Functions {
		b.functions[f.ID] = f
	}
	for _, c := range p.Classes {
		if c.Table != "" {
			b.byTable[pair{c.Service, c.Table}] = c
		}
	}
	endpoints := slices.Clone(p.Endpoints)
	slices.SortStableFunc(endpoints, func(x, y *ir.Endpoint) int {
		file := func(e *ir.Endpoint) (string, int) {
			if f := b.functions[e.Handler]; f != nil {
				return f.File, f.Line
			}
			return "", 0
		}
		xf, xl := file(x)
		yf, yl := file(y)
		return cmp.Or(
			strings.Compare(x.Service, y.Service),
			strings.Compare(xf, yf),
			cmp.Compare(xl, yl),
			strings.Compare(x.Path, y.Path),
			strings.Compare(x.Method, y.Method),
		)
	})
	id := func(e *ir.Endpoint) string { return "ep:" + e.Method + " " + e.Path + "|" + e.Handler }
	for _, e := range endpoints {
		b.handlers[e.Handler] = append(b.handlers[e.Handler], id(e))
		f := b.functions[e.Handler]
		if f == nil {
			continue
		}
		b.add(&Node{
			ID: id(e), Label: f.Label, Service: e.Service, Loc: loc(f), Kind: "endpoint",
			Endpoint: &Endpoint{
				Method: e.Method, Path: e.Path,
				EndpointContract: EndpointContract{Request: e.Request, Response: e.Response},
			},
		})
	}
	for _, e := range endpoints {
		f := b.functions[e.Handler]
		if f == nil {
			continue
		}
		b.expand(id(e), f)
		for _, c := range e.ExtraCalls {
			b.call(id(e), f, c)
		}
	}
	// Blocks asked for that no endpoint leads to any more.
	for _, f := range p.Functions {
		if universe[f.ID] && b.handlers[f.ID] == nil {
			b.queue = append(b.queue, f.ID)
		}
	}
	seen := map[string]bool{}
	for len(b.queue) > 0 {
		id := b.queue[0]
		b.queue = b.queue[1:]
		f := b.functions[id]
		if seen[id] || f == nil || !b.allowed(id) {
			continue
		}
		seen[id] = true
		b.add(&Node{ID: id, Label: f.Label, Service: f.Service, Loc: loc(f), Kind: "function"})
		b.expand(id, f)
	}
	return b.finish()
}

func loc(f *ir.Function) *Loc { return &Loc{f.File, f.Line, f.EndLine} }

func (b *builder) allowed(id string) bool { return b.universe == nil || b.universe[id] }

func (b *builder) add(n *Node) *Node {
	if have := b.nodes[n.ID]; have != nil {
		return have
	}
	if b.allowed(n.ID) {
		b.nodes[n.ID] = n
		b.order = append(b.order, n)
	}
	// When not on the chart, what is added to it goes nowhere.
	return n
}

// edge returns the arrow between two blocks, or nil if it has no place on the
// chart.
func (b *builder) edge(source, target, kind string, certain bool) *Edge {
	if !b.allowed(target) {
		return nil
	}
	key := pair{source, target}
	e := b.edgeAt[key]
	if e == nil {
		e = &Edge{ID: source + "=>" + target, Source: source, Target: target, Kind: kind}
		b.edgeAt[key] = e
		b.edges = append(b.edges, e)
	}
	e.Certain = e.Certain || certain
	return e
}

func (b *builder) call(from string, f *ir.Function, c ir.Call) {
	target := b.functions[c.Target]
	if target == nil {
		return
	}
	// Another endpoint's handler is that endpoint's block, not a new one.
	targets := b.handlers[c.Target]
	if targets == nil {
		b.queue = append(b.queue, c.Target)
		targets = []string{c.Target}
	}
	for _, t := range targets {
		if t == from {
			continue
		}
		if e := b.edge(from, t, "call", c.Certain); e != nil {
			e.Params = target.Params
			e.Returns = &target.Returns
			e.site(f.File, c.Line, c.Text)
		}
	}
}

// expand adds everything one function touches.
func (b *builder) expand(from string, f *ir.Function) {
	for _, c := range f.Calls {
		if c.Target != f.ID {
			b.call(from, f, c)
		}
	}
	for _, a := range f.DB {
		b.database(from, f, a)
	}
	for _, h := range f.HTTP {
		b.http(from, f, h)
	}
}

func (b *builder) database(from string, f *ir.Function, a ir.DBAccess) {
	engine := cmp.Or(a.Engine, b.p.Engines[f.Service], ir.UnknownEngine)
	// As in "Postgresql".
	name := strings.ToUpper(string(engine[:1])) + string(engine[1:])
	id := "db:" + f.Service + ":" + name
	n := b.add(&Node{
		ID: id, Label: engine.Label(), Service: f.Service, Kind: "database",
		Database: &Database{Engine: engine},
	})
	i := slices.IndexFunc(n.Tables, func(t *Table) bool { return t.name() == a.Table })
	if i < 0 {
		t := &Table{Name: optional(a.Table)}
		if c := b.byTable[pair{f.Service, a.Table}]; c != nil {
			t.Fields = c.Fields
		}
		i = len(n.Tables)
		n.Tables = append(n.Tables, t)
	}
	t := n.Tables[i]
	t.Uses = append(t.Uses, TableUse{from, a.Op, a.Certain, f.File, a.Line, a.Text})

	e := b.edge(from, id, "database", a.Certain)
	if e == nil {
		return
	}
	if !slices.ContainsFunc(e.Tables, func(t EdgeTable) bool { return deref(t.Name) == a.Table && t.Op == a.Op }) {
		e.Tables = append(e.Tables, EdgeTable{Name: optional(a.Table), Op: a.Op})
	}
	e.site(f.File, a.Line, a.Text)
}

func (b *builder) http(from string, f *ir.Function, h ir.HTTPCall) {
	host := cmp.Or(h.Host(), unknownHost)
	id := "http:" + f.Service + ":" + host
	n := b.add(&Node{ID: id, Label: host, Service: f.Service, Kind: "http", HTTP: &HTTP{}})
	r := Request{Node: from, Method: h.Method, URL: h.URL, File: f.File, Line: h.Line}
	if strings.HasPrefix(h.Method, "{") {
		// a method picked at run time
		r.Method = "ANY"
	}
	n.Requests = append(n.Requests, r)
	if e := b.edge(from, id, "http", true); e != nil {
		e.Requests = append(e.Requests, r)
		e.site(f.File, h.Line, h.Text)
	}
}

func (b *builder) finish() *Graph {
	// Models reachable from any contract shown, following field types.
	var want []string
	params := func(ps []ir.Param) {
		for _, p := range ps {
			want = append(want, p.Type.Models...)
		}
	}
	for _, e := range b.edges {
		params(e.Params)
		if e.Returns != nil {
			want = append(want, e.Returns.Models...)
		}
	}
	for _, n := range b.order {
		if n.Database != nil {
			sortTables(n.Tables)
		}
		if n.Endpoint != nil {
			params(n.Request)
			for _, r := range n.Response {
				want = append(want, r.Models...)
			}
		}
	}
	classes := map[string]*ir.Class{}
	for _, c := range b.p.Classes {
		classes[c.ID] = c
	}
	models := map[string]*ModelInfo{}
	for len(want) > 0 {
		id := want[len(want)-1]
		want = want[:len(want)-1]
		c := classes[id]
		if c == nil || models[id] != nil {
			continue
		}
		models[id] = &ModelInfo{c.Name, c.Kind, c.File, c.Line, c.Fields, c.Table != ""}
		for _, f := range c.Fields {
			want = append(want, f.Type.Models...)
		}
	}
	return &Graph{Nodes: b.order, Edges: b.edges, Models: models, Warnings: b.p.Warnings}
}

// sortTables puts named tables in alphabetical order, the unknown one last.
func sortTables(tables []*Table) {
	slices.SortStableFunc(tables, func(a, b *Table) int {
		if (a.Name == nil) != (b.Name == nil) {
			if a.Name == nil {
				return 1
			}
			return -1
		}
		return strings.Compare(a.name(), b.name())
	})
}

func (e *Edge) site(file string, line int, text string) {
	if s := (Site{file, line, text}); !slices.Contains(e.Sites, s) {
		e.Sites = append(e.Sites, s)
	}
}

const unknownHost = "Unknown service"
