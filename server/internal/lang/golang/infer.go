package golang

import (
	"maps"
	"slices"
	"strings"
	"unicode"
)

// Works out the type of an expression. Go declares most of them, so this is
// mainly a matter of following names.

type kind uint8

const (
	// tNamed: a value of a repo type, or a pointer to one.
	tNamed kind = iota
	// tType: a repo type itself, as in a conversion.
	tType
	// tFunc: repo functions a call may reach.
	tFunc
	tPkg
	// tExt: something from outside the repo.
	tExt
	tStr
	tList
	tTuple
)

// ty is a type. They never change once made; nil stands for unknown.
type ty struct {
	kind    kind
	certain bool
	// id of the type, or ids of the functions
	id  int
	ids []int
	// spec is the interface method the functions implement, and specFile where
	// it is. It has the declared result types.
	spec     *node
	specFile int
	pkg      pkgRef
	ext      *ext
	text     string
	parts    []*ty
}

func (t *ty) is(k kind) bool { return t != nil && t.kind == k }

func named(t int) *ty     { return &ty{kind: tNamed, id: t} }
func str(s string) *ty    { return &ty{kind: tStr, text: s} }
func list(of *ty) *ty     { return &ty{kind: tList, parts: []*ty{of}} }
func tuple(of []*ty) *ty  { return &ty{kind: tTuple, parts: of} }
func external(e *ext) *ty { return &ty{kind: tExt, ext: e} }

// ext is something from outside the repo: the package and how it was reached,
// e.g. `gorm.io/gorm` and `DB.Where().First`.
type ext struct {
	pkg, path string
	// table is the database table or collection this value is bound to.
	table string
	// model is the repo struct a gorm query is about, or none.
	model int
}

func newExt(pkg, path string) *ext { return &ext{pkg: pkg, path: path, model: none} }

// on returns the same thing reached through another path.
func (e *ext) on(path string) *ext {
	out := *e
	out.path = path
	return &out
}

func (e *ext) last() string { return e.path[strings.LastIndexByte(e.path, '.')+1:] }

// owner is what the last part is called on: `b()` in `a.b().c`.
func (e *ext) owner() string {
	i := strings.LastIndexByte(e.path, '.')
	if i < 0 {
		return ""
	}
	return e.on(e.path[:i]).last()
}

func (e *ext) isGorm() bool { return oneOf(e.pkg, "gorm.io/gorm", "github.com/jinzhu/gorm") }

func (e *ext) isMongo() bool { return strings.HasPrefix(e.pkg, "go.mongodb.org/mongo-driver") }

func (e *ext) isSQL() bool {
	return e.pkg == "database/sql" || strings.HasPrefix(e.pkg, "github.com/jmoiron/sqlx") ||
		strings.HasPrefix(e.pkg, "github.com/jackc/pgx") || strings.HasPrefix(e.pkg, "github.com/lib/pq")
}

// elem is what indexing or ranging over a value yields.
func (t *ty) elem() *ty {
	if t.is(tList) {
		return t.parts[0]
	}
	return nil
}

// first is the first of a call's results.
func (t *ty) first() *ty {
	if !t.is(tTuple) {
		return t
	}
	if len(t.parts) == 0 {
		return nil
	}
	return t.parts[0]
}

// env is what is in scope.
type env struct {
	file, fn int
	vars     map[string]*ty
}

func fileEnv(file int) *env { return &env{file: file, fn: none, vars: map[string]*ty{}} }

func (e *env) clone() *env { return &env{e.file, e.fn, maps.Clone(e.vars)} }

// origin is where a struct field or a parameter gets its value.
type origin struct {
	file, fn int
	node     *node
}

type member struct {
	of   int
	name string
}

// question is something being worked out.
type question struct {
	about byte
	of    int
	name  string
	node  *node
}

// choice is the struct types something can hold, when that is known.
type choice struct {
	types []int
	known bool
}

type infer struct {
	ix    *index
	envs  map[int]*env
	vars  map[member]*ty
	busy  map[question]bool
	depth int
	// stored is what is put into each struct field, anywhere in the repo.
	stored map[member][]origin
	// calls holds every call to each repo function.
	calls    map[int][]origin
	tables   map[int]string
	concrete map[*node]choice
}

func newInfer(ix *index) *infer {
	t := &infer{ix: ix, busy: map[question]bool{}, tables: map[int]string{}}
	t.forget()
	stored, calls := map[member][]origin{}, map[int][]origin{}
	for i, f := range ix.funcs {
		// a literal is part of the function it is written in
		if f.parent == none {
			t.survey(f.node.Field("body"), t.fnEnv(i), stored, calls)
		}
	}
	for i, f := range ix.files {
		for _, d := range f.root.Named() {
			if d.Kind == "var_declaration" {
				t.survey(d, fileEnv(i), stored, calls)
			}
		}
	}
	// Inference so far could not see these, so forget what it concluded.
	t.forget()
	t.stored, t.calls = stored, calls
	return t
}

func (t *infer) forget() {
	t.envs, t.vars, t.concrete = map[int]*env{}, map[member]*ty{}, map[*node]choice{}
}

func (t *infer) survey(n *node, e *env, stored map[member][]origin, calls map[int][]origin) {
	if n == nil {
		return
	}
	store := func(to int, field string, value *node) {
		k := member{to, field}
		stored[k] = append(stored[k], origin{e.file, e.fn, bare(value)})
	}
	switch n.Kind {
	case "composite_literal":
		v := t.infer(n, e)
		if !v.is(tNamed) {
			break
		}
		for i, x := range n.Field("body").Named() {
			if x.Kind == "keyed_element" {
				if k, value := x.Field("key"), x.Field("value"); k != nil && value != nil {
					store(v.id, k.Text(), value)
				}
			} else if fields := t.ix.types[v.id].fields; i < len(fields) {
				store(v.id, fields[i].name, x)
			}
		}
	case "assignment_statement":
		r := n.Field("right").Named()
		for i, l := range n.Field("left").Named() {
			o, f := l.Field("operand"), l.Field("field")
			if i >= len(r) || l.Kind != "selector_expression" || o == nil || f == nil {
				continue
			}
			if v := t.infer(o, e); v.is(tNamed) {
				store(v.id, f.Text(), r[i])
			}
		}
	case "call_expression":
		if v := t.infer(n.Field("function"), e); v.is(tFunc) {
			for _, id := range v.ids {
				calls[id] = append(calls[id], origin{e.file, e.fn, n})
			}
		}
	}
	for _, c := range n.Named() {
		t.survey(c, e, stored, calls)
	}
}

func args(call *node) []*node { return call.Field("arguments").Named() }

// arg is the i-th argument of a call, or nil.
func arg(of []*node, i int) *node {
	if i < len(of) {
		return of[i]
	}
	return nil
}

// bare looks through `&x`, `*x`, `(x)`.
func bare(n *node) *node {
	for n != nil {
		inner := (*node)(nil)
		switch n.Kind {
		case "unary_expression":
			inner = n.Field("operand")
		case "parenthesized_expression", "literal_element":
			inner = n.NamedChild(0)
		}
		if inner == nil {
			break
		}
		n = inner
	}
	return n
}

// enter starts answering a question. It returns false when that is already
// under way further up the stack, or the stack is getting silly. Otherwise,
// leave must follow.
func (t *infer) enter(q question) bool {
	if t.depth > 120 || t.busy[q] {
		return false
	}
	t.busy[q] = true
	t.depth++
	return true
}

func (t *infer) leave(q question) {
	t.depth--
	delete(t.busy, q)
}

// ---- types

// typ is the type a type expression stands for.
func (t *infer) typ(file int, n *node) *ty {
	var models []int
	return t.typeAndModels(file, n, &models)
}

// typeAndModels also collects the repo types in it.
func (t *infer) typeAndModels(file int, n *node, models *[]int) *ty {
	if n == nil {
		return nil
	}
	found := func(id int) *ty {
		if !slices.Contains(*models, id) {
			*models = append(*models, id)
		}
		return t.resolve(id, models)
	}
	switch n.Kind {
	case "type_identifier", "identifier":
		if id := t.ix.typeOf(file, n); id != none {
			return found(id)
		}
	case "qualified_type":
		if id := t.ix.typeOf(file, n); id != none {
			return found(id)
		}
		if p, ok := t.ix.imports[file][n.Field("package").Text()]; ok && p.id == none {
			return external(newExt(p.path, n.Field("name").Text()))
		}
	case "pointer_type", "parenthesized_type":
		return t.typeAndModels(file, n.NamedChild(0), models)
	case "slice_type", "array_type":
		return list(t.typeAndModels(file, n.Field("element"), models))
	case "channel_type":
		return list(t.typeAndModels(file, n.Field("value"), models))
	case "map_type":
		t.typeAndModels(file, n.Field("key"), models)
		return list(t.typeAndModels(file, n.Field("value"), models))
	case "generic_type":
		for _, a := range n.Field("type_arguments").Named() {
			if c := a.NamedChild(0); a.Kind == "type_elem" && c != nil {
				a = c
			}
			t.typeAndModels(file, a, models)
		}
		return t.typeAndModels(file, n.Field("type"), models)
	}
	return nil
}

// resolve sees through `type Users []User` and `type A = pkg.B`.
func (t *infer) resolve(id int, models *[]int) *ty {
	info := t.ix.types[id]
	seeThrough := info.node.Kind == "type_alias" || info.body.Is("slice_type", "array_type", "map_type")
	if info.shape == otherShape && seeThrough && len(info.methods) == 0 {
		q := question{about: 't', of: id}
		if t.enter(q) {
			defer t.leave(q)
			if r := t.typeAndModels(info.file, info.body, models); r != nil {
				return r
			}
		}
	}
	return named(id)
}

// results is what calling a function declared by n gives.
func (t *infer) results(file int, n *node) *ty {
	var r []*ty
	for _, x := range results(n) {
		r = append(r, t.typ(file, x))
	}
	switch len(r) {
	case 0:
		return nil
	case 1:
		return r[0]
	}
	return tuple(r)
}

// ---- environments

func (t *infer) paramEnv(fn int) *env {
	f := t.ix.funcs[fn]
	e := fileEnv(f.file)
	if f.parent != none {
		e = t.fnEnv(f.parent).clone()
		e.file = f.file
	}
	e.fn = fn
	if f.recv != none {
		e.vars[f.recvName] = named(f.recv)
	}
	t.bindParams(f.params, e)
	return e
}

func (t *infer) bindParams(params []binding, e *env) {
	for _, p := range params {
		v := t.typ(e.file, p.typ)
		if isVariadic(p.typ) {
			v = list(v)
		}
		e.vars[p.name] = v
	}
}

func isVariadic(typ *node) bool { return typ.Parent.Is("variadic_parameter_declaration") }

// fnEnv holds the variables of a whole function, literals inside it included.
// The caller must not change it.
func (t *infer) fnEnv(fn int) *env {
	if e, ok := t.envs[fn]; ok {
		return e
	}
	e := fileEnv(t.ix.funcs[fn].file)
	e.fn = fn
	if q := (question{about: 'e', of: fn}); t.enter(q) {
		e = t.paramEnv(fn)
		t.bindAll(t.ix.funcs[fn].node.Field("body"), e)
		t.leave(q)
	}
	t.envs[fn] = e
	return e
}

func (t *infer) bindAll(n *node, e *env) {
	if n == nil {
		return
	}
	if n.Kind == "func_literal" {
		inner := e.clone()
		t.bindParams(params(n), inner)
		t.bindAll(n.Field("body"), inner)
		// keep what it declares, without letting its parameters shadow ours
		for k, v := range inner.vars {
			if _, ours := e.vars[k]; !ours {
				e.vars[k] = v
			}
		}
		return
	}
	t.bind(n, e)
	for _, c := range n.Named() {
		t.bindAll(c, e)
	}
}

// bind adds the variables a node introduces, if any.
func (t *infer) bind(n *node, e *env) {
	switch n.Kind {
	case "short_var_declaration", "assignment_statement":
		l, r := n.Field("left").Named(), n.Field("right").Named()
		if n.Field("operator").Text() != "+=" {
			t.bindList(l, r, nil, e)
			return
		}
		if len(l) == 0 || len(r) == 0 {
			return
		}
		name := l[0].Text()
		if a := e.vars[name]; a.is(tStr) {
			if b := t.infer(r[0], e); b.is(tStr) {
				e.vars[name] = str(a.text + " " + b.text)
			}
		}
	case "var_spec", "const_spec":
		t.bindList(n.Fields("name"), n.Field("value").Named(), n.Field("type"), e)
	case "range_clause":
		// for i, v := range xs; a channel gives only v
		if l, r := n.Field("left").Named(), n.Field("right"); r != nil && len(l) > 1 {
			t.assign(l[1], t.infer(r, e).elem(), e)
		}
	case "type_switch_statement":
		a := n.Field("alias").NamedChild(0)
		if a == nil {
			return
		}
		for _, c := range n.Named() {
			if typ := c.Field("type"); c.Kind == "type_case" && typ != nil {
				t.assign(a, t.typ(e.file, typ), e)
				return
			}
		}
	}
}

func (t *infer) bindList(l, r []*node, typ *node, e *env) {
	if typ != nil {
		v := t.typ(e.file, typ)
		for _, x := range l {
			t.assign(x, v, e)
		}
		if v != nil {
			return
		}
	}
	if len(r) == 1 && len(l) > 1 {
		v := t.infer(r[0], e)
		if !v.is(tTuple) {
			t.assign(l[0], v, e)
			return
		}
		for i, x := range l[:min(len(l), len(v.parts))] {
			t.assign(x, v.parts[i], e)
		}
		return
	}
	for i, x := range l[:min(len(l), len(r))] {
		t.assign(x, t.infer(r[i], e).first(), e)
	}
}

func (t *infer) assign(l *node, v *ty, e *env) {
	if l.Kind != "identifier" || l.Text() == "_" {
		return
	}
	if _, had := e.vars[l.Text()]; v != nil || !had {
		e.vars[l.Text()] = v
	}
}

// ---- names

func (t *infer) pkgMember(id int, name string) *ty {
	p := t.ix.pkgs[id]
	if f, ok := p.funcs[name]; ok {
		return &ty{kind: tFunc, ids: []int{f}, certain: true}
	}
	if x, ok := p.types[name]; ok {
		return &ty{kind: tType, id: x}
	}
	v, ok := p.vars[name]
	if !ok {
		return nil
	}
	key := member{id, name}
	if out, ok := t.vars[key]; ok {
		return out
	}
	var out *ty
	if q := (question{about: 'v', of: id, name: name}); t.enter(q) {
		out = t.infer(v.value, fileEnv(v.file)).first()
		if x := t.typ(v.file, v.typ); x != nil && !out.is(tStr) {
			out = x
		}
		t.leave(q)
	}
	t.vars[key] = out
	return out
}

// method finds the functions calling a method on a repo type may reach.
func (t *infer) method(id int, name string) *ty {
	if m := t.ix.findMethod(id, name); m != none {
		return &ty{kind: tFunc, ids: []int{m}, certain: true}
	}
	owner, decl := t.ix.findSpec(id, name, 0)
	if decl == nil {
		return nil
	}
	// Dispatch on the interface itself, or the one embedded in a struct.
	through := owner
	if t.ix.types[id].shape == interfaceShape {
		through = id
	}
	var ids []int
	for _, i := range t.ix.types[through].impls {
		if m := t.ix.findMethod(i, name); m != none && !slices.Contains(ids, m) {
			ids = append(ids, m)
		}
	}
	// Something as common as Close() says nothing about which one is meant.
	if len(ids) > 8 {
		ids = nil
	}
	return &ty{kind: tFunc, ids: ids, certain: len(ids) == 1, spec: decl, specFile: t.ix.types[owner].file}
}

// member is the type of `obj.name`.
func (t *infer) member(obj *ty, name string) *ty {
	switch {
	case obj.is(tPkg) && obj.pkg.id != none:
		return t.pkgMember(obj.pkg.id, name)
	case obj.is(tPkg):
		return external(newExt(obj.pkg.path, name))
	case obj.is(tNamed):
		if file, n := t.ix.findField(obj.id, name, 0); n != nil {
			v := t.typ(file, n)
			// which collection a *mongo.Collection field holds
			if v.is(tExt) && v.ext.isMongo() {
				if bound := t.storedValue(obj.id, name); bound != nil {
					return bound
				}
			}
			return v
		}
		if m := t.method(obj.id, name); m != nil {
			return m
		}
		// promoted from an embedded library type, such as *gorm.DB
		info := t.ix.types[obj.id]
		for _, e := range info.embeds {
			if v := t.typ(info.file, e); v.is(tExt) {
				return external(v.ext.on(v.ext.path + "." + name))
			}
		}
	case obj.is(tExt) && len(obj.ext.path) < 200:
		return external(obj.ext.on(obj.ext.path + "." + name))
	}
	return nil
}

// narrow keeps only the methods of types that can really be in o.
func (t *infer) narrow(o *node, name string, e *env, f *ty) *ty {
	types, known := t.held(o, e, 0)
	if !known {
		return f
	}
	var kept []int
	for _, x := range types {
		m := t.ix.findMethod(x, name)
		if m == none {
			return f
		}
		if !slices.Contains(kept, m) {
			kept = append(kept, m)
		}
	}
	out := *f
	out.ids, out.certain = kept, len(kept) == 1
	return &out
}

// held lists the struct types an expression of interface type can hold, when
// every place that sets it is known.
func (t *infer) held(n *node, e *env, depth int) ([]int, bool) {
	n = bare(n)
	v := t.infer(n, e).first()
	if !v.is(tNamed) {
		return nil, false
	}
	if t.ix.types[v.id].shape != interfaceShape {
		return []int{v.id}, true
	}
	if depth > 6 {
		return nil, false
	}
	if c, ok := t.concrete[n]; ok {
		return c.types, c.known
	}
	var found choice
	if q := (question{about: 'c', node: n}); t.enter(q) {
		found.types, found.known = t.heldFrom(n, e, depth)
		t.leave(q)
	}
	t.concrete[n] = found
	return found.types, found.known
}

func (t *infer) heldFrom(n *node, e *env, depth int) ([]int, bool) {
	origins, known := t.origins(n, e)
	if !known {
		return nil, false
	}
	var out []int
	for _, o := range origins {
		if o.node.Kind == "nil" {
			continue
		}
		types, known := t.held(o.node, t.envOf(o), depth+1)
		if !known {
			return nil, false
		}
		for _, x := range types {
			if !slices.Contains(out, x) {
				out = append(out, x)
			}
		}
	}
	return out, len(out) > 0
}

func (t *infer) envOf(o origin) *env {
	if o.fn != none {
		return t.fnEnv(o.fn)
	}
	return fileEnv(o.file)
}

// origins lists the expressions a value comes from, one step back, if known.
func (t *infer) origins(n *node, e *env) ([]origin, bool) {
	var out []origin
	switch n.Kind {
	case "selector_expression":
		if v := t.infer(n.Field("operand"), e); v.is(tNamed) {
			out = t.stored[member{v.id, n.Field("field").Text()}]
		}
	case "identifier":
		if e.fn == none {
			return nil, false
		}
		f := t.ix.funcs[e.fn]
		if i := paramAt(f, n.Text()); i >= 0 {
			for _, c := range t.calls[e.fn] {
				x := arg(args(c.node), i)
				if x == nil {
					return nil, false
				}
				out = append(out, origin{c.file, c.fn, x})
			}
			break
		}
		for _, x := range assigned(f.node, n.Text()) {
			out = append(out, origin{e.file, e.fn, x})
		}
	case "call_expression":
		v := t.infer(n.Field("function"), e)
		if !v.is(tFunc) || !v.certain {
			return nil, false
		}
		for _, id := range v.ids {
			f := t.ix.funcs[id]
			if f.node.Field("body") == nil {
				return nil, false
			}
			for _, x := range returned(f.node.Field("body")) {
				out = append(out, origin{f.file, id, x})
			}
		}
	}
	return out, len(out) > 0
}

func paramAt(f *function, name string) int {
	return slices.IndexFunc(f.params, func(p binding) bool { return p.name == name })
}

// assigned lists every expression a local variable is set to.
func assigned(n *node, name string) []*node {
	var l, r, out []*node
	switch n.Kind {
	case "short_var_declaration", "assignment_statement":
		l, r = n.Field("left").Named(), n.Field("right").Named()
	case "var_spec":
		l, r = n.Fields("name"), n.Field("value").Named()
	}
	if i := slices.IndexFunc(l, func(x *node) bool { return x.Text() == name }); i >= 0 {
		// `a, err := f()` gives the call's first result to a
		if x := arg(r, i); x != nil {
			out = append(out, x)
		}
	}
	for _, c := range n.Named() {
		out = append(out, assigned(c, name)...)
	}
	return out
}

// returned lists the first result of every `return` in a function body,
// literals aside.
func returned(n *node) []*node {
	switch n.Kind {
	case "func_literal":
		return nil
	case "return_statement":
		c := n.NamedChild(0)
		if c.Is("expression_list") {
			c = c.NamedChild(0)
		}
		if c == nil {
			return nil
		}
		return []*node{c}
	}
	var out []*node
	for _, c := range n.Named() {
		out = append(out, returned(c)...)
	}
	return out
}

// storedValue is the library value bound to a table that a field holds, if any.
func (t *infer) storedValue(id int, name string) *ty {
	q := question{about: 's', of: id, name: name}
	if !t.enter(q) {
		return nil
	}
	defer t.leave(q)
	for _, o := range t.stored[member{id, name}] {
		if v := t.infer(o.node, t.envOf(o)); v.is(tExt) && v.ext.table != "" {
			return v
		}
	}
	return nil
}

// ---- expressions

// infer is the type of an expression.
func (t *infer) infer(n *node, e *env) *ty {
	if t.depth > 160 || n == nil {
		return nil
	}
	t.depth++
	v := t.inferInner(n, e)
	t.depth--
	return v
}

func (t *infer) inferInner(n *node, e *env) *ty {
	switch n.Kind {
	case "identifier":
		name := n.Text()
		if v, ok := e.vars[name]; ok {
			return v
		}
		if v := t.pkgMember(t.ix.filePkg[e.file], name); v != nil {
			return v
		}
		if p, ok := t.ix.imports[e.file][name]; ok {
			return &ty{kind: tPkg, pkg: p}
		}
	case "type_identifier":
		if id := t.ix.typeOf(e.file, n); id != none {
			return &ty{kind: tType, id: id}
		}
	case "selector_expression":
		o, f := n.Field("operand"), n.Field("field")
		if o == nil || f == nil {
			return nil
		}
		v := t.member(t.infer(o, e), f.Text())
		// Several types would do. See which ones the code puts there.
		if v.is(tFunc) && !v.certain && len(t.calls) > 0 {
			return t.narrow(o, f.Text(), e, v)
		}
		return v
	case "parenthesized_expression", "literal_element", "expression_list":
		return t.infer(n.NamedChild(0), e)
	case "unary_expression":
		v := t.infer(n.Field("operand"), e)
		if n.Field("operator").Text() == "<-" {
			return v.elem()
		}
		return v
	case "composite_literal", "type_conversion_expression", "type_assertion_expression":
		return t.typ(e.file, n.Field("type"))
	case "index_expression":
		v := t.infer(n.Field("operand"), e)
		switch {
		case v.is(tList):
			return v.parts[0]
		case v.is(tFunc), v.is(tType), v.is(tExt):
			// generic instantiation
			return v
		}
	case "slice_expression":
		return t.infer(n.Field("operand"), e)
	case "interpreted_string_literal", "raw_string_literal":
		return str(strings.ReplaceAll(unquote(n.Text()), `\n`, "\n"))
	case "binary_expression":
		l, r := n.Field("left"), n.Field("right")
		if n.Field("operator").Text() != "+" || l == nil || r == nil {
			return nil
		}
		a, b := t.infer(l, e), t.infer(r, e)
		switch {
		case a.is(tStr) && b.is(tStr):
			return str(a.text + b.text)
		case a.is(tStr):
			return str(a.text + placeholder(r))
		case b.is(tStr):
			return str(placeholder(l) + b.text)
		}
	case "call_expression":
		return t.inferCall(n, e)
	}
	return nil
}

func placeholder(n *node) string { return "{" + n.Snippet() + "}" }

func (t *infer) inferCall(n *node, e *env) *ty {
	f := n.Field("function")
	if f == nil {
		return nil
	}
	a := args(n)
	if _, local := e.vars[f.Text()]; f.Kind == "identifier" && !local {
		switch f.Text() {
		case "new", "make":
			return t.typ(e.file, arg(a, 0))
		case "append":
			return t.infer(arg(a, 0), e)
		}
	}
	v := t.infer(f, e)
	switch {
	case v.is(tFunc) && v.spec != nil:
		return t.results(v.specFile, v.spec)
	case v.is(tFunc) && len(v.ids) > 0:
		f := t.ix.funcs[v.ids[0]]
		return t.results(f.file, f.node)
	case v.is(tType):
		return t.resolve(v.id, new([]int))
	case v.is(tExt):
		return t.externalCall(v.ext, a, e)
	}
	return nil
}

// externalCall is what calling something from outside the repo returns.
func (t *infer) externalCall(x *ext, a []*node, e *env) *ty {
	switch {
	case x.pkg == "fmt" && oneOf(x.path, "Sprintf", "Sprint"):
		if v := t.infer(arg(a, 0), e); v.is(tStr) {
			return str(t.sprintf(v.text, a[1:], e))
		}
		return nil
	case x.pkg == "strings" && oneOf(x.path, "TrimSpace", "ReplaceAll", "Replace"):
		return t.infer(arg(a, 0), e)
	}
	out := x.on(x.path + "()")
	m := arg(a, 0)
	if x.isGorm() && m != nil {
		switch x.last() {
		case "Model":
			out.model = t.modelOf(t.infer(m, e))
			out.table = ""
		case "Table":
			out.table = ""
			if words := strings.Fields(t.string(m, e)); len(words) > 0 {
				out.table = words[0]
			}
		case "Create", "Save", "First", "Find", "Take", "Last", "Delete":
			if out.model == none && out.table == "" {
				out.model = t.modelOf(t.infer(m, e))
			}
		}
	}
	if x.isMongo() && x.last() == "Collection" {
		out.table = ""
		if m != nil {
			out.table = t.string(m, e)
		}
	}
	return external(out)
}

// sprintf fills in a format: %s becomes the argument, so URLs and SQL stay
// readable.
func (t *infer) sprintf(format string, a []*node, e *env) string {
	var out strings.Builder
	for {
		text, rest, found := strings.Cut(format, "%")
		out.WriteString(text)
		if !found {
			return out.String()
		}
		rest = strings.TrimLeft(rest, "+-# 0123456789.")
		verb := []rune(rest)
		switch {
		case len(verb) == 0 || verb[0] == '%':
			out.WriteByte('%')
		case len(a) == 0:
			out.WriteString("{}")
		default:
			out.WriteString(t.string(a[0], e))
			a = a[1:]
		}
		if len(verb) == 0 {
			return out.String()
		}
		format = string(verb[1:])
	}
}

// modelOf is the struct behind a gorm argument: `&user`, `[]User{}`, `users`.
func (t *infer) modelOf(v *ty) int {
	switch {
	case v.is(tNamed) && t.ix.types[v.id].shape == structShape:
		return v.id
	case v.is(tList):
		return t.modelOf(v.parts[0])
	case v.is(tTuple):
		return t.modelOf(v.first())
	}
	return none
}

// string is the text of a string expression, with anything dynamic left as
// `{expr}`.
func (t *infer) string(n *node, e *env) string {
	if n.Is("int_literal", "float_literal") {
		return n.Text()
	}
	if v := t.strings(n, e, 0); len(v) == 1 {
		return v[0]
	}
	return placeholder(n)
}

// strings lists every value a string expression is known to take. Follows
// struct fields to what is stored in them, and parameters to what callers pass.
func (t *infer) strings(n *node, e *env, depth int) []string {
	if v := t.infer(n, e); v.is(tStr) {
		return []string{v.text}
	}
	if depth > 4 {
		return nil
	}
	n = bare(n)
	var from []origin
	switch n.Kind {
	case "selector_expression":
		if v := t.infer(n.Field("operand"), e); v.is(tNamed) {
			from = t.stored[member{v.id, n.Field("field").Text()}]
		}
	case "identifier":
		if e.fn == none {
			break
		}
		if i := paramAt(t.ix.funcs[e.fn], n.Text()); i >= 0 {
			for _, c := range t.calls[e.fn] {
				if x := arg(args(c.node), i); x != nil {
					from = append(from, origin{c.file, c.fn, x})
				}
			}
		}
	}
	var out []string
	for _, o := range from {
		for _, s := range t.strings(o.node, t.envOf(o), depth+1) {
			if !slices.Contains(out, s) {
				out = append(out, s)
			}
		}
	}
	return out
}

// ---- gorm naming

// tableName is the table gorm keeps a struct in.
func (t *infer) tableName(id int) string {
	if s, ok := t.tables[id]; ok {
		return s
	}
	info := t.ix.types[id]
	name := plural(snake(info.name))
	if m, ok := info.methods["TableName"]; ok {
		ret := t.ix.funcs[m].node.Find("return_statement").NamedChild(0)
		if v := t.infer(ret, t.paramEnv(m)); v.is(tStr) {
			name = v.text
		}
	}
	t.tables[id] = name
	return name
}

// snake turns `UserAPIKey` into `user_api_key`.
func snake(s string) string {
	c := []rune(s)
	var out strings.Builder
	for i, ch := range c {
		if unicode.IsUpper(ch) && i > 0 && c[i-1] != '_' {
			afterLower := unicode.IsLower(c[i-1]) || unicode.IsDigit(c[i-1])
			beforeLower := i+1 < len(c) && unicode.IsLower(c[i+1])
			if afterLower || beforeLower {
				out.WriteByte('_')
			}
		}
		out.WriteRune(unicode.ToLower(ch))
	}
	return out.String()
}

func plural(s string) string {
	i := strings.LastIndexByte(s, '_') + 1
	head, last := s[:i], s[i:]
	switch last {
	case "person":
		return head + "people"
	case "child":
		return head + "children"
	case "man":
		return head + "men"
	case "woman":
		return head + "women"
	case "mouse":
		return head + "mice"
	case "information", "equipment", "money", "species", "series", "fish", "sheep", "news":
		return s
	}
	ends := func(with ...string) bool {
		return slices.ContainsFunc(with, func(w string) bool { return strings.HasSuffix(last, w) })
	}
	switch {
	case ends("y") && !ends("ay", "ey", "iy", "oy", "uy"):
		return s[:len(s)-1] + "ies"
	case ends("ss", "x", "ch", "sh", "us"):
		return s + "es"
	case ends("s"):
		return s
	}
	return s + "s"
}
