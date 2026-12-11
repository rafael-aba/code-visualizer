package csharp

import (
	"maps"
	"slices"
	"strings"
)

// What types there are, and how they relate.

type kind uint8

const (
	// tNamed: a value of a repo type.
	tNamed kind = iota
	// tClass: a repo type itself, for static members.
	tClass
	// tExt: anything from outside the repo, by the name of its type.
	tExt
	// tExtMethod: a method of something from outside the repo, not called yet.
	tExtMethod
	// tFunc: overloads of a repo method.
	tFunc
	tStr
	// tParam: a type parameter.
	tParam
)

// ty is a type. They never change once made; nil stands for unknown.
type ty struct {
	kind kind
	// id of the repo type
	id   int
	args []*ty
	// name of the external type, method or type parameter; or a string's text
	name string
	// table is the Mongo collection a value is bound to.
	table string
	// on is what a method is called on, and targs its type arguments.
	on    *ty
	targs []*ty
	// ids of the overloads
	ids []int
	// exact: `base.Method()`, no overriding.
	exact bool
	// extension: called as `x.Method()` with x as the first parameter.
	extension bool
}

func (t *ty) is(kinds ...kind) bool { return t != nil && slices.Contains(kinds, t.kind) }

func (t *ty) equal(o *ty) bool {
	if t == nil || o == nil {
		return t == o
	}
	return t.kind == o.kind && t.id == o.id && t.name == o.name && t.table == o.table &&
		t.exact == o.exact && t.extension == o.extension && t.on.equal(o.on) &&
		slices.Equal(t.ids, o.ids) && sameTypes(t.args, o.args) && sameTypes(t.targs, o.targs)
}

func sameTypes(a, b []*ty) bool { return slices.EqualFunc(a, b, (*ty).equal) }

func named(id int, args []*ty) *ty     { return &ty{kind: tNamed, id: id, args: args} }
func classTy(id int, args []*ty) *ty   { return &ty{kind: tClass, id: id, args: args} }
func ext(name string, args ...*ty) *ty { return &ty{kind: tExt, name: name, args: args} }
func str(s string) *ty                 { return &ty{kind: tStr, name: s} }
func typeParam(name string) *ty        { return &ty{kind: tParam, name: name} }
func extMethod(on *ty, name string, targs []*ty) *ty {
	return &ty{kind: tExtMethod, on: on, name: name, targs: targs}
}

var collections = strings.Fields(`
	List IList IEnumerable ICollection IReadOnlyList IReadOnlyCollection IQueryable IOrderedQueryable
	IOrderedEnumerable DbSet HashSet ISet IAsyncEnumerable IMongoCollection IFindFluent Queue Stack
	Array Collection IIncludableQueryable IMongoQueryable ImmutableList ImmutableArray ConcurrentBag`)

func (t *ty) isCollection() bool { return t.is(tExt) && slices.Contains(collections, t.name) }

// elem is what a collection holds.
func (t *ty) elem() *ty {
	if t.is(tExt) && len(t.args) > 0 {
		return t.args[len(t.args)-1]
	}
	return nil
}

// subst is what type parameters stand for.
type subst map[string]*ty

// usage is a repo type with type arguments.
type usage struct {
	id   int
	args []*ty
}

type nameKey struct {
	file, class int
	path        string
	arity       int
}

// typ is the type a type expression stands for.
func (t *infer) typ(file, class int, n *node) *ty { return t.typeWith(file, class, n, nil, nil) }

// transparent wrappers stand for what is inside them.
var transparent = []string{"Task", "ValueTask", "ActionResult", "Nullable", "Lazy"}

// typeWith is the same, with type parameters filled in. It also collects the
// repo types in it.
func (t *infer) typeWith(file, class int, n *node, s subst, models *[]int) *ty {
	if n == nil {
		return nil
	}
	switch n.Kind {
	case "nullable_type", "array_type", "ref_type", "scoped_type":
		inner := n.Field("type")
		if inner == nil {
			inner = n.NamedChild(0)
		}
		if inner == nil {
			return nil
		}
		v := t.typeWith(file, class, inner, s, models)
		if n.Kind == "array_type" {
			return ext("Array", v)
		}
		return v
	case "tuple_type":
		for _, e := range n.Named() {
			t.typeWith(file, class, e.Field("type"), s, models)
		}
	case "identifier", "generic_name", "qualified_name", "alias_qualified_name":
		var args []*ty
		for _, a := range typeArgs(n) {
			args = append(args, t.typeWith(file, class, a, s, models))
		}
		parts := nameParts(n)
		if len(parts) == 1 && len(args) == 0 {
			if v, ok := s[parts[0]]; ok {
				return v
			}
			if t.isTypeParam(class, n, parts[0]) {
				return typeParam(parts[0])
			}
		}
		if id := t.findType(file, class, parts, len(args)); id != none {
			if models != nil && !slices.Contains(*models, id) {
				*models = append(*models, id)
			}
			return named(id, args)
		}
		name := ""
		if len(parts) > 0 {
			name = parts[len(parts)-1]
		}
		if slices.Contains(transparent, name) {
			if len(args) == 0 {
				return nil
			}
			return args[0]
		}
		return ext(name, args...)
	}
	return nil
}

// findType is the repo type a name refers to, or none.
func (t *infer) findType(file, class int, parts []string, arity int) int {
	key := nameKey{file, class, strings.Join(parts, "."), arity}
	if id, ok := t.resolved[key]; ok {
		return id
	}
	id := t.ix.resolve(file, class, parts, arity)
	if id == none && class != none && len(parts) > 0 {
		// A nested type may come from a base class.
		for _, b := range t.allBases(class, nil)[1:] {
			full := t.ix.types[b.id].full + "." + key.path
			same := t.ix.byName[parts[len(parts)-1]]
			if i := slices.IndexFunc(same, func(x int) bool { return t.ix.types[x].full == full }); i >= 0 {
				id = same[i]
				break
			}
		}
	}
	t.resolved[key] = id
	return id
}

func (t *infer) isTypeParam(class int, n *node, name string) bool {
	for c := class; c != none; c = t.ix.types[c].outer {
		if slices.Contains(t.ix.types[c].typeParams, name) {
			return true
		}
	}
	for p := n.Parent; p != nil; p = p.Parent {
		if p.Kind == "method_declaration" {
			return slices.Contains(typeParams(p), name)
		}
	}
	return false
}

func (t *infer) substOf(id int, args []*ty) subst {
	if len(args) == 0 {
		return nil
	}
	out := subst{}
	for i, p := range t.ix.types[id].typeParams {
		if i < len(args) {
			out[p] = args[i]
		}
	}
	return out
}

// apply fills in type parameters.
func (v *ty) apply(s subst) *ty {
	if v == nil || len(s) == 0 {
		return v
	}
	switch v.kind {
	case tParam:
		if to, ok := s[v.name]; ok {
			return to
		}
	case tNamed, tExt:
		if len(v.args) == 0 {
			break
		}
		out := *v
		out.args = nil
		for _, a := range v.args {
			out.args = append(out.args, a.apply(s))
		}
		return &out
	}
	return v
}

// allBases is a type and everything it derives from or implements, with type
// arguments. The caller must not change it.
func (t *infer) allBases(id int, args []*ty) []usage {
	if len(args) > 0 {
		return t.findBases(id, args)
	}
	out, ok := t.bases[id]
	if !ok {
		out = t.findBases(id, nil)
		if t.linked {
			t.bases[id] = out
		}
	}
	return out
}

func (t *infer) findBases(id int, args []*ty) []usage {
	out := []usage{{id, args}}
	for i := 0; i < len(out) && len(out) < 60; i++ {
		s := t.substOf(out[i].id, out[i].args)
		for _, b := range t.baseTypes[out[i].id] {
			b = b.apply(s)
			if b.is(tNamed) && !slices.ContainsFunc(out, func(u usage) bool {
				return u.id == b.id && sameTypes(u.args, b.args)
			}) {
				out = append(out, usage{b.id, b.args})
			}
		}
	}
	return out
}

// derivesFrom: is a type another one, or does it derive from or implement it?
func (t *infer) derivesFrom(id, from int) bool {
	return slices.ContainsFunc(t.allBases(id, nil), func(b usage) bool { return b.id == from })
}

// extBases lists bases from outside the repo, at any distance.
func (t *infer) extBases(id int, args []*ty) []*ty {
	var out []*ty
	for _, u := range t.allBases(id, args) {
		s := t.substOf(u.id, u.args)
		for _, b := range t.baseTypes[u.id] {
			if b = b.apply(s); b.is(tExt) {
				out = append(out, b)
			}
		}
	}
	return out
}

// isA reports whether a type derives from any of these framework types.
func (t *infer) isA(id int, names ...string) bool {
	return slices.ContainsFunc(t.extBases(id, nil), func(b *ty) bool { return slices.Contains(names, b.name) })
}

// ---- what the whole repo says

func (t *infer) survey() {
	// Handlers: class CreateHandler : IRequestHandler<Create, int>
	for i, info := range t.ix.types {
		if info.shape == interfaceShape || info.isAbstract {
			continue
		}
		handles := func(name string, args []*ty) {
			if strings.HasSuffix(name, "Handler") && name != "AuthorizationHandler" && len(args) > 0 && args[0].is(tNamed) {
				if m := args[0].id; !slices.Contains(t.handlers[m], i) {
					t.handlers[m] = append(t.handlers[m], i)
				}
			}
		}
		for _, b := range t.allBases(i, nil) {
			handles(t.ix.types[b.id].name, b.args)
		}
		for _, b := range t.extBases(i, nil) {
			handles(b.name, b.args)
		}
	}
	for i, f := range t.ix.files {
		t.surveyNode(f.root, i)
	}
	stored := map[memberKey][]stored{}
	for i, f := range t.ix.funcs {
		if f.role != getter {
			t.surveyStores(f.node, i, stored)
		}
	}
	t.stored = stored
}

func (t *infer) surveyNode(n *node, file int) {
	switch n.Kind {
	case "invocation_expression":
		t.registration(n, file)
	case "generic_name":
		v := t.typ(file, t.classAt(n), n)
		used := v.is(tNamed) && slices.ContainsFunc(v.args, func(a *ty) bool { return a.is(tNamed) })
		if used && !slices.ContainsFunc(t.closed[v.id], func(args []*ty) bool { return sameTypes(args, v.args) }) {
			t.closed[v.id] = append(t.closed[v.id], v.args)
		}
	}
	for _, c := range n.Named() {
		t.surveyNode(c, file)
	}
}

// classAt is the class a node is written in, or none.
func (t *infer) classAt(n *node) int {
	var names []string
	arity := 0
	for p := n.Parent; p != nil; p = p.Parent {
		x := p.Field("name")
		if x == nil {
			continue
		}
		if p.Is("class_declaration", "record_declaration", "struct_declaration", "record_struct_declaration", "interface_declaration") {
			if len(names) == 0 {
				arity = len(p.Child("type_parameter_list").Named())
			}
			names = append(names, x.Text())
		}
		if strings.Contains(p.Kind, "namespace") {
			names = append(names, x.Text())
		}
	}
	if len(names) == 0 {
		return none
	}
	last := names[0]
	slices.Reverse(names)
	full := strings.Join(names, ".")
	for _, id := range t.ix.byName[last] {
		info := t.ix.types[id]
		if len(info.typeParams) == arity && (info.full == full || strings.HasSuffix(info.full, "."+full)) {
			return id
		}
	}
	return none
}

// registration reads `services.AddScoped<IFoo, Foo>()` and its many relatives.
func (t *infer) registration(n *node, file int) {
	f := n.Field("function")
	name := f.Field("name")
	m := simpleName(name)
	adds := strings.HasPrefix(m, "Add") || strings.HasPrefix(m, "TryAdd") || strings.HasPrefix(m, "Replace")
	autofac := m == "As"
	if !adds && !autofac {
		return
	}
	class := t.classAt(n)
	resolve := func(x *node) int {
		if v := t.typ(file, class, x); v.is(tNamed) {
			return v.id
		}
		return none
	}
	register := func(i, c int) {
		if i != none && c != none && i != c && !slices.Contains(t.registered[i], c) {
			t.registered[i] = append(t.registered[i], c)
		}
	}
	one, two := none, none
	for i, x := range typeArgs(name) {
		switch i {
		case 0:
			one = resolve(x)
		case 1:
			two = resolve(x)
		}
	}
	switch {
	case autofac:
		// builder.RegisterType<Foo>().As<IFoo>()
		inner := f.Field("expression").FindFunc(func(x *node) bool {
			return x.Kind == "generic_name" && strings.HasPrefix(simpleName(x), "Register")
		})
		if args := typeArgs(inner); len(args) > 0 {
			register(one, resolve(args[0]))
		}
	case one != none && two != none:
		register(one, two)
	case one != none:
		// AddScoped<IFoo>(sp => new Foo(...))
		for _, a := range arguments(n) {
			if x := a.Find("object_creation_expression"); x != nil {
				register(one, resolve(x.Field("type")))
			}
		}
	default:
		// AddScoped(typeof(IRepo<>), typeof(Repo<>))
		var of []int
		for _, a := range arguments(n) {
			v := valueOf(a)
			if !v.Is("typeof_expression") {
				continue
			}
			id := resolve(v.Field("type"))
			if same := t.ix.byName[simpleName(v.Field("type"))]; id == none && len(same) > 0 {
				// `Repo<>` has no arguments to count
				id = same[0]
			}
			if id != none {
				of = append(of, id)
			}
		}
		if len(of) == 2 {
			register(of[0], of[1])
		}
	}
}

func (t *infer) surveyStores(n *node, fn int, out map[memberKey][]stored) {
	if l, r := n.Field("left"), n.Field("right"); n.Kind == "assignment_expression" && l != nil && r != nil {
		f := t.ix.funcs[fn]
		name := ""
		switch {
		case l.Kind == "identifier":
			name = l.Text()
		case l.Kind == "member_access_expression" && l.Field("expression").Is("this"):
			name = l.Field("name").Text()
		}
		if t.ix.types[f.class].byMember[name] != nil {
			k := memberKey{f.class, name}
			out[k] = append(out[k], stored{fn, r})
		}
	}
	for _, c := range n.Named() {
		t.surveyStores(c, fn, out)
	}
}

// argumentsFor lists the real types a type parameter of a type is ever given.
func (t *infer) argumentsFor(id int, param string) []int {
	var out []int
	add := func(x *ty) {
		if x.is(tNamed) && !slices.Contains(out, x.id) {
			out = append(out, x.id)
		}
	}
	params := t.ix.types[id].typeParams
	pos := slices.Index(params, param)
	if pos < 0 {
		return nil
	}
	for _, s := range t.subs[id] {
		for _, b := range t.allBases(s, nil) {
			if b.id == id && pos < len(b.args) {
				add(b.args[pos])
			}
		}
	}
	// IRepo<Order> injected somewhere, served by Repo<T> : IRepo<T>
	for _, b := range t.allBases(id, nil) {
		args := b.args
		if b.id == id {
			args = t.this(id).args
		}
		i := slices.IndexFunc(args, func(a *ty) bool { return a.is(tParam) && a.name == param })
		if i < 0 {
			continue
		}
		for _, used := range t.closed[b.id] {
			if i < len(used) {
				add(used[i])
			}
		}
	}
	return out
}

// handlerMethods lists the methods that handle a MediatR-style message.
func (t *infer) handlerMethods(message int) []int {
	var out []int
	for _, h := range t.handlers[message] {
		for _, name := range []string{"Handle", "HandleAsync", "Execute", "ExecuteAsync", "Consume"} {
			for _, m := range t.methods(h, name) {
				f := t.ix.funcs[m]
				if !f.hasBody || len(f.params) == 0 || slices.Contains(out, m) {
					continue
				}
				v := t.typ(f.file, f.class, f.params[0].typ)
				if v.is(tNamed) && v.id == message || v.is(tParam) {
					out = append(out, m)
				}
			}
		}
	}
	return out
}

func (s subst) clone() subst {
	if s == nil {
		return subst{}
	}
	return maps.Clone(s)
}
