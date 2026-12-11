package rust

import (
	"maps"
	"slices"
	"strconv"
	"strings"
)

// Works out the type of an expression, and what a call reaches.

type kind uint8

const (
	// tNamed: a value of a repo type, or of anything implementing a repo trait.
	tNamed kind = iota
	// tFunc: repo functions a call may reach.
	tFunc
	// tExt: anything from outside the repo, by its path.
	tExt
	// tExtMethod: a method of something from outside the repo, not called yet.
	tExtMethod
	tStr
	tTuple
	// tTable: Diesel table.
	tTable
	// tSea: SeaORM's derived types.
	tSea
)

// ty is a type. They never change once made; nil stands for unknown.
type ty struct {
	kind kind
	// id of the repo type
	id   int
	args []*ty
	// path of the external type; or a string's text, the name of a method or
	// of a derived type
	path string
	// table name, or Mongo collection a value is bound to.
	table string
	// on is what a method is called on.
	on      *ty
	ids     []int
	certain bool
}

func (t *ty) is(kinds ...kind) bool { return t != nil && slices.Contains(kinds, t.kind) }

func (t *ty) equal(o *ty) bool {
	if t == nil || o == nil {
		return t == o
	}
	return t.kind == o.kind && t.id == o.id && t.path == o.path && t.table == o.table &&
		t.certain == o.certain && t.on.equal(o.on) && slices.Equal(t.ids, o.ids) &&
		slices.EqualFunc(t.args, o.args, (*ty).equal)
}

func named(id int, args ...*ty) *ty    { return &ty{kind: tNamed, id: id, args: args} }
func ext(path string, args ...*ty) *ty { return &ty{kind: tExt, path: path, args: args} }
func str(s string) *ty                 { return &ty{kind: tStr, path: s} }
func tuple(of []*ty) *ty               { return &ty{kind: tTuple, args: of} }
func funcs(on *ty, ids ...int) *ty {
	return &ty{kind: tFunc, on: on, ids: ids, certain: len(ids) == 1}
}

// name is the last part of an external type's path, and crate the first.
func (t *ty) name() string  { return lastSeg(t.path) }
func (t *ty) crate() string { c, _, _ := strings.Cut(t.path, "::"); return c }

// elem is what a collection holds.
func (t *ty) elem() *ty {
	if t.is(tExt) && len(t.args) > 0 {
		return t.args[len(t.args)-1]
	}
	return nil
}

// unwrapped is the inside of an Option or Result.
func (t *ty) unwrapped() *ty {
	if t.is(tExt) && len(t.args) > 0 && isWrapper(t.name()) {
		return t.args[0]
	}
	return t
}

// isWrapper: Option, Result, and the aliases people make for Result.
func isWrapper(name string) bool { return name == "Option" || strings.HasSuffix(name, "Result") }

var (
	// transparent wrappers stand for what is inside them.
	transparent = strings.Fields(`
		Arc Box Rc Cow Pin Mutex RwLock RefCell State Data Extension Json Query Path Form OnceLock
		OnceCell LazyLock Lazy ReqData Guard MutexGuard Inject Valid Validated Html`)
	// same methods give back the same thing, or what it wraps.
	same = strings.Fields(`
		clone as_ref as_mut to_owned borrow borrow_mut lock read write get_ref get_mut inner
		into_inner deref deref_mut as_deref cloned copied by_ref into await instrument boxed
		in_current_span get_or_init`)
	unwrap = strings.Fields(`
		unwrap expect unwrap_or unwrap_or_else unwrap_or_default ok_or ok_or_else unwrap_unchecked`)
	keep = strings.Fields(`
		map_err context with_context ok or_else or filter inspect inspect_err transpose iter iter_mut
		into_iter rev skip take peekable chain collect sorted sorted_by dedup skip_while take_while
		fuse stream as_slice to_vec drain values values_mut into_values`)
	elems = strings.Fields(`
		first last next get pop find nth max min max_by_key min_by_key remove`)
)

// env is what is in scope.
type env struct {
	file, home int
	// owner is the type `Self` stands for, and fn the function this is in, or
	// none.
	owner, fn int
	vars      map[string]*ty
}

func newEnv(file, home, owner int) *env {
	return &env{file, home, owner, none, map[string]*ty{}}
}

func (e *env) clone() *env {
	out := *e
	out.vars = maps.Clone(e.vars)
	return &out
}

type memberKey struct {
	of   int
	name string
}

// stored is an expression that a function puts into a field.
type stored struct {
	fn   int
	node *node
}

// question is something being worked out.
type question struct {
	about byte
	of    int
	name  string
	node  *node
}

type infer struct {
	ix     *index
	depth  int
	busy   map[question]bool
	consts map[int]*ty
	// stored is what struct literals put into each field.
	stored map[memberKey][]stored
}

func newInfer(ix *index) *infer {
	t := &infer{
		ix: ix, busy: map[question]bool{}, consts: map[int]*ty{}, stored: map[memberKey][]stored{},
	}
	found := map[memberKey][]stored{}
	for i, f := range ix.funcs {
		t.survey(f.node.Field("body"), i, found)
	}
	t.stored = found
	return t
}

func (t *infer) survey(n *node, fn int, out map[memberKey][]stored) {
	if n == nil {
		return
	}
	if x := n.Field("name"); n.Kind == "struct_expression" && x != nil {
		f := t.ix.funcs[fn]
		if v := t.pathType(pathOf(x), newEnv(f.file, f.home, f.owner)); v.is(tNamed) {
			for _, i := range n.Field("body").Named() {
				if k, value := i.Field("field"), i.Field("value"); k != nil && value != nil {
					key := memberKey{v.id, k.Text()}
					out[key] = append(out[key], stored{fn, value})
				}
			}
		}
	}
	for _, c := range n.Named() {
		t.survey(c, fn, out)
	}
}

func args(call *node) []*node { return call.Field("arguments").Named() }

// arg is the i-th argument, or nil.
func arg(of []*node, i int) *node {
	if i < len(of) {
		return of[i]
	}
	return nil
}

// bare looks through `&x`, `*x`, `(x)`.
func bare(n *node) *node {
	for n != nil {
		var inner *node
		switch n.Kind {
		case "reference_expression":
			inner = n.Field("value")
		case "parenthesized_expression", "unary_expression":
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

// macroTrees lists what a macro's contents were parsed as.
func (t *infer) macroTrees(file int, n *node) []*node {
	if tt := tokensOf(n); tt != nil {
		return t.ix.files[file].macros[tt.Start()]
	}
	return nil
}

func (t *infer) macroArgs(file int, n *node) []*node {
	if trees := t.macroTrees(file, n); len(trees) > 0 {
		return macroArgs(trees[0])
	}
	return nil
}

// ---- types

// subst is what type parameters stand for.
type subst map[string]*ty

func substOf(params []string, args []*ty) subst {
	out := subst{}
	for i, p := range params {
		if i < len(args) {
			out[p] = args[i]
		}
	}
	return out
}

// typ is the type a type expression stands for.
func (t *infer) typ(n *node, e *env) *ty { return t.typeWith(n, e, nil, new([]int)) }

// typeWith is the same, with type parameters filled in. It also collects the
// repo types in it.
func (t *infer) typeWith(n *node, e *env, s subst, models *[]int) *ty {
	if n == nil {
		return nil
	}
	switch n.Kind {
	case "reference_type", "pointer_type":
		return t.typeWith(n.Field("type"), e, s, models)
	case "abstract_type", "dynamic_type":
		return t.typeWith(n.Field("trait"), e, s, models)
	case "bounded_type", "higher_ranked_trait_bound":
		for _, c := range n.Named() {
			if v := t.typeWith(c, e, s, models); v.is(tNamed) {
				return v
			}
		}
	case "array_type":
		return ext("Vec", t.typeWith(n.Field("element"), e, s, models))
	case "tuple_type":
		var of []*ty
		for _, c := range n.Named() {
			of = append(of, t.typeWith(c, e, s, models))
		}
		return tuple(of)
	case "type_identifier", "scoped_type_identifier", "generic_type", "identifier", "scoped_identifier":
		return t.namedType(n, e, s, models)
	}
	return nil
}

func (t *infer) namedType(n *node, e *env, s subst, models *[]int) *ty {
	var args []*ty
	for _, a := range n.Field("type_arguments").Named() {
		if a.Kind == "lifetime" {
			continue
		}
		// impl Future<Output = T>
		if x := a.Field("type"); a.Kind == "type_binding" && x != nil {
			a = x
		}
		args = append(args, t.typeWith(a, e, s, models))
	}
	p := pathOf(n)
	if len(p) == 1 {
		if v, ok := s[p[0]]; ok {
			return v
		}
		if p[0] == "Self" {
			if e.owner == none {
				return nil
			}
			return named(e.owner)
		}
		if v, ok := t.bound(n, p[0], e, models); ok {
			return v
		}
	}
	switch d := t.ix.resolve(e.home, p); d.kind {
	case dType:
		info := t.ix.types[d.id]
		if info.shape != aliasShape {
			if !slices.Contains(*models, d.id) {
				*models = append(*models, d.id)
			}
			return named(d.id, args...)
		}
		if q := (question{about: 'a', of: d.id}); t.enter(q) {
			defer t.leave(q)
			home := newEnv(info.targetFile, info.home, none)
			return t.typeWith(info.target, home, substOf(info.params, args), models)
		}
	case dSea:
		return &ty{kind: tSea, table: d.table, path: d.name}
	case dExt:
		v := ext(d.name, args...)
		if len(args) > 0 && slices.Contains(transparent, v.name()) {
			return args[0]
		}
		if v.name() == "Future" {
			if len(args) == 0 {
				return nil
			}
			return args[0]
		}
		return v
	}
	return nil
}

// bound is what a type parameter is bounded by: `T: Repo`, `where T: Repo`.
// It also reports whether there is such a parameter.
func (t *infer) bound(n *node, name string, e *env, models *[]int) (*ty, bool) {
	for p := n.Parent; p != nil; p = p.Parent {
		var own *node
		for _, x := range p.Field("type_parameters").Named() {
			if f := x.Field("name"); f != nil && f.Text() == name {
				own = x
				break
			}
		}
		if own == nil {
			continue
		}
		bounds := own.Field("bounds").Named()
		for _, c := range p.Named() {
			if c.Kind != "where_clause" {
				continue
			}
			for _, w := range c.Named() {
				if l := w.Field("left"); l != nil && l.Text() == name {
					bounds = append(bounds, w.Field("bounds").Named()...)
				}
			}
		}
		// `T: Merge<T>` would go round for ever
		if q := (question{about: 'b', node: own}); t.enter(q) {
			defer t.leave(q)
			for _, b := range bounds {
				if v := t.typeWith(b, e, nil, models); v.is(tNamed) {
					return v, true
				}
			}
		}
		return nil, true
	}
	return nil, false
}

// ---- environments

func (t *infer) fnEnv(fn int) *env {
	f := t.ix.funcs[fn]
	e := newEnv(f.file, f.home, f.owner)
	e.fn = fn
	maps.Copy(e.vars, f.captured)
	if f.hasSelf && f.owner != none {
		e.vars["self"] = named(f.owner)
	} else if typ := f.block.Field("type"); f.hasSelf && typ != nil {
		e.vars["self"] = t.typ(typ, e)
	}
	for _, p := range f.params {
		t.bindPattern(p.pattern, t.typ(p.typ, e), e)
	}
	return e
}

// bodyEnv holds the local variables of a whole function.
func (t *infer) bodyEnv(fn int) *env {
	e := t.fnEnv(fn)
	t.bindAll(t.ix.funcs[fn].node.Field("body"), e)
	return e
}

func (t *infer) bindAll(n *node, e *env) {
	if n == nil {
		return
	}
	t.bind(n, e)
	for _, c := range n.Named() {
		t.bindAll(c, e)
	}
}

func (t *infer) bindPattern(p *node, v *ty, e *env) {
	switch p.Kind {
	case "identifier":
		// a constant or a unit variant, not a new variable
		if name := p.Text(); !startsUpper(name) {
			e.vars[name] = v
		}
	case "mut_pattern", "ref_pattern", "reference_pattern", "match_pattern", "parenthesized_pattern", "or_pattern":
		for _, c := range p.Named() {
			if c.Kind != "mutable_specifier" {
				t.bindPattern(c, v, e)
				break
			}
		}
	case "captured_pattern":
		for _, c := range p.Named() {
			t.bindPattern(c, v, e)
		}
	case "tuple_pattern":
		for i, c := range p.Named() {
			var x *ty
			if v.is(tTuple) && i < len(v.args) {
				x = v.args[i]
			}
			t.bindPattern(c, x, e)
		}
	case "tuple_struct_pattern":
		typ := p.Field("type")
		payload := t.payload(pathOf(typ), v, e)
		i := 0
		for _, c := range p.Named() {
			if c == typ {
				continue
			}
			var x *ty
			if i < len(payload) {
				x = payload[i]
			}
			// ValidatedJson(x): a repo wrapper around what it is given
			if x == nil && v.is(tNamed) && len(v.args) > 0 {
				x = v.args[0]
			}
			t.bindPattern(c, x, e)
			i++
		}
	case "struct_pattern":
		for _, c := range p.Named() {
			n := c.Field("name")
			if c.Kind != "field_pattern" || n == nil {
				continue
			}
			var x *ty
			if v.is(tNamed) {
				x, _ = t.fieldType(v.id, v.args, n.Text())
			}
			if inner := c.Field("pattern"); inner != nil {
				t.bindPattern(inner, x, e)
			} else {
				e.vars[n.Text()] = x
			}
		}
	}
}

// payload holds the types inside `Path(a, b)`, for a value that matches it.
func (t *infer) payload(path []string, v *ty, e *env) []*ty {
	var out []*ty
	switch d := t.ix.resolve(e.home, path); d.kind {
	case dVariant:
		info := t.ix.types[d.id]
		home := newEnv(info.file, info.home, d.id)
		for _, x := range info.variants {
			if x.name == d.name {
				for _, typ := range x.types {
					out = append(out, t.typ(typ, home))
				}
				break
			}
		}
	case dType:
		for i := range t.ix.types[d.id].fields {
			x, _ := t.fieldType(d.id, nil, strconv.Itoa(i))
			out = append(out, x)
		}
	default:
		// Some(x), Ok(x), Json(x), State(x)
		out = append(out, v.unwrapped())
	}
	return out
}

// bind adds the variables a node introduces, if any.
func (t *infer) bind(n *node, e *env) {
	p := n.Field("pattern")
	if p == nil {
		return
	}
	switch n.Kind {
	case "let_declaration", "let_condition":
		v := t.infer(n.Field("value"), e)
		if given := t.typ(n.Field("type"), e); given != nil && !v.is(tStr) {
			v = given
		}
		t.bindPattern(p, v, e)
	case "for_expression":
		if v := n.Field("value"); v != nil {
			t.bindPattern(p, t.infer(v, e).elem(), e)
		}
	}
}

// bindClosure adds a closure's parameters. The first is given a type, if it
// says nothing itself.
func (t *infer) bindClosure(c *node, given *ty, e *env) {
	for i, p := range c.Field("parameters").Named() {
		if p.Kind == "parameter" {
			if x, typ := p.Field("pattern"), p.Field("type"); x != nil && typ != nil {
				t.bindPattern(x, t.typ(typ, e), e)
			}
		} else if i == 0 {
			t.bindPattern(p, given, e)
		} else {
			t.bindPattern(p, nil, e)
		}
	}
}

// ---- members

// fieldType is the type of a field. It also reports whether there is one.
func (t *infer) fieldType(id int, args []*ty, name string) (*ty, bool) {
	info := t.ix.types[id]
	for _, f := range info.fields {
		if f.name != name {
			continue
		}
		v := t.typeWith(f.typ, newEnv(info.file, info.home, id), substOf(info.params, args), new([]int))
		// which collection a mongodb::Collection field holds
		if q := (question{about: 's', of: id, name: name}); v.is(tExt) && v.name() == "Collection" && t.enter(q) {
			defer t.leave(q)
			for _, s := range t.stored[memberKey{id, name}] {
				if x := t.infer(s.node, t.bodyEnv(s.fn)); x.is(tExt) && x.table != "" {
					return x, true
				}
			}
		}
		return v, true
	}
	to, ok := t.deref(id, args)
	if q := (question{about: 'f', of: id, name: name}); ok && to.is(tNamed) && to.id != id && t.enter(q) {
		defer t.leave(q)
		return t.fieldType(to.id, to.args, name)
	}
	return nil, false
}

// deref is what a smart pointer of the repo's own points to.
func (t *infer) deref(id int, args []*ty) (*ty, bool) {
	info := t.ix.types[id]
	q := question{about: 'd', of: id}
	if info.target == nil || info.shape == aliasShape || !t.enter(q) {
		return nil, false
	}
	defer t.leave(q)
	e := newEnv(info.targetFile, info.home, id)
	return t.typeWith(info.target, e, substOf(info.params, args), new([]int)), true
}

// member is the type of `on.name`.
func (t *infer) member(on *ty, name string) *ty {
	if on == nil {
		return nil
	}
	switch on.kind {
	case tNamed:
		if f := t.method(on.id, on, name); f != nil {
			return f
		}
		if v, ok := t.fieldType(on.id, on.args, name); ok {
			return v
		}
		d, ok := t.deref(on.id, on.args)
		if q := (question{about: 'm', of: on.id, name: name}); ok && !d.equal(on) && t.enter(q) {
			defer t.leave(q)
			return t.member(d, name)
		}
	case tTuple:
		if i, err := strconv.Atoi(name); err == nil && i < len(on.args) {
			return on.args[i]
		}
	case tExt:
		if f := t.extensionMethod(on, name); f != nil {
			return f
		}
		return &ty{kind: tExtMethod, on: on, path: name}
	case tExtMethod:
		return &ty{kind: tExtMethod, on: ext(on.on.path + "::" + on.path), path: name}
	}
	return nil
}

// method finds the functions calling a method on a repo type may reach, or
// nil when it has no such method.
func (t *infer) method(id int, on *ty, name string) *ty {
	info := t.ix.types[id]
	if info.shape != traitShape {
		if f := t.ix.method(id, name); f != none {
			return funcs(on, f)
		}
		return nil
	}
	own, ok := info.methods[name]
	for _, x := range info.traits {
		if !ok {
			// a supertrait's
			own, ok = t.ix.types[x].methods[name]
		}
	}
	if !ok {
		return nil
	}
	var ids []int
	for _, i := range info.implementors {
		for _, f := range t.ix.types[i].methods[name] {
			if t.ix.funcs[f].hasBody && !slices.Contains(ids, f) {
				ids = append(ids, f)
			}
		}
	}
	// implemented for a type from outside, or only by default
	for _, x := range t.ix.extensions[name] {
		trait := t.ix.funcs[x.fn].block.Field("trait")
		if trait != nil && last(pathOf(trait)) == info.name && !slices.Contains(ids, x.fn) {
			ids = append(ids, x.fn)
		}
	}
	if len(ids) == 0 {
		for _, f := range own {
			if t.ix.funcs[f].hasBody {
				ids = append(ids, f)
			}
		}
	}
	if len(ids) > 8 {
		ids = nil
	}
	return funcs(on, ids...)
}

// extensionMethod finds methods that repo traits add to a type from outside.
func (t *infer) extensionMethod(on *ty, name string) *ty {
	var ids []int
	for _, x := range t.ix.extensions[name] {
		// `impl<T> Ext for T` fits anything
		blanket := len(x.of) <= 2 && strings.ToUpper(x.of) == x.of
		if (x.of == on.name() || blanket) && t.ix.funcs[x.fn].hasSelf {
			ids = append(ids, x.fn)
		}
	}
	if len(ids) == 0 {
		return nil
	}
	return funcs(on, ids...)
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

func (t *infer) inferAll(of []*node, e *env) []*ty {
	var out []*ty
	for _, n := range of {
		out = append(out, t.infer(n, e))
	}
	return out
}

func (t *infer) inferInner(n *node, e *env) *ty {
	sub := func(field string) *ty { return t.infer(n.Field(field), e) }
	switch n.Kind {
	case "self":
		return e.vars["self"]
	case "identifier":
		if v, ok := e.vars[n.Text()]; ok {
			return v
		}
		return t.pathType([]string{n.Text()}, e)
	case "scoped_identifier":
		return t.pathType(pathOf(n), e)
	case "generic_function":
		return sub("function")
	case "field_expression":
		return t.member(sub("value"), n.Field("field").Text())
	case "call_expression":
		return t.inferCall(n, e)
	case "await_expression", "parenthesized_expression", "unary_expression":
		return t.infer(n.NamedChild(0), e)
	case "try_expression":
		return t.infer(n.NamedChild(0), e).unwrapped()
	case "reference_expression":
		return sub("value")
	case "struct_expression":
		x := n.Field("name")
		if x == nil {
			return nil
		}
		if v := t.pathType(pathOf(x), e); !v.is(tFunc) {
			return v
		}
	case "type_cast_expression":
		return t.typ(n.Field("type"), e)
	case "index_expression":
		return t.infer(n.NamedChild(0), e).elem()
	case "tuple_expression":
		return tuple(t.inferAll(n.Named(), e))
	case "array_expression":
		return ext("Vec", t.infer(n.NamedChild(0), e))
	case "block", "unsafe_block", "async_block":
		list := n.Named()
		if len(list) == 0 {
			return nil
		}
		x := list[len(list)-1]
		// a trailing `if` or `match` counts as a statement to the grammar
		if x.Kind == "expression_statement" && !strings.HasSuffix(x.Text(), ";") {
			x = x.NamedChild(0)
		}
		if x == nil || strings.HasSuffix(x.Kind, "statement") {
			return nil
		}
		inner := e.clone()
		for _, c := range list {
			t.bind(c, inner)
		}
		return t.infer(x, inner)
	case "if_expression":
		return sub("consequence")
	case "match_expression":
		for _, a := range n.Field("body").Named() {
			if v := t.infer(a.Field("value"), e); v != nil {
				return v
			}
		}
	case "string_literal", "raw_string_literal":
		// a backslash at the end of a line swallows the line break
		return str(unescape.Replace(n.Child("string_content").Text()))
	case "macro_invocation":
		return t.inferMacro(n, e)
	}
	return nil
}

var unescape = strings.NewReplacer("\\\n", " ", `\n`, "\n", `\"`, `"`)

func (t *infer) inferMacro(n *node, e *env) *ty {
	a := t.macroArgs(e.file, n)
	switch name := macroName(n); name {
	case "vec":
		return ext("Vec", t.infer(arg(a, 0), e))
	case "format":
		if v := t.infer(arg(a, 0), e); v.is(tStr) {
			return str(t.format(v.path, a[1:], e))
		}
	case "query", "query_as", "query_scalar", "query_file", "query_file_as":
		return ext("sqlx::query()")
	case "join", "try_join":
		of := t.inferAll(a, e)
		if name == "try_join" {
			for i, v := range of {
				of[i] = v.unwrapped()
			}
		}
		return tuple(of)
	}
	return nil
}

// format fills in a format: `{}` and `{0}` become the argument; `{name}` is
// already readable.
func (t *infer) format(s string, a []*node, e *env) string {
	var out strings.Builder
	for {
		text, rest, found := strings.Cut(s, "{")
		out.WriteString(text)
		if !found {
			return out.String()
		}
		spec, after, _ := strings.Cut(rest, "}")
		s = after
		name, _, _ := strings.Cut(spec, ":")
		switch v := e.vars[name]; {
		case name == "" && len(a) > 0:
			out.WriteString(t.string(a[0], e))
			a = a[1:]
		case v.is(tStr) && name != "":
			out.WriteString(v.path)
		default:
			out.WriteString("{" + name + "}")
		}
	}
}

// string is the text of a string expression, with anything dynamic left as
// `{expr}`.
func (t *infer) string(n *node, e *env) string {
	n = bare(n)
	if n.Is("integer_literal") {
		return n.Text()
	}
	if v := t.infer(n, e); v.is(tStr) {
		return v.path
	}
	return "{" + n.Snippet() + "}"
}

// pathType is what a path in expression position stands for.
func (t *infer) pathType(path []string, e *env) *ty {
	if len(path) > 0 && path[0] == "Self" && e.owner != none {
		switch len(path) {
		case 1:
			return named(e.owner)
		case 2:
			return t.assoc(e.owner, path[1], named(e.owner))
		}
		path = slices.Clone(path)
		path[0] = t.ix.types[e.owner].name
	}
	switch d := t.ix.resolve(e.home, path); d.kind {
	case dFunc:
		// `Community::read` is Community's, even if a trait provides it
		home := none
		if len(path) > 1 {
			if h := t.ix.resolve(e.home, path[:len(path)-1]); h.kind == dType && t.ix.types[h.id].shape != aliasShape {
				home = h.id
			}
		}
		f := t.ix.funcs[d.id]
		if home == none {
			home = f.owner
		}
		if home == none {
			return funcs(nil, d.id)
		}
		on := named(home)
		// Trait::method(x)
		if t.ix.types[home].shape == traitShape {
			if m := t.method(home, on, f.name); m != nil {
				return m
			}
		}
		return funcs(on, d.id)
	case dType:
		if info := t.ix.types[d.id]; info.shape == aliasShape {
			return t.typ(info.target, newEnv(info.targetFile, info.home, none))
		}
		return named(d.id)
	case dVariant:
		return named(d.id)
	case dMember:
		return t.assoc(d.id, d.name, named(d.id))
	case dConst:
		return t.constType(d.id)
	case dTable:
		return &ty{kind: tTable, table: d.table}
	case dSea:
		return &ty{kind: tSea, table: d.table, path: d.name}
	case dModule:
		if f := t.ix.functionNamedLike(d.id); f != none {
			return funcs(nil, f)
		}
	case dExt:
		return ext(d.name)
	}
	return nil
}

// assoc is `Type::name`.
func (t *infer) assoc(id int, name string, on *ty) *ty {
	info := t.ix.types[id]
	if info.shape == aliasShape {
		if v := t.typ(info.target, newEnv(info.targetFile, info.home, none)); v.is(tNamed) {
			return t.assoc(v.id, name, v)
		}
		return nil
	}
	if f := t.method(id, on, name); f != nil {
		return f
	}
	// derived constructors
	if info.hasVariant(name) || oneOf(name, "default", "new", "from", "try_from", "from_str", "parse") {
		return on
	}
	return nil
}

func (t *infer) constType(id int) *ty {
	if v, ok := t.consts[id]; ok {
		return v
	}
	var out *ty
	if q := (question{about: 'c', of: id}); t.enter(q) {
		c := t.ix.consts[id]
		e := newEnv(c.file, c.home, none)
		out = t.typ(c.typ, e)
		if v := t.infer(c.value, e); v.is(tStr) || out == nil {
			out = v
		}
		t.leave(q)
	}
	t.consts[id] = out
	return out
}

// result is what calling a function on something gives back.
func (t *infer) result(fn int, on *ty) *ty {
	f := t.ix.funcs[fn]
	owner := f.owner
	if on.is(tNamed) && t.ix.types[on.id].shape != traitShape {
		owner = on.id
	}
	return t.typ(f.ret, newEnv(f.file, f.home, owner))
}

// returned is what calling repo functions gives back.
func (t *infer) returned(f *ty) *ty {
	if len(f.ids) == 0 {
		return nil
	}
	return t.result(f.ids[0], f.on)
}

func (t *infer) inferCall(n *node, e *env) *ty {
	f := n.Field("function")
	if f == nil {
		return nil
	}
	a := args(n)
	first := func() *ty { return t.infer(arg(a, 0), e) }
	// Some(x), Ok(x), Arc::new(x), Json(x)
	if f.Is("identifier", "scoped_identifier") {
		switch f.Text() {
		case "Some":
			return ext("Option", first())
		case "Ok":
			return ext("Result", first())
		}
	}
	isMethod := f.Kind == "field_expression"
	v := t.infer(f, e)
	switch {
	case v.is(tFunc):
		return t.returned(v)
	case v.is(tNamed) && !isMethod:
		// a tuple struct or variant
		return v
	case v.is(tExt):
		p := strings.Split(v.path, "::")
		owner := last(p[:len(p)-1])
		if slices.Contains(transparent, last(p)) || slices.Contains(transparent, owner) && oneOf(last(p), "new", "from") {
			return first()
		}
		// reqwest::Client::new(): an instance of Client
		if startsUpper(owner) {
			return ext(strings.Join(p[:len(p)-1], "::"))
		}
		return ext(v.path + "()")
	case v.is(tExtMethod):
		return t.externalResult(v.on, v.path, f, a, e)
	case isMethod:
		// a method we know nothing about, on something we do
		name, on := f.Field("field").Text(), t.infer(f.Field("value"), e)
		if slices.Contains(same, name) || on.is(tTable, tSea) || on.is(tStr) && oneOf(name, "to_string", "as_str") {
			return on
		}
	case v.is(tSea):
		return v
	}
	return nil
}

// externalResult is what calling a method of something from outside the repo
// gives back.
func (t *infer) externalResult(on *ty, name string, f *node, a []*node, e *env) *ty {
	switch {
	case slices.Contains(same, name), slices.Contains(keep, name):
		return on
	case slices.Contains(unwrap, name):
		return on.unwrapped()
	}
	var turbofish []*ty
	if f.Kind == "generic_function" {
		for _, x := range f.Field("type_arguments").Named() {
			if x.Kind != "type_identifier" || x.Text() != "_" {
				turbofish = append(turbofish, t.typ(x, e))
				break
			}
		}
	}
	holds := len(on.args) > 0
	switch {
	case name == "collection":
		v := ext("mongodb::Collection", turbofish...)
		if len(a) > 0 {
			v.table = t.string(a[0], e)
		}
		return v
	case name == "database":
		return ext("mongodb::Database")
	case holds && slices.Contains(elems, name):
		return ext("Option", on.elem())
	case holds && oneOf(name, "map", "and_then", "then", "filter_map", "flat_map"):
		v := t.closureResult(arg(a, 0), on.elem(), e)
		if name != "map" && name != "then" {
			v = v.unwrapped()
		}
		return ext(on.path, v)
	}
	return ext(on.path+"::"+name+"()", turbofish...)
}

// closureResult is what a closure or function gives back for something.
func (t *infer) closureResult(c *node, given *ty, e *env) *ty {
	if !c.Is("closure_expression") {
		if f := t.infer(c, e); f.is(tFunc) {
			return t.returned(f)
		}
		return nil
	}
	inner := e.clone()
	t.bindClosure(c, given, inner)
	return t.infer(c.Field("body"), inner)
}
