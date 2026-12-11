package csharp

import (
	"slices"
	"strconv"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/syntax"
)

// The symbol table: every type and member in the repo's C# code, and how names
// resolve between them.

type node = syntax.Node

type file struct {
	path, src string
	root      *node
}

// none stands for "no type" or "no function".
const none = -1

type shape uint8

const (
	classShape shape = iota
	interfaceShape
	enumShape
)

// member is a field or property.
type member struct {
	name       string
	file       int
	typ, value *node
	// getter is the function of the getter when it has code, or none.
	getter int
	// listed: worth listing as part of a model.
	listed bool
}

// placed is a node and the file it is in.
type placed struct {
	file int
	node *node
}

type enumValue struct{ name, value string }

type typeInfo struct {
	id, name, full, namespace string
	// outer is the type it is nested in, or none.
	outer, file int
	node        *node
	shape       shape
	isAbstract  bool
	typeParams  []string
	// bases holds the base class and interfaces as written.
	bases, attrs []placed
	methods      map[string][]int
	ctors        []int
	members      []*member
	byMember     map[string]*member
	values       []enumValue
}

type param struct {
	name       string
	typ, deflt *node
	attrs      []*node
	isThis     bool
	// rest: `params T[] rest`
	rest bool
}

type role uint8

const (
	method role = iota
	ctor
	getter
)

type function struct {
	id, label, name string
	file, class     int
	node            *node
	params          []param
	ret             *node
	typeParams      []string
	role            role
	attrs           []*node
	hasBody, isEmpty,
	isStatic, isPublic bool
}

type index struct {
	files  []*file
	types  []*typeInfo
	funcs  []*function
	byName map[string][]int
	// extensions holds extension methods by name.
	extensions map[string][]int
	// getters holds the names of properties with code in their getter.
	getters      map[string]bool
	usings       []map[string]bool
	aliases      []map[string]*node
	globalUsings map[string]bool
	byFull       map[string]int
	ids          map[string]int
}

func oneOf(s string, of ...string) bool { return slices.Contains(of, s) }

func hasModifier(n *node, m string) bool {
	return slices.ContainsFunc(n.Named(), func(c *node) bool { return c.Kind == "modifier" && c.Text() == m })
}

func attributes(n *node) []*node {
	var out []*node
	for _, l := range n.Named() {
		if l.Kind != "attribute_list" {
			continue
		}
		for _, a := range l.Named() {
			if a.Kind == "attribute" {
				out = append(out, a)
			}
		}
	}
	return out
}

// attrName is the `Route` in `[Route("x")]`, `[My.RouteAttribute]`, or
// `[Route<T>]`.
func attrName(a *node) string { return strings.TrimSuffix(simpleName(a.Field("name")), "Attribute") }

// simpleName is the last identifier of a possibly qualified, possibly generic
// name.
func simpleName(n *node) string {
	switch {
	case n.Is("qualified_name", "alias_qualified_name"):
		return simpleName(n.Field("name"))
	case n.Is("generic_name"):
		return n.NamedChild(0).Text()
	}
	return n.Text()
}

// nameParts lists the identifiers of a qualified name: `A.B<C>.D` is A, B, D.
func nameParts(n *node) []string {
	switch {
	case n == nil:
		return nil
	case n.Kind == "qualified_name":
		return append(nameParts(n.Field("qualifier")), nameParts(n.Field("name"))...)
	case n.Kind == "alias_qualified_name":
		return nameParts(n.Field("name"))
	}
	return []string{simpleName(n)}
}

func typeArgs(n *node) []*node {
	switch {
	case n.Is("generic_name"):
		return n.Child("type_argument_list").Named()
	case n.Is("qualified_name"):
		return typeArgs(n.Field("name"))
	}
	return nil
}

func typeParams(n *node) []string {
	var out []string
	for _, p := range n.Child("type_parameter_list").Named() {
		if x := p.Field("name"); x != nil {
			out = append(out, x.Text())
		}
	}
	return out
}

func isType(n *node) bool {
	return n.Is("class_declaration", "record_declaration", "struct_declaration",
		"record_struct_declaration", "interface_declaration", "enum_declaration")
}

// isWrapper: preprocessor directives and syntax errors, which can have
// declarations in them.
func isWrapper(n *node) bool { return strings.HasPrefix(n.Kind, "preproc") || n.Kind == "ERROR" }

func newIndex(files []*file) *index {
	ix := &index{
		files:        files,
		byName:       map[string][]int{},
		extensions:   map[string][]int{},
		getters:      map[string]bool{},
		globalUsings: map[string]bool{},
		byFull:       map[string]int{},
		ids:          map[string]int{},
	}
	for i, f := range files {
		ix.usings = append(ix.usings, map[string]bool{})
		ix.aliases = append(ix.aliases, map[string]*node{})
		ns := ""
		ix.scan(i, f.root, &ns)
	}
	for i, f := range ix.funcs {
		if len(f.params) > 0 && f.params[0].isThis {
			ix.extensions[f.name] = append(ix.extensions[f.name], i)
		}
	}
	return ix
}

func (ix *index) unique(id string) string {
	ix.ids[id]++
	if n := ix.ids[id]; n > 1 {
		return id + "#" + strconv.Itoa(n)
	}
	return id
}

func (ix *index) scan(file int, n *node, ns *string) {
	for _, c := range n.Named() {
		switch {
		case c.Kind == "using_directive":
			ix.using(file, c)
		case c.Kind == "file_scoped_namespace_declaration":
			// covers what follows it
			if x := c.Field("name"); x != nil {
				*ns = x.Text()
			}
			ix.scan(file, c, ns)
		case c.Kind == "namespace_declaration":
			inner := c.Field("name").Text()
			if *ns != "" {
				inner = *ns + "." + inner
			}
			ix.scan(file, c.Field("body"), &inner)
		case isType(c):
			ix.addType(file, c, *ns, none)
		case isWrapper(c):
			ix.scan(file, c, ns)
		}
	}
}

func (ix *index) using(file int, n *node) {
	parts := n.Named()
	if len(parts) == 0 {
		return
	}
	target := parts[len(parts)-1]
	if a := n.Field("name"); a != nil {
		ix.aliases[file][a.Text()] = target
	} else if strings.HasPrefix(strings.TrimSpace(n.Text()), "global") {
		ix.globalUsings[target.Text()] = true
	} else {
		ix.usings[file][target.Text()] = true
	}
}

func (ix *index) addType(file int, n *node, ns string, outer int) {
	if n.Field("name") == nil {
		return
	}
	name := n.Field("name").Text()
	full := name
	if outer != none {
		full = ix.types[outer].full + "." + name
	} else if ns != "" {
		full = ns + "." + name
	}
	params := typeParams(n)
	// Parts of a partial class share one entry.
	key := full + "`" + strconv.Itoa(len(params))
	id, known := ix.byFull[key]
	if !known {
		id = len(ix.types)
		t := &typeInfo{
			id: ix.unique("class:" + ix.files[file].path + "::" + full), name: name, full: full,
			namespace: ns, outer: outer, file: file, node: n, typeParams: params,
			methods: map[string][]int{}, byMember: map[string]*member{},
		}
		switch n.Kind {
		case "interface_declaration":
			t.shape = interfaceShape
		case "enum_declaration":
			t.shape = enumShape
		}
		ix.byFull[key] = id
		ix.byName[name] = append(ix.byName[name], id)
		ix.types = append(ix.types, t)
	}
	t := ix.types[id]
	t.isAbstract = t.isAbstract || hasModifier(n, "abstract")
	for _, a := range attributes(n) {
		t.attrs = append(t.attrs, placed{file, a})
	}
	for _, c := range n.Child("base_list").Named() {
		if c.Kind == "primary_constructor_base_type" {
			if x := c.Field("type"); x != nil {
				c = x
			} else if x := c.NamedChild(0); x != nil {
				c = x
			}
		}
		if c.Kind != "argument_list" && n.Kind != "enum_declaration" {
			t.bases = append(t.bases, placed{file, c})
		}
	}
	// Primary constructor and positional record parameters act as members.
	for _, p := range paramsIn(n.Child("parameter_list")) {
		t.add(&member{
			name: p.name, file: file, typ: p.typ, getter: none,
			listed: strings.HasPrefix(n.Kind, "record"),
		})
	}
	ix.body(file, n.Field("body"), id, ns)
}

func (t *typeInfo) add(m *member) {
	if t.byMember[m.name] == nil {
		t.byMember[m.name] = m
		t.members = append(t.members, m)
	}
}

// methodIDs lists its methods in the order they are written.
func (t *typeInfo) methodIDs() []int {
	var out []int
	for _, ids := range t.methods {
		out = append(out, ids...)
	}
	slices.Sort(out)
	return out
}

func (ix *index) body(file int, b *node, id int, ns string) {
	t := ix.types[id]
	for _, c := range b.Named() {
		switch {
		case c.Kind == "enum_member_declaration":
			t.values = append(t.values, enumValue{c.Field("name").Text(), c.Field("value").Text()})
		case c.Kind == "method_declaration":
			ix.addFunc(file, c, id, method)
		case c.Kind == "constructor_declaration":
			ix.addFunc(file, c, id, ctor)
		case c.Kind == "property_declaration":
			ix.property(file, c, id)
		case c.Kind == "field_declaration", c.Kind == "event_field_declaration":
			d := c.Child("variable_declaration")
			listed := hasModifier(c, "public") && !hasModifier(c, "const")
			for _, v := range declarators(d) {
				t.add(&member{
					name: v.name.Text(), file: file, typ: d.Field("type"), value: v.first, getter: none,
					listed: listed,
				})
			}
		case isType(c):
			ix.addType(file, c, ns, id)
		case isWrapper(c):
			ix.body(file, c, id, ns)
		}
	}
}

// declarator is one of the variables in a declaration. first and last are the
// ends of what comes after the name.
type declarator struct{ name, first, last *node }

func declarators(d *node) []declarator {
	var out []declarator
	for _, v := range d.Named() {
		x := declarator{name: v.Field("name")}
		if v.Kind != "variable_declarator" || x.name == nil {
			continue
		}
		for _, c := range v.Named() {
			if c == x.name {
				continue
			}
			if x.first == nil {
				x.first = c
			}
			x.last = c
		}
		out = append(out, x)
	}
	return out
}

func (ix *index) property(file int, n *node, id int) {
	if n.Field("name") == nil {
		return
	}
	t := ix.types[id]
	m := &member{
		name: n.Field("name").Text(), file: file, typ: n.Field("type"), value: n.Field("value"),
		getter: none, listed: !hasModifier(n, "static"),
	}
	hasCode := false
	if m.value.Is("arrow_expression_clause") {
		m.value, hasCode = nil, true
	}
	for _, a := range n.Field("accessors").Named() {
		hasCode = hasCode || a.Field("name").Text() == "get" && a.Field("body") != nil
	}
	if hasCode {
		ix.getters[m.name] = true
		m.getter = len(ix.funcs)
		ix.funcs = append(ix.funcs, &function{
			id:    ix.unique("fn:" + ix.files[file].path + "::" + t.full + "." + m.name),
			label: ix.shownName(id) + "." + m.name, name: m.name, file: file, class: id, node: n,
			ret: n.Field("type"), role: getter, hasBody: true, isStatic: !m.listed,
		})
	}
	t.add(m)
}

// shownName tells a nested class apart by what it is nested in, as
// `Create.Handler`.
func (ix *index) shownName(id int) string {
	t := ix.types[id]
	if t.outer != none {
		return ix.types[t.outer].name + "." + t.name
	}
	return t.name
}

func (ix *index) addFunc(file int, n *node, id int, r role) {
	if n.Field("name") == nil {
		return
	}
	t := ix.types[id]
	body := n.Field("body")
	f := &function{
		name: n.Field("name").Text(), file: file, class: id, node: n,
		params: paramsIn(n.Field("parameters")), ret: n.Field("returns"), typeParams: typeParams(n),
		role: r, attrs: attributes(n), hasBody: body != nil,
		// `{ }` is nothing to call
		isEmpty:  body.Is("block") && len(body.Named()) == 0,
		isStatic: hasModifier(n, "static"),
		isPublic: t.shape == interfaceShape || hasModifier(n, "public"),
	}
	f.label = ix.shownName(id) + "." + f.name
	if r == ctor {
		f.label = "new " + ix.shownName(id)
	}
	// Overloads are told apart by their parameter types, so that adding one
	// does not look like a change to the others.
	var sig []string
	for _, p := range f.params {
		sig = append(sig, strings.Join(strings.Fields(p.typ.Text()), ""))
	}
	f.id = ix.unique("fn:" + ix.files[file].path + "::" + t.full + "." + f.name + "(" + strings.Join(sig, ",") + ")")
	if r == ctor {
		t.ctors = append(t.ctors, len(ix.funcs))
	} else {
		t.methods[f.name] = append(t.methods[f.name], len(ix.funcs))
	}
	ix.funcs = append(ix.funcs, f)
}

func paramsIn(list *node) []param {
	var out []param
	for _, p := range list.Named() {
		name, typ := p.Field("name"), p.Field("type")
		if p.Kind != "parameter" || name == nil {
			continue
		}
		x := param{name: name.Text(), typ: typ, attrs: attributes(p), isThis: hasModifier(p, "this")}
		for _, c := range p.Named() {
			if x.deflt == nil && c != name && c != typ && !c.Is("attribute_list", "modifier") {
				x.deflt = c
			}
		}
		out = append(out, x)
	}
	// The grammar puts `params T[] rest` directly in the list.
	if n, typ := list.Field("name"), list.Field("type"); n != nil && typ != nil {
		out = append(out, param{name: n.Text(), typ: typ, rest: true})
	}
	return out
}

// ---- names

// common holds framework types a repo type of the same name should not be
// mistaken for.
var common = strings.Fields(`
	Task ValueTask List Dictionary Controller ControllerBase DbContext DbSet HttpClient IMediator
	ISender ILogger IActionResult ActionResult Path File Type Uri Guid DateTime Exception Attribute
	Request Response Result`)

// resolve is the repo type a name refers to, seen from a file and a class, or
// none.
func (ix *index) resolve(file, class int, parts []string, arity int) int {
	return ix.resolveAt(file, class, parts, arity, 0)
}

func (ix *index) resolveAt(file, class int, parts []string, arity, depth int) int {
	if len(parts) == 0 {
		return none
	}
	if a := ix.aliases[file][parts[0]]; a != nil && depth < 3 {
		if p := append(nameParts(a), parts[1:]...); !slices.Equal(p, parts) {
			return ix.resolveAt(file, class, p, arity, depth+1)
		}
	}
	last := parts[len(parts)-1]
	candidates := ix.byName[last]
	dotted := strings.Join(parts, ".")
	here := ""
	if class != none {
		here = ix.types[class].namespace
	}
	// enclosing types, innermost first
	var around []string
	for c := class; c != none; c = ix.types[c].outer {
		around = append(around, ix.types[c].full)
	}
	dirs := strings.Split(ix.files[file].path, "/")
	best, bestScore := none, -1
	for _, id := range candidates {
		t := ix.types[id]
		// Where the first part of the name would have to live.
		home, ok := strings.CutSuffix(t.full, dotted)
		if !ok || home != "" && !strings.HasSuffix(home, ".") {
			continue
		}
		home = strings.TrimRight(home, ".")
		s := 0
		for i, d := range strings.Split(ix.files[t.file].path, "/") {
			if i >= len(dirs) || dirs[i] != d {
				break
			}
			s++
		}
		if len(t.typeParams) == arity {
			s += 2000
		}
		switch i := slices.Index(around, home); {
		case i >= 0:
			s += 1000 - i
		case home == "":
			s += 300
		case here == home, strings.HasPrefix(here, home+"."):
			s += 600 + len(home)
		case ix.usings[file][home]:
			s += 500
		case ix.globalUsings[home]:
			s += 400
		case len(parts) > 1:
			s += 200
		case t.outer != none:
			// nested in some unrelated class
			continue
		case len(candidates) > 1, slices.Contains(common, last):
			continue
		}
		if s > bestScore {
			best, bestScore = id, s
		}
	}
	return best
}
