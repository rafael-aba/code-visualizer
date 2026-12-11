package graph

import (
	"cmp"
	"maps"
	"slices"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
)

// Diff charts a pull request: the code after it, with what it changed marked,
// plus whatever it removed.
func Diff(before, after *ir.Program) *Graph {
	// Both charts cover every block that either version shows. Otherwise code
	// that merely stopped being called would look deleted.
	universe := map[string]bool{}
	for _, p := range []*ir.Program{before, after} {
		for _, n := range Build(p).Nodes {
			universe[n.ID] = true
		}
	}
	m := merger{
		was:    sources(before),
		is:     sources(after),
		old:    buildWithin(before, universe),
		new:    buildWithin(after, universe),
		models: map[string]bool{},
	}
	return m.merge()
}

// sources holds the fingerprint of every function, by id.
func sources(p *ir.Program) map[string]uint64 {
	out := map[string]uint64{}
	for _, f := range p.Functions {
		out[f.ID] = f.Hash
	}
	return out
}

type merger struct {
	was, is  map[string]uint64
	old, new *Graph
	// models that changed
	models map[string]bool
}

func (m *merger) merge() *Graph {
	m.changedModels()
	m.blocks()
	m.arrows()

	out := m.new
	out.ModelsBefore = map[string]*ModelInfo{}
	for id, then := range m.old.Models {
		now := out.Models[id]
		if now == nil {
			out.Models[id] = then
		} else if !sameFields(now.Fields, then.Fields) {
			out.ModelsBefore[id] = then
		}
	}
	return out
}

// changedModels finds models whose own fields changed, or that carry one that
// did.
func (m *merger) changedModels() {
	for _, of := range []map[string]*ModelInfo{m.old.Models, m.new.Models} {
		for id := range of {
			then, now := m.old.Models[id], m.new.Models[id]
			if then != nil && now != nil && sameFields(then.Fields, now.Fields) {
				continue
			}
			// An interface in a signature is a service being handed over. A new
			// method on it does not change what is sent.
			if cmp.Or(now, then).Kind != ir.Interface {
				m.models[id] = true
			}
		}
	}
	// A payload changes when a model nested in it does. Database models are the
	// exception: their relationships link everything to everything, but nobody
	// sends a whole database.
	for grew := true; grew; {
		grew = false
		for id, now := range m.new.Models {
			if now.isTable || m.models[id] {
				continue
			}
			for _, f := range now.Fields {
				if m.anyChanged(f.Type.Models) {
					m.models[id] = true
					grew = true
					break
				}
			}
		}
	}
}

func (m *merger) anyChanged(models []string) bool {
	return slices.ContainsFunc(models, func(id string) bool { return m.models[id] })
}

func (m *merger) blocks() {
	oldNodes, at := map[string]*Node{}, map[string]*Node{}
	for _, n := range m.old.Nodes {
		oldNodes[n.ID] = n
	}
	for _, n := range m.new.Nodes {
		at[n.ID] = n
		if n.Kind != "function" && oldNodes[n.ID] == nil {
			n.markAll(Added)
			continue
		}
		if n.Database != nil || n.HTTP != nil {
			continue
		}
		// An endpoint is as changed as the function that handles it.
		code := n.ID
		if _, handler, ok := strings.Cut(n.ID, "|"); ok {
			code = handler
		}
		then, existed := m.was[code]
		now, exists := m.is[code]
		if !existed {
			n.Change = Added
		} else if !exists || then != now {
			n.Change = Changed
		}
	}
	nodes := m.new.Nodes
	for _, o := range m.old.Nodes {
		n := at[o.ID]
		switch {
		case n == nil:
			o.markAll(Removed)
			nodes = append(nodes, o)
		case n.Database != nil && o.Database != nil:
			if mergeTables(o.Database, n.Database) {
				n.Change = Changed
			}
		case n.HTTP != nil && o.HTTP != nil:
			if requests, changed := mergeRequests(o.Requests, n.Requests); changed {
				n.Requests = requests
				n.Change = Changed
			}
		case n.Endpoint != nil && o.Endpoint != nil:
			then, now := o.EndpointContract, &n.EndpointContract
			same := sameParams(then.Request, now.Request) && sameTypes(then.Response, now.Response)
			// Its models are on no arrow, so the API itself says they changed.
			if n.Change == "" && (!same || m.anyChanged(then.models()) || m.anyChanged(now.models())) {
				n.Change = Changed
			}
			if !same {
				n.Endpoint.Before = &then
			}
		}
	}
	// Removed APIs go next to the ones they used to sit beside.
	slices.SortStableFunc(nodes, func(a, b *Node) int {
		if a.Endpoint == nil || b.Endpoint == nil {
			return cmp.Compare(btoi(a.Endpoint == nil), btoi(b.Endpoint == nil))
		}
		return cmp.Or(
			strings.Compare(a.Service, b.Service),
			strings.Compare(a.File, b.File),
			cmp.Compare(a.Line, b.Line),
		)
	})
	m.new.Nodes = nodes
}

func (m *merger) arrows() {
	changedTables := map[pair]bool{}
	for _, n := range m.new.Nodes {
		if n.Database == nil {
			continue
		}
		for _, t := range n.Tables {
			if t.Change == Changed && t.Name != nil {
				changedTables[pair{n.ID, *t.Name}] = true
			}
		}
	}
	oldIDs, at := map[string]bool{}, map[string]*Edge{}
	for _, e := range m.old.Edges {
		oldIDs[e.ID] = true
	}
	for _, e := range m.new.Edges {
		at[e.ID] = e
		if !oldIDs[e.ID] {
			e.Change = Added
		}
	}
	for _, o := range m.old.Edges {
		e := at[o.ID]
		if e == nil {
			o.Change = Removed
			m.new.Edges = append(m.new.Edges, o)
			continue
		}
		changed := false
		switch e.Kind {
		case "call":
			changed = m.anyChanged(e.models()) || m.anyChanged(o.models())
		case "database":
			changed = slices.ContainsFunc(e.Tables, func(t EdgeTable) bool {
				return changedTables[pair{e.Target, deref(t.Name)}]
			})
		}
		if tables, differ := mergeEdgeTables(o.Tables, e.Tables); differ {
			e.Tables = tables
			changed = true
		}
		if requests, differ := mergeRequests(o.Requests, e.Requests); differ {
			e.Requests = requests
			changed = true
		}
		if !sameParams(o.Params, e.Params) || !sameReturns(o.Returns, e.Returns) {
			e.Before = &Contract{Params: o.Params, Returns: o.Returns}
			changed = true
		}
		if changed {
			e.Change = Changed
		}
	}
}

func btoi(b bool) int {
	if b {
		return 1
	}
	return 0
}

func (n *Node) markAll(c Change) {
	n.Change = c
	if n.Database != nil {
		for _, t := range n.Tables {
			t.Change = c
		}
	}
	if n.HTTP != nil {
		for i := range n.Requests {
			n.Requests[i].Change = c
		}
	}
}

func (c *EndpointContract) models() []string {
	out := paramModels(c.Request)
	for _, r := range c.Response {
		out = append(out, r.Models...)
	}
	return out
}

func (e *Edge) models() []string {
	out := paramModels(e.Params)
	if e.Returns != nil {
		out = append(out, e.Returns.Models...)
	}
	return out
}

func paramModels(ps []ir.Param) []string {
	var out []string
	for _, p := range ps {
		out = append(out, p.Type.Models...)
	}
	return out
}

func sameReturns(a, b *ir.TypeRef) bool {
	if a == nil || b == nil {
		return a == b
	}
	return a.Same(*b)
}

func sameTypes(a, b []ir.TypeRef) bool { return slices.EqualFunc(a, b, ir.TypeRef.Same) }

func sameParams(a, b []ir.Param) bool {
	return slices.EqualFunc(a, b, func(x, y ir.Param) bool {
		return x.Name == y.Name && x.Default == y.Default && x.Type.Same(y.Type)
	})
}

func sameFields(a, b []ir.Field) bool {
	return slices.EqualFunc(a, b, func(x, y ir.Field) bool {
		return x.Name == y.Name && x.Type.Same(y.Type)
	})
}

// mergeTables marks tables the pull request starts using, stops using, or
// redefines.
func mergeTables(old, new *Database) bool {
	changed := false
	had := map[string]*Table{}
	for _, t := range old.Tables {
		had[t.name()] = t
	}
	for _, t := range new.Tables {
		o := had[t.name()]
		delete(had, t.name())
		if o == nil {
			t.Change = Added
		} else if !sameFields(o.Fields, t.Fields) {
			t.Change = Changed
			t.Before = &o.Fields
		}
		changed = changed || t.Change != ""
	}
	for _, t := range had {
		t.Change = Removed
		changed = true
		new.Tables = append(new.Tables, t)
	}
	sortTables(new.Tables)
	return changed
}

// merge marks what is only in new as added, and adds what is only in old as
// removed. It also reports whether there was any of either.
func merge[T any, K comparable](old, new []T, key func(T) K, change func(*T) *Change) ([]T, bool) {
	keys := func(of []T) map[K]bool {
		out := map[K]bool{}
		for _, x := range of {
			out[key(x)] = true
		}
		return out
	}
	had, has := keys(old), keys(new)
	out := slices.Clone(new)
	for i := range out {
		if !had[key(out[i])] {
			*change(&out[i]) = Added
		}
	}
	for _, x := range old {
		if !has[key(x)] {
			*change(&x) = Removed
			out = append(out, x)
		}
	}
	return out, !maps.Equal(had, has)
}

func mergeRequests(old, new []Request) ([]Request, bool) {
	return merge(old, new,
		func(r Request) pair { return pair{r.Method, r.URL} },
		func(r *Request) *Change { return &r.Change })
}

func mergeEdgeTables(old, new []EdgeTable) ([]EdgeTable, bool) {
	return merge(old, new,
		func(t EdgeTable) pair { return pair{deref(t.Name), string(t.Op)} },
		func(t *EdgeTable) *Change { return &t.Change })
}
