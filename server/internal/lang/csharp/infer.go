package csharp

import (
	"cmp"
	"maps"
	"slices"
	"strings"
)

// Works out the type of an expression, and which methods a call can reach.

// env is what is in scope. class and fn may be none.
type env struct {
	file, class, fn int
	vars            map[string]*ty
}

func newEnv(file, class int) *env {
	return &env{file: file, class: class, fn: none, vars: map[string]*ty{}}
}

func (e *env) clone() *env { return &env{e.file, e.class, e.fn, maps.Clone(e.vars)} }

type memberKey struct {
	class int
	name  string
}

// stored is an expression a function stores into a member.
type stored struct {
	fn   int
	node *node
}

// question is something being worked out.
type question struct {
	about byte
	of    int
	name  string
}

type infer struct {
	ix *index
	// baseTypes holds the direct bases of each type, resolved.
	baseTypes [][]*ty
	// subs holds the types that derive from or implement each type, at any
	// distance.
	subs [][]int
	// registered, for dependency injection: the classes registered for an
	// interface.
	registered map[int][]int
	// handlers holds the MediatR-style handlers of each message type.
	handlers map[int][]int
	// closed holds generic repo types as used with real type arguments.
	closed map[int][][]*ty
	// stored holds what constructors and methods store into members.
	stored   map[memberKey][]stored
	depth    int
	busy     map[question]bool
	envs     map[int]*env
	resolved map[nameKey]int
	// bases caches allBases, once every type is linked to its bases.
	bases  map[int][]usage
	linked bool
}

func newInfer(ix *index) *infer {
	t := &infer{
		ix:         ix,
		baseTypes:  make([][]*ty, len(ix.types)),
		subs:       make([][]int, len(ix.types)),
		registered: map[int][]int{},
		handlers:   map[int][]int{},
		closed:     map[int][][]*ty{},
		busy:       map[question]bool{},
		envs:       map[int]*env{},
		resolved:   map[nameKey]int{},
		bases:      map[int][]usage{},
	}
	for i, info := range ix.types {
		var of []*ty
		for _, b := range info.bases {
			of = append(of, t.typ(b.file, i, b.node))
		}
		t.baseTypes[i] = of
	}
	t.linked = true
	for i := range ix.types {
		for _, b := range t.allBases(i, nil) {
			if b.id != i {
				t.subs[b.id] = append(t.subs[b.id], i)
			}
		}
	}
	t.survey()
	t.envs = map[int]*env{}
	return t
}

func arguments(call *node) []*node {
	list := call.Field("arguments")
	if list == nil {
		list = call.Child("argument_list")
	}
	var out []*node
	for _, a := range list.Named() {
		if a.Kind == "argument" {
			out = append(out, a)
		}
	}
	return out
}

// valueOf is the expression in an argument, past any `name:`.
func valueOf(arg *node) *node {
	name := arg.Field("name")
	for _, c := range slices.Backward(arg.Named()) {
		if c != name {
			return c
		}
	}
	return nil
}

// firstValue is the expression in a call's first argument.
func firstValue(call *node) *node {
	if a := arguments(call); len(a) > 0 {
		return valueOf(a[0])
	}
	return nil
}

// enter starts answering a question. It returns false when that is already
// under way further up the stack, or the stack is getting silly. Otherwise,
// leave must follow.
func (t *infer) enter(q question) bool {
	if t.depth > 100 || t.busy[q] {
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

// ---- environments

// this is the type of `this` in a class.
func (t *infer) this(class int) *ty {
	var args []*ty
	for _, p := range t.ix.types[class].typeParams {
		args = append(args, typeParam(p))
	}
	return named(class, args)
}

func (t *infer) paramEnv(fn int) *env {
	f := t.ix.funcs[fn]
	e := newEnv(f.file, f.class)
	e.fn = fn
	for _, p := range f.params {
		e.vars[p.name] = t.typ(f.file, f.class, p.typ)
	}
	return e
}

// bind adds the variables a node introduces, if any.
func (t *infer) bind(n *node, e *env) {
	typ := func(x *node) *ty { return t.typ(e.file, e.class, x) }
	switch n.Kind {
	case "variable_declaration":
		declared := typ(n.Field("type"))
		for _, d := range declarators(n) {
			v := declared
			if d.last != nil {
				value := t.infer(d.last, e)
				// `string sql = "SELECT"`, or an interface holding a known class
				if declared == nil || value.is(tStr) || value.is(tNamed) && d.last.Kind == "object_creation_expression" {
					v = value
				}
			}
			e.vars[d.name.Text()] = v
		}
	case "foreach_statement":
		if l, r := n.Field("left"), n.Field("right"); l.Is("identifier") && r != nil {
			v := typ(n.Field("type"))
			if v == nil {
				v = t.infer(r, e).elem()
			}
			e.vars[l.Text()] = v
		}
	case "declaration_pattern", "declaration_expression", "catch_declaration":
		if typed, x := n.Field("type"), n.Field("name"); typed != nil && x != nil {
			e.vars[x.Text()] = typ(typed)
		}
	case "from_clause":
		x := n.Field("name")
		if x == nil {
			return
		}
		var v *ty
		for _, c := range slices.Backward(n.Named()) {
			if c != x {
				v = t.infer(c, e).elem()
				break
			}
		}
		e.vars[x.Text()] = v
	case "assignment_expression":
		// sql += "..."; also a later `x = new Foo()`
		l, r := n.Field("left"), n.Field("right")
		if !l.Is("identifier") || r == nil {
			return
		}
		old, known := e.vars[l.Text()]
		if !known {
			return
		}
		v := t.infer(r, e)
		if old.is(tStr) && v.is(tStr) {
			if n.Field("operator").Text() == "+=" {
				v = str(old.name + " " + v.name)
			}
			e.vars[l.Text()] = v
		} else if old == nil && v != nil {
			e.vars[l.Text()] = v
		}
	}
}

// fnEnv holds the local variables of a whole function. The caller must not
// change it.
func (t *infer) fnEnv(fn int) *env {
	if e, ok := t.envs[fn]; ok {
		return e
	}
	e := t.paramEnv(fn)
	if q := (question{'e', fn, ""}); t.enter(q) {
		t.bindAll(t.ix.funcs[fn].node, e)
		t.leave(q)
	}
	t.envs[fn] = e
	return e
}

func (t *infer) bindAll(n *node, e *env) {
	t.bind(n, e)
	for _, c := range n.Named() {
		t.bindAll(c, e)
	}
}

// lambdaParams adds a lambda's parameters, given what it is passed to.
func (t *infer) lambdaParams(lambda *node, given []*ty, e *env) {
	p := lambda.Field("parameters")
	if p == nil {
		return
	}
	list := []param{{name: p.Text()}}
	if p.Kind == "parameter_list" {
		list = paramsIn(p)
	}
	for i, p := range list {
		var v *ty
		if p.typ != nil {
			v = t.typ(e.file, e.class, p.typ)
		} else if i < len(given) {
			v = given[i]
		}
		e.vars[p.name] = v
	}
}

// lambdaGiven lists what the lambda in position i of a call receives.
func (t *infer) lambdaGiven(call *node, i int, e *env) []*ty {
	f := t.infer(call.Field("function"), e)
	switch {
	case f.is(tExtMethod) && f.on.isCollection():
		return []*ty{f.on.elem()}
	case f.is(tExtMethod):
		// UseX<Options>(o => ...), Entity<Person>(b => ...)
		args := slices.Concat(f.targs, f.on.args)
		return args[:min(len(args), 1)]
	case f.is(tFunc):
		id := t.pick(f, call, e)
		if id == none {
			return nil
		}
		g := t.ix.funcs[id]
		if i += skip(f); i >= len(g.params) || g.params[i].typ == nil {
			return nil
		}
		s := t.callSubst(f, id, call, e)
		// Func<A, B>, Action<A>, Expression<Func<A, B>>
		typ := g.params[i].typ
		if inner := typeArgs(typ); simpleName(typ) == "Expression" && len(inner) > 0 {
			typ = inner[0]
		}
		var out []*ty
		for _, a := range typeArgs(typ) {
			out = append(out, t.typeWith(g.file, g.class, a, s, nil))
		}
		return out
	}
	return nil
}

// skip is how many parameters come before the first argument.
func skip(f *ty) int {
	if f.extension {
		return 1
	}
	return 0
}

// ---- members

// paramNames holds the names of a method's parameter types.
func (t *infer) paramNames(fn int) []string {
	var out []string
	for _, p := range t.ix.funcs[fn].params {
		out = append(out, simpleName(p.typ))
	}
	return out
}

// methods lists every overload a type has, its own first, without the
// inherited ones it overrides.
func (t *infer) methods(id int, name string) []int {
	var out []int
	for _, interfaces := range []bool{false, true} {
		for _, b := range t.allBases(id, nil) {
			info := t.ix.types[b.id]
			if (info.shape == interfaceShape) != interfaces {
				continue
			}
			for _, m := range info.methods[name] {
				if !slices.ContainsFunc(out, func(o int) bool { return slices.Equal(t.paramNames(o), t.paramNames(m)) }) {
					out = append(out, m)
				}
			}
		}
		// a class's own methods implement its interfaces' ones
		if len(out) > 0 {
			break
		}
	}
	return out
}

// found is a member, the type it is declared in, and what type parameters
// stand for there.
type found struct {
	*member
	class int
	subst subst
}

func (t *infer) findMember(id int, args []*ty, name string) (found, bool) {
	for _, b := range t.allBases(id, args) {
		if m := t.ix.types[b.id].byMember[name]; m != nil {
			return found{m, b.id, t.substOf(b.id, b.args)}, true
		}
	}
	return found{}, false
}

func (t *infer) memberType(m found) *ty {
	v := t.typeWith(m.file, m.class, m.typ, m.subst, nil)
	if oneOf(m.typ.Text(), "string", "string?") && m.value != nil {
		if q := (question{'m', m.class, m.name}); t.enter(q) {
			text := t.infer(m.value, newEnv(m.file, m.class))
			t.leave(q)
			if text.is(tStr) {
				return text
			}
		}
	}
	// Which collection an IMongoCollection member holds is in the constructor.
	if q := (question{'s', m.class, m.name}); v.is(tExt) && v.name == "IMongoCollection" && t.enter(q) {
		defer t.leave(q)
		for _, s := range t.stored[memberKey{m.class, m.name}] {
			if x := t.infer(s.node, t.fnEnv(s.fn)); x.is(tExt) && x.table != "" {
				bound := *v
				bound.table = x.table
				return &bound
			}
		}
	}
	return v
}

// member is the type of `on.name`.
func (t *infer) member(on *ty, name string, targs []*ty) *ty {
	if on == nil {
		return t.extensionMethod(on, name, targs)
	}
	switch on.kind {
	case tNamed:
		if m, ok := t.findMember(on.id, on.args, name); ok && len(targs) == 0 {
			return t.memberType(m)
		}
		if ids := t.methods(on.id, name); len(ids) > 0 {
			return &ty{kind: tFunc, ids: ids, on: on, targs: targs}
		}
		if f := t.extensionMethod(on, name, targs); f != nil {
			return f
		}
		// inherited from a framework class
		if b := t.extBases(on.id, on.args); len(b) > 0 {
			return extMethod(b[0], name, targs)
		}
		return nil
	case tClass:
		info := t.ix.types[on.id]
		if info.shape == enumShape {
			return named(on.id, nil)
		}
		if ids := t.methods(on.id, name); len(ids) > 0 {
			return &ty{kind: tFunc, ids: ids, on: on, targs: targs, exact: true}
		}
		if m, ok := t.findMember(on.id, on.args, name); ok {
			return t.memberType(m)
		}
		for _, id := range t.ix.byName[name] {
			if t.ix.types[id].full == info.full+"."+name {
				return classTy(id, targs)
			}
		}
		return nil
	case tExt:
		if f := t.extensionMethod(on, name, targs); f != nil {
			return f
		}
		// `task.Result`, `response.Value`
		if oneOf(name, "Result", "Value") && len(on.args) == 1 {
			return on.args[0]
		}
		return extMethod(on, name, targs)
	case tExtMethod:
		// a property after all: Database in db.Database.ExecuteSqlRaw
		return extMethod(ext(on.on.name+"."+on.name), name, targs)
	case tStr:
		if name == "Format" {
			return nil
		}
	}
	return t.extensionMethod(on, name, targs)
}

// extensionMethod finds the repo's extension methods that fit a value.
func (t *infer) extensionMethod(on *ty, name string, targs []*ty) *ty {
	var ids []int
	for _, id := range t.ix.extensions[name] {
		f := t.ix.funcs[id]
		if f.params[0].typ == nil {
			continue
		}
		if t.extends(t.typ(f.file, f.class, f.params[0].typ), on) {
			ids = append(ids, id)
		}
	}
	if len(ids) == 0 {
		return nil
	}
	return &ty{kind: tFunc, ids: ids, on: on, targs: targs, exact: true, extension: true}
}

// extends: can an extension method for one type be called on another?
func (t *infer) extends(this, on *ty) bool {
	switch {
	case this.is(tParam):
		return true
	case this.is(tNamed) && on.is(tNamed):
		return t.derivesFrom(on.id, this.id)
	case this.is(tExt) && on.is(tExt):
		if this.name != on.name && !(this.isCollection() && on.isCollection()) {
			return false
		}
		for i := range min(len(this.args), len(on.args)) {
			a, b := this.args[i], on.args[i]
			if a.is(tNamed) && b.is(tNamed) && !t.derivesFrom(b.id, a.id) {
				return false
			}
		}
		return true
	case this.is(tExt) && on.is(tNamed):
		return slices.ContainsFunc(t.extBases(on.id, on.args), func(b *ty) bool { return b.name == this.name })
	}
	return false
}

// ---- expressions

// infer is the type of an expression.
func (t *infer) infer(n *node, e *env) *ty {
	if t.depth > 140 || n == nil {
		return nil
	}
	t.depth++
	v := t.inferInner(n, e)
	t.depth--
	return v
}

func (t *infer) typesIn(n *node, e *env) []*ty {
	var out []*ty
	for _, a := range typeArgs(n) {
		out = append(out, t.typ(e.file, e.class, a))
	}
	return out
}

func (t *infer) inferInner(n *node, e *env) *ty {
	typ := func(field string) *ty { return t.typ(e.file, e.class, n.Field(field)) }
	sub := func(field string) *ty { return t.infer(n.Field(field), e) }
	switch n.Kind {
	case "this":
		if e.class != none {
			return t.this(e.class)
		}
	case "identifier", "generic_name":
		return t.name(n, simpleName(n), t.typesIn(n, e), e)
	case "qualified_name":
		v := t.typ(e.file, e.class, n)
		if v.is(tNamed) {
			return classTy(v.id, v.args)
		}
		return v
	case "member_access_expression":
		x, name := n.Field("expression"), n.Field("name")
		if x == nil || name == nil {
			return nil
		}
		targs := t.typesIn(name, e)
		if x.Kind == "base" {
			return t.baseMember(simpleName(name), targs, e)
		}
		on := t.infer(x, e)
		// Namespace.Type, written out in full
		if on.is(tExt, tExtMethod) {
			if parts := dotted(n); parts != nil {
				if _, local := e.vars[parts[0]]; !local {
					if id := t.findType(e.file, e.class, parts, len(targs)); id != none {
						return classTy(id, targs)
					}
				}
			}
		}
		return t.member(on, simpleName(name), targs)
	case "conditional_access_expression":
		on := sub("condition")
		if c := n.Named(); len(c) > 0 {
			return t.binding(c[len(c)-1], on, e)
		}
	case "invocation_expression":
		return t.result(sub("function"), n, e)
	case "object_creation_expression", "cast_expression", "array_creation_expression":
		return typ("type")
	case "as_expression":
		return typ("right")
	case "await_expression", "parenthesized_expression", "postfix_unary_expression", "checked_expression", "argument":
		return t.infer(n.NamedChild(0), e)
	case "conditional_expression":
		if v := sub("consequence"); v != nil {
			return v
		}
		return sub("alternative")
	case "switch_expression":
		for _, a := range n.Named() {
			if a.Kind != "switch_expression_arm" {
				continue
			}
			if c := a.Named(); len(c) > 0 {
				if v := t.infer(c[len(c)-1], e); v != nil {
					return v
				}
			}
		}
	case "assignment_expression":
		return sub("right")
	case "element_access_expression":
		return sub("expression").elem()
	case "implicit_array_creation_expression", "collection_expression":
		first := n.FindFunc(func(x *node) bool {
			return x != n && !x.Is("initializer_expression", "collection_element")
		})
		return ext("Array", t.infer(first, e))
	case "query_expression":
		inner := e.clone()
		for _, c := range n.Named() {
			t.bind(c, inner)
		}
		return ext("IQueryable", t.infer(n.Child("select_clause").NamedChild(0), inner))
	case "binary_expression":
		switch n.Field("operator").Text() {
		case "??":
			if v := sub("left"); v != nil {
				return v
			}
			return sub("right")
		case "+":
			l, r := sub("left"), sub("right")
			switch {
			case l.is(tStr) && r.is(tStr):
				return str(l.name + r.name)
			case l.is(tStr):
				return str(l.name + hole(n.Field("right")))
			case r.is(tStr):
				return str(hole(n.Field("left")) + r.name)
			}
		}
	case "string_literal", "verbatim_string_literal", "raw_string_literal", "interpolated_string_expression":
		return str(t.literal(n, e))
	}
	return nil
}

func hole(n *node) string {
	if n == nil {
		return "{}"
	}
	return "{" + n.Snippet() + "}"
}

func (t *infer) literal(n *node, e *env) string {
	switch n.Kind {
	case "verbatim_string_literal":
		return strings.Trim(strings.TrimLeft(n.Text(), "@"), `"`)
	case "raw_string_literal":
		return n.Child("raw_string_content").Text()
	}
	var out strings.Builder
	for _, c := range n.Named() {
		switch c.Kind {
		case "interpolation":
			for _, x := range c.Named() {
				if x.Kind != "interpolation_brace" {
					out.WriteString(t.string(x, e))
					break
				}
			}
		case "interpolation_start", "interpolation_quote":
		default:
			out.WriteString(c.Text())
		}
	}
	return out.String()
}

// string is the text of a string expression, with anything dynamic left as
// `{expr}`.
func (t *infer) string(n *node, e *env) string {
	if n.Is("integer_literal") {
		return n.Text()
	}
	if v := t.infer(n, e); v.is(tStr) {
		return v.name
	}
	call := n.Is("invocation_expression")
	// nameof(X.Y)
	if call && n.Field("function").Text() == "nameof" {
		text := ""
		if a := arguments(n); len(a) > 0 {
			text = a[0].Text()
		}
		return text[strings.LastIndexByte(text, '.')+1:]
	}
	// config["Service:Url"], config.GetValue<string>("Service:Url")
	if n.Is("element_access_expression") || call && strings.Contains(n.Text(), "Get") {
		if k := n.Find("string_literal_content"); k != nil {
			return "{" + k.Text() + "}"
		}
	}
	return hole(n)
}

func (t *infer) name(n *node, name string, targs []*ty, e *env) *ty {
	if v, ok := e.vars[name]; ok {
		return v
	}
	// a member of this class, or of one it is nested in
	for c := e.class; c != none; c = t.ix.types[c].outer {
		if _, ok := t.findMember(c, nil, name); ok || len(t.methods(c, name)) > 0 {
			return t.member(t.this(c), name, targs)
		}
	}
	if id := t.findType(e.file, e.class, []string{name}, len(targs)); id != none {
		return classTy(id, targs)
	}
	// an inherited framework member, or a framework type
	if e.class != none && n.Parent.Is("invocation_expression") {
		if b := t.extBases(e.class, nil); len(b) > 0 {
			return extMethod(b[0], name, targs)
		}
	}
	return ext(name, targs...)
}

// baseMember is the type of `base.name`.
func (t *infer) baseMember(name string, targs []*ty, e *env) *ty {
	if e.class == none {
		return nil
	}
	for _, b := range t.baseTypes[e.class] {
		if !b.is(tNamed) || t.ix.types[b.id].shape == interfaceShape {
			continue
		}
		if f := t.member(b, name, targs); f.is(tFunc) {
			exact := *f
			exact.exact = true
			return &exact
		}
		if m, ok := t.findMember(b.id, b.args, name); ok {
			return t.memberType(m)
		}
	}
	if b := t.extBases(e.class, nil); len(b) > 0 {
		return extMethod(b[0], name, targs)
	}
	return nil
}

// binding is the type of the part of `a?.b.c()` after the question mark.
func (t *infer) binding(n *node, on *ty, e *env) *ty {
	switch n.Kind {
	case "member_binding_expression":
		if x := n.Field("name"); x != nil {
			return t.member(on, simpleName(x), t.typesIn(x, e))
		}
	case "member_access_expression":
		if inner, x := n.Field("expression"), n.Field("name"); inner != nil && x != nil {
			return t.member(t.binding(inner, on, e), simpleName(x), t.typesIn(x, e))
		}
	case "invocation_expression":
		if f := n.Field("function"); f != nil {
			return t.result(t.binding(f, on, e), n, e)
		}
	}
	return nil
}

// dotted is `A.B.C` as parts, if it is nothing but names.
func dotted(n *node) []string {
	switch {
	case n.Is("identifier", "generic_name"):
		return []string{simpleName(n)}
	case n.Is("member_access_expression"):
		if parts := dotted(n.Field("expression")); parts != nil && n.Field("name") != nil {
			return append(parts, simpleName(n.Field("name")))
		}
	}
	return nil
}

// ---- calls

// result is what a call gives back, where f is what is called.
func (t *infer) result(f *ty, n *node, e *env) *ty {
	switch {
	case f.is(tFunc):
		id := t.pick(f, n, e)
		if id == none || t.ix.funcs[id].ret == nil {
			return nil
		}
		g := t.ix.funcs[id]
		s := t.callSubst(f, id, n, e)
		return t.typeWith(g.file, g.class, g.ret, s, nil).apply(s)
	case f.is(tExtMethod):
		return t.externalResult(f.on, f.name, f.targs, n, e)
	}
	return nil
}

// callSubst is what type parameters stand for inside the chosen method.
func (t *infer) callSubst(f *ty, id int, call *node, e *env) subst {
	g := t.ix.funcs[id]
	var s subst
	if f.on.is(tNamed, tClass) {
		for _, b := range t.allBases(f.on.id, f.on.args) {
			if b.id == g.class {
				s = t.substOf(b.id, b.args)
				break
			}
		}
	}
	if len(f.targs) > 0 {
		s = s.clone()
		for i, p := range g.typeParams {
			if i < len(f.targs) {
				s[p] = f.targs[i]
			}
		}
	} else if len(g.typeParams) > 0 {
		// infer from arguments of exactly that type
		s = s.clone()
		params := g.params
		if f.extension {
			t.unify(g, params[0].typ, f.on, s)
			params = params[1:]
		}
		args := arguments(call)
		for i := range min(len(params), len(args)) {
			if v := valueOf(args[i]); v != nil && v.Kind != "lambda_expression" && params[i].typ != nil {
				t.unify(g, params[i].typ, t.infer(v, e), s)
			}
		}
	}
	return s
}

// unify works out type parameters from what is given for a parameter.
func (t *infer) unify(f *function, typ *node, given *ty, s subst) {
	if typ == nil {
		return
	}
	if text := typ.Text(); slices.Contains(f.typeParams, text) {
		if _, known := s[text]; given != nil && !known {
			s[text] = given
		}
		return
	}
	want := typeArgs(typ)
	if len(want) == 0 {
		return
	}
	var have []*ty
	switch {
	case given.is(tExt):
		have = given.args
	case given.is(tNamed):
		name := simpleName(typ)
		bases := t.allBases(given.id, given.args)
		i := slices.IndexFunc(bases, func(b usage) bool { return t.ix.types[b.id].name == name })
		if i >= 0 {
			have = bases[i].args
			break
		}
		for _, b := range t.extBases(given.id, given.args) {
			if b.name == name {
				have = b.args
				break
			}
		}
	}
	for i := range min(len(want), len(have)) {
		t.unify(f, want[i], have[i], s)
	}
}

// given is an argument: its name if it has one, its value and its type.
type given struct {
	name   string
	lambda bool
	ty     *ty
}

// pick says which overload a call means, or none.
func (t *infer) pick(f *ty, call *node, e *env) int {
	switch len(f.ids) {
	case 0:
		return none
	case 1:
		return f.ids[0]
	}
	var args []given
	for _, a := range arguments(call) {
		v := valueOf(a)
		g := given{name: a.Field("name").Text(), lambda: v.Is("lambda_expression")}
		if !g.lambda {
			g.ty = t.infer(v, e)
		}
		args = append(args, g)
	}
	best, bestScore := none, 0
	for _, id := range f.ids {
		s := t.score(id, skip(f), args)
		if best == none || cmp.Or(cmp.Compare(s, bestScore), cmp.Compare(best, id)) > 0 {
			best, bestScore = id, s
		}
	}
	return best
}

// score says how well arguments fit an overload.
func (t *infer) score(id, skip int, args []given) int {
	f := t.ix.funcs[id]
	params := f.params[min(skip, len(f.params)):]
	required := 0
	for _, p := range params {
		if p.deflt == nil && !p.rest {
			required++
		}
	}
	rest := len(params) > 0 && params[len(params)-1].rest
	s := -max(len(params)-len(args), len(args)-len(params))
	if len(args) < required || len(args) > len(params) && !rest {
		s -= 100
	}
	for i, a := range args {
		if a.name != "" {
			i = slices.IndexFunc(params, func(p param) bool { return p.name == a.name })
		}
		if i < 0 || i >= len(params) || params[i].typ == nil {
			continue
		}
		typ := params[i].typ
		text := typ.Text()
		isFn := slices.ContainsFunc([]string{"Func<", "Action", "Expression<", "Predicate<"},
			func(k string) bool { return strings.HasPrefix(text, k) })
		if a.lambda != isFn {
			s -= 10
		}
		want := t.typ(f.file, f.class, typ)
		switch {
		case a.ty.is(tNamed) && want.is(tNamed):
			switch {
			case a.ty.id == want.id:
				s += 4
			case t.derivesFrom(a.ty.id, want.id):
				s += 2
			default:
				s -= 8
			}
		case a.ty.is(tNamed) && want.is(tExt) && !strings.HasPrefix(text, "object"):
			s -= 2
		case a.ty.is(tExt) && want.is(tExt) && a.ty.name == want.name:
			s += 3
		case a.ty.is(tStr) && strings.HasPrefix(text, "string"):
			s += 3
		case a.ty.is(tStr):
			s -= 4
		}
	}
	return s
}

// targets lists the repo methods a call may run, and whether that is certain.
func (t *infer) targets(f *ty, call *node, e *env) ([]int, bool) {
	id := t.pick(f, call, e)
	if id == none {
		return nil, false
	}
	if f.exact || t.ix.funcs[id].isStatic || !f.on.is(tNamed) {
		return []int{id}, true
	}
	return t.dispatch(f.on, id)
}

// dispatch lists what calling a method on a value may run.
func (t *infer) dispatch(on *ty, id int) ([]int, bool) {
	f := t.ix.funcs[id]
	isInterface := t.ix.types[on.id].shape == interfaceShape
	var types []int
	for _, s := range t.subs[on.id] {
		if t.ix.types[s].shape == classShape {
			types = append(types, s)
		}
	}
	if isInterface {
		// What dependency injection hands out, if the code says.
		var known []int
		for _, r := range t.registered[on.id] {
			if slices.Contains(types, r) {
				known = append(known, r)
			}
		}
		if len(known) > 0 {
			types = known
		}
		// IRepo<Order> is not served by a class that is an IRepo<Customer>
		types = slices.DeleteFunc(types, func(s int) bool {
			return !slices.ContainsFunc(t.allBases(s, nil), func(b usage) bool {
				if b.id != on.id {
					return false
				}
				for i := range min(len(b.args), len(on.args)) {
					if x, y := b.args[i], on.args[i]; x.is(tNamed) && y.is(tNamed) && x.id != y.id {
						return false
					}
				}
				return true
			})
		})
	}
	var out []int
	if !isInterface && f.hasBody {
		out = append(out, id)
	}
	for _, s := range types {
		if m := t.implementation(s, id); m != none && !slices.Contains(out, m) {
			out = append(out, m)
		}
	}
	// an interface's own default implementation
	if len(out) == 0 && f.hasBody {
		out = append(out, id)
	}
	if len(out) > 8 {
		out = nil
	}
	return out, len(out) == 1
}

// implementation is the method a class has for another one's, or none.
func (t *infer) implementation(class, id int) int {
	f := t.ix.funcs[id]
	for _, b := range t.allBases(class, nil) {
		info := t.ix.types[b.id]
		if info.shape == interfaceShape {
			continue
		}
		all := info.methods[f.name]
		if g := t.getter(b.id, f.name); g != none {
			all = append(slices.Clone(all), g)
		}
		first := none
		for _, m := range all {
			g := t.ix.funcs[m]
			if len(g.params) != len(f.params) || g.role != f.role || !g.hasBody {
				continue
			}
			// several overloads of that length: match the parameter types
			if slices.Equal(t.paramNames(m), t.paramNames(id)) {
				return m
			}
			if first == none {
				first = m
			}
		}
		if first != none {
			return first
		}
	}
	return none
}

// getter is the function behind a property, or none.
func (t *infer) getter(class int, name string) int {
	if m := t.ix.types[class].byMember[name]; m != nil {
		return m.getter
	}
	return none
}

var (
	// chained methods of a collection give back one like it.
	chained = strings.Fields(`
		Where OrderBy OrderByDescending ThenBy ThenByDescending Include ThenInclude AsNoTracking
		AsTracking Take Skip Distinct ToList ToArray ToHashSet AsEnumerable AsQueryable Concat Union
		Reverse AsSplitQuery IgnoreQueryFilters Sort Limit Find AsReadOnly Append Prepend Except
		Intersect DistinctBy TagWith FromSql FromSqlRaw FromSqlInterpolated AsAsyncEnumerable`)
	// picking methods give back one of its items.
	picking = []string{"First", "Single", "Last", "ElementAt"}
)

// externalResult is what calling a method of something from outside the repo
// gives back.
func (t *infer) externalResult(on *ty, name string, targs []*ty, n *node, e *env) *ty {
	base := strings.TrimSuffix(name, "Async")
	arg := firstValue(n)
	switch {
	case name == "ConfigureAwait", name == "AsTask":
		return on
	case base == "GetCollection":
		out := ext("IMongoCollection", targs...)
		// a name read from configuration says less than the type does
		if arg != nil {
			if s := t.string(arg, e); !strings.HasPrefix(s, "{") {
				out.table = s
			}
		}
		return out
	case base == "GetDatabase":
		return ext("IMongoDatabase")
	case base == "CreateClient" && on.name == "IHttpClientFactory":
		return ext("HttpClient")
	case base == "Set" && len(targs) == 1:
		return ext("DbSet", targs...)
	case strings.HasPrefix(base, "Query") && len(targs) == 1:
		if strings.Contains(base, "First") || strings.Contains(base, "Single") {
			return targs[0]
		}
		return ext("IEnumerable", targs...)
	case on.isCollection():
		picks := slices.ContainsFunc(picking, func(p string) bool { return strings.HasPrefix(base, p) })
		switch {
		case picks, base == "Find" && on.name == "DbSet":
			return on.elem()
		case base == "Select", base == "SelectMany":
			var v *ty
			if arg != nil {
				inner := e.clone()
				t.lambdaParams(arg, []*ty{on.elem()}, inner)
				v = t.infer(arg.Field("body"), inner)
			}
			if base == "SelectMany" {
				v = v.elem()
			}
			return ext("IEnumerable", v)
		case base == "OfType", base == "Cast":
			return ext("IEnumerable", targs...)
		case !slices.Contains(chained, base):
			return nil
		case on.name == "DbSet":
			out := *on
			out.name = "IQueryable"
			return &out
		}
		return on
	case len(targs) == 1:
		// Map<Order>(x), GetRequiredService<IFoo>(), ReadFromJsonAsync<Item>()
		return targs[0]
	}
	// mediator.Send(message) gives what the handler returns
	if v := t.infer(arg, e); v.is(tNamed) {
		if h := t.handlerMethods(v.id); len(h) > 0 {
			f := t.ix.funcs[h[0]]
			return t.typ(f.file, f.class, f.ret)
		}
	}
	return nil
}
