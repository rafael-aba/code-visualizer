package python

import (
	"maps"
	"slices"
	"strconv"
	"strings"
	"unicode"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
)

// Lightweight type inference: just enough to know which repo function a call
// reaches and which library object a method is called on.

type kind uint8

const (
	// tInst: an instance of a repo class. certain when we saw it constructed,
	// so subclasses cannot be what is really there.
	tInst kind = iota
	tClass
	// tFunc: one or more repo functions. Not certain when it is a guess.
	tFunc
	tModule
	// tExt: something from outside the repo, as the expression that reaches
	// it: `httpx.AsyncClient().get`.
	tExt
	tStr
	tList
	tTuple
	tUnion
	// tRouter: FastAPI app or router, identified by where it was constructed.
	tRouter
	// tTable: SQLAlchemy Core table.
	tTable
	// tQuery: SQLAlchemy statement or result, yielding rows of a class (or none).
	tQuery
	tTypeVar
)

// ty is a type. They never change once made; nil stands for unknown.
type ty struct {
	kind    kind
	certain bool
	// id of the class, or file of the router
	id  int
	ids []int
	// text of a string, or name of a table or something external
	text  string
	parts []*ty
	mod   module
	call  *node
}

func (t *ty) is(k kind) bool { return t != nil && t.kind == k }

func (t *ty) equal(o *ty) bool {
	if t == nil || o == nil {
		return t == o
	}
	return t.kind == o.kind && t.certain == o.certain && t.id == o.id && t.text == o.text &&
		t.mod == o.mod && t.call == o.call && slices.Equal(t.ids, o.ids) &&
		slices.EqualFunc(t.parts, o.parts, (*ty).equal)
}

func inst(class int, exact bool) *ty { return &ty{kind: tInst, id: class, certain: exact} }
func classTy(class int) *ty          { return &ty{kind: tClass, id: class} }
func ext(s string) *ty               { return &ty{kind: tExt, text: s} }
func str(s string) *ty               { return &ty{kind: tStr, text: s} }
func list(of *ty) *ty                { return &ty{kind: tList, parts: []*ty{of}} }
func tuple(of []*ty) *ty             { return &ty{kind: tTuple, parts: of} }
func query(class int) *ty            { return &ty{kind: tQuery, id: class} }
func typeVar() *ty                   { return &ty{kind: tTypeVar} }
func funcs(certain bool, ids ...int) *ty {
	return &ty{kind: tFunc, ids: ids, certain: certain}
}

// elem is what iterating over a value yields.
func (t *ty) elem() *ty {
	if t == nil {
		return nil
	}
	switch t.kind {
	case tList:
		return t.parts[0]
	case tQuery:
		if t.id != none {
			return inst(t.id, false)
		}
	case tUnion:
		return union(each(t.parts, (*ty).elem))
	}
	return nil
}

// entered is what `with x as y` binds: a generator-based context manager's
// value.
func (t *ty) entered() *ty {
	if t.is(tList) {
		return t.parts[0]
	}
	return t
}

func (t *ty) variants() []*ty {
	if t.is(tUnion) {
		return t.parts
	}
	return []*ty{t}
}

func union(of []*ty) *ty {
	var out []*ty
	for _, t := range of {
		for _, p := range t.variants() {
			if p != nil && !slices.ContainsFunc(out, p.equal) {
				out = append(out, p)
			}
		}
	}
	switch len(out) {
	case 0:
		return nil
	case 1:
		return out[0]
	}
	return &ty{kind: tUnion, parts: out}
}

func each[T, R any](of []T, f func(T) R) []R {
	var out []R
	for _, x := range of {
		out = append(out, f(x))
	}
	return out
}

// env is what is in scope.
type env struct {
	file, fn int
	vars     map[string]*ty
}

func fileEnv(file int) *env { return &env{file: file, fn: none, vars: map[string]*ty{}} }

func (e *env) clone() *env { return &env{e.file, e.fn, maps.Clone(e.vars)} }

// annotation collects what an annotation says, beyond the type itself.
type annotation struct {
	models []int
	// depends holds arguments of `Depends(...)` found inside `Annotated[...]`.
	depends []dependency
}

// dependency is the x of a `Depends(x)`, and the file it is in.
type dependency struct {
	node *node
	file int
}

func (a *annotation) model(c int) {
	if !slices.Contains(a.models, c) {
		a.models = append(a.models, c)
	}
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
}

type infer struct {
	ix            *index
	returns       map[int]*ty
	envs          map[int]*env
	vars          map[member]*ty
	attrs         map[member]*ty
	busy          map[question]bool
	depth         int
	genericTables map[int][]string
}

func newInfer(ix *index) *infer {
	return &infer{
		ix:            ix,
		returns:       map[int]*ty{},
		envs:          map[int]*env{},
		vars:          map[member]*ty{},
		attrs:         map[member]*ty{},
		busy:          map[question]bool{},
		genericTables: map[int][]string{},
	}
}

func lastSeg(s string) string { return s[strings.LastIndexByte(s, '.')+1:] }

func oneOf(s string, of ...string) bool { return slices.Contains(of, s) }

func isRouterCtor(s string) bool {
	return (strings.HasPrefix(s, "fastapi.") || s == "FastAPI" || s == "APIRouter") &&
		oneOf(lastSeg(s), "FastAPI", "APIRouter")
}

func isDepends(text string) bool { return oneOf(lastSeg(text), "Depends", "Security") }

// isDependsCall: `Depends(...)`.
func isDependsCall(n *node) bool {
	return n.Is("call") && n.Field("function") != nil && isDepends(n.Field("function").Text())
}

func args(call *node) []*node {
	if a := call.Field("arguments"); a.Is("argument_list") {
		return a.Named()
	}
	return nil
}

// firstArg is the first positional argument.
func firstArg(call *node) *node {
	for _, a := range args(call) {
		if a.Kind != "keyword_argument" {
			return a
		}
	}
	return nil
}

// keywordArg is the value of a `name=value` argument.
func keywordArg(call *node, name string) *node {
	for _, a := range args(call) {
		if a.Kind == "keyword_argument" && a.Field("name").Text() == name {
			return a.Field("value")
		}
	}
	return nil
}

func unwrapType(n *node) *node {
	if c := n.NamedChild(0); n.Is("type") && c != nil {
		return c
	}
	return n
}

// dependsArg is the x of `Depends(x)`.
func dependsArg(call *node) *node {
	for _, a := range args(call) {
		if a.Kind != "keyword_argument" {
			return a
		}
		if v := a.Field("value"); v != nil && a.Field("name").Text() == "dependency" {
			return v
		}
	}
	return nil
}

// guarded answers a question, unless it is already being answered further up
// the stack or the stack is getting silly.
func (t *infer) guarded(q question, fallback func() *ty, f func() *ty) *ty {
	if t.depth > 120 || t.busy[q] {
		if fallback != nil {
			return fallback()
		}
		return nil
	}
	t.busy[q] = true
	t.depth++
	r := f()
	t.depth--
	delete(t.busy, q)
	return r
}

// ---- names

// def is where a name is defined.
type def struct {
	file int
	*sym
}

// findDef follows imports until it reaches the defining symbol.
func (t *infer) findDef(file int, name string) (def, bool) { return t.findDefAt(file, name, 0) }

func (t *infer) findDefAt(file int, name string, depth int) (def, bool) {
	if depth > 12 {
		return def{}, false
	}
	if s := t.ix.syms[file][name]; s != nil {
		if s.kind != symImportName {
			return def{file, s}, true
		}
		if m := t.ix.resolve(file, s.path); m.kind == inFile && m.file != file {
			return t.findDefAt(m.file, s.name, depth+1)
		}
		return def{}, false
	}
	for _, p := range t.ix.stars[file] {
		if m := t.ix.resolve(file, p); m.kind == inFile && m.file != file {
			if d, ok := t.findDefAt(m.file, name, depth+1); ok {
				return d, true
			}
		}
	}
	return def{}, false
}

func (t *infer) modPath(m module) string {
	if m.kind == inFile {
		return strings.Join(t.ix.files[m.file].parts, ".")
	}
	return m.path
}

func moduleTy(m module) *ty { return &ty{kind: tModule, mod: m} }

// child is what `module.name` leads to, if that is a module as well.
func (t *infer) child(m module, name string) *ty {
	full := strings.TrimLeft(t.modPath(m)+"."+name, ".")
	if sub, ok := t.ix.submodule(full); ok {
		return moduleTy(sub)
	}
	return nil
}

func (t *infer) nameTy(file int, name string) *ty {
	if d, ok := t.findDef(file, name); ok {
		switch d.kind {
		case symFunc:
			return funcs(true, d.id)
		case symClass:
			return classTy(d.id)
		case symVar:
			return t.varTy(d.file, name, d.sym)
		case symImportModule:
			return t.importedModule(d.file, d.sym)
		}
		return nil
	}
	// An import whose target is a module, or is outside the repo.
	if s := t.ix.syms[file][name]; s != nil && s.kind == symImportName {
		m := t.ix.resolve(file, s.path)
		if m.kind == external {
			return ext(m.path + "." + s.name)
		}
		if sub := t.child(m, s.name); sub != nil {
			return sub
		}
		if m.kind == inFile && m.file != file {
			// Re-exported through a chain that ends outside the repo.
			return t.externalName(m.file, s.name, 0)
		}
		return nil
	}
	for _, p := range t.ix.stars[file] {
		if m := t.ix.resolve(file, p); m.kind == inFile && m.file != file && t.ix.syms[m.file][name] != nil {
			return t.externalName(m.file, name, 0)
		}
	}
	return nil
}

func (t *infer) externalName(file int, name string, depth int) *ty {
	s := t.ix.syms[file][name]
	if depth > 8 || s == nil || s.kind != symImportName {
		return nil
	}
	m := t.ix.resolve(file, s.path)
	if m.kind == external {
		return ext(m.path + "." + s.name)
	}
	if m.kind == inFile && m.file != file {
		return t.externalName(m.file, s.name, depth+1)
	}
	return nil
}

func (t *infer) importedModule(file int, s *sym) *ty {
	m := t.ix.resolve(file, s.path)
	if m.kind == external {
		if s.aliased {
			return ext(m.path)
		}
		return ext(s.path.parts[0])
	}
	if s.aliased || len(s.path.parts) == 1 {
		return moduleTy(m)
	}
	parts := strings.Split(t.modPath(m), ".")
	parts = parts[:len(parts)+1-len(s.path.parts)]
	return moduleTy(t.ix.exact(strings.Join(parts, ".")))
}

func (t *infer) varTy(file int, name string, s *sym) *ty {
	key := member{file, name}
	if v, ok := t.vars[key]; ok {
		return v
	}
	v := t.guarded(question{'v', file, name}, nil, func() *ty {
		v := t.infer(s.value, fileEnv(file))
		if s.ann == nil || v.is(tRouter) || v.is(tStr) || v.is(tTable) {
			return v
		}
		a := t.ann(s.ann, file, &annotation{})
		// A constructor call says more than `x: Base = Impl()`.
		if v.is(tInst) || a == nil {
			return v
		}
		return a
	})
	t.vars[key] = v
	return v
}

// ---- annotations

func (t *infer) anns(of []*node, file int, info *annotation) []*ty {
	return each(of, func(n *node) *ty { return t.ann(n, file, info) })
}

// ann is the type an annotation stands for.
func (t *infer) ann(n *node, file int, info *annotation) *ty {
	if t.depth > 120 || n == nil {
		return nil
	}
	switch n.Kind {
	case "type", "parenthesized_expression":
		return t.ann(n.NamedChild(0), file, info)
	case "identifier":
		name := n.Text()
		d, ok := t.findDef(file, name)
		switch {
		case !ok:
			if v := t.nameTy(file, name); v.is(tExt) {
				return ext(v.text + "()")
			}
			if isTypeParam(n, name) {
				return typeVar()
			}
		case d.kind == symClass:
			info.model(d.id)
			return inst(d.id, false)
		case d.kind == symVar && d.value != nil:
			if isTypeVar(d.value) {
				return typeVar()
			}
			return t.guarded(question{'a', d.file, name}, nil, func() *ty {
				return t.ann(d.value, d.file, info)
			})
		}
		return nil
	case "attribute":
		o, a := n.Field("object"), n.Field("attribute")
		if o == nil || a == nil {
			return nil
		}
		e := fileEnv(file)
		if obj := t.infer(o, e); obj.is(tModule) && obj.mod.kind == inFile {
			d, ok := t.findDef(obj.mod.file, a.Text())
			if ok && d.kind == symClass {
				info.model(d.id)
				return inst(d.id, false)
			}
			if ok && d.kind == symVar && d.value != nil {
				q := question{'a', d.file, strconv.Itoa(d.value.Start())}
				return t.guarded(q, nil, func() *ty { return t.ann(d.value, d.file, info) })
			}
		}
		switch v := t.infer(n, e); {
		case v.is(tExt):
			return ext(v.text + "()")
		case v.is(tClass):
			info.model(v.id)
			return inst(v.id, false)
		}
		return nil
	case "generic_type", "subscript":
		c := n.Named()
		if len(c) == 0 {
			return nil
		}
		var rest []*node
		for _, x := range c[1:] {
			if x.Is("type_parameter", "tuple") {
				rest = append(rest, x.Named()...)
			} else {
				rest = append(rest, x)
			}
		}
		return t.generic(c[0], rest, file, info)
	case "union_type":
		return union(t.anns(n.Named(), file, info))
	case "binary_operator":
		return union([]*ty{t.ann(n.Field("left"), file, info), t.ann(n.Field("right"), file, info)})
	case "list":
		t.anns(n.Named(), file, info)
	case "string":
		// Forward reference. Resolve every name in it.
		var first *ty
		text := n.Text()
		for w := range strings.FieldsFuncSeq(text, func(c rune) bool {
			return !unicode.IsLetter(c) && !unicode.IsNumber(c) && c != '_'
		}) {
			if d, ok := t.findDef(file, w); ok && d.kind == symClass {
				info.model(d.id)
				if first == nil {
					first = inst(d.id, false)
				}
			}
		}
		if strings.Contains(text, "list[") || strings.Contains(text, "List[") {
			return list(first)
		}
		return first
	}
	return nil
}

// generic is the type `base[rest...]` stands for.
func (t *infer) generic(base *node, rest []*node, file int, info *annotation) *ty {
	first := func(of []*ty) *ty {
		if len(of) == 0 {
			return nil
		}
		return of[0]
	}
	switch lastSeg(base.Text()) {
	case "Annotated":
		if len(rest) == 0 {
			return nil
		}
		v := t.ann(rest[0], file, info)
		for _, x := range rest[1:] {
			x = unwrapType(x)
			if !isDependsCall(x) {
				continue
			}
			a := dependsArg(x)
			if a == nil {
				// Depends() on a class means "build that class"
				a = rest[0]
				if c := a.NamedChild(0); c != nil {
					a = c
				}
			}
			info.depends = append(info.depends, dependency{a, file})
		}
		return v
	case "Optional", "Required", "NotRequired", "Final", "ClassVar", "Awaitable", "Mapped", "Self":
		return first(t.anns(rest[:min(len(rest), 1)], file, info))
	case "Union":
		return union(t.anns(rest, file, info))
	case "list", "List", "Sequence", "Iterable", "Iterator", "set", "Set", "frozenset", "FrozenSet",
		"Generator", "AsyncGenerator", "AsyncIterator", "AsyncIterable", "Collection", "deque",
		"AbstractContextManager", "AbstractAsyncContextManager", "ContextManager", "AsyncContextManager":
		return list(first(t.anns(rest, file, info)))
	case "tuple", "Tuple":
		return tuple(t.anns(rest, file, info))
	case "type", "Type":
		switch v := first(t.anns(rest[:min(len(rest), 1)], file, info)); {
		case v.is(tInst):
			return classTy(v.id)
		case v.is(tTypeVar):
			return v
		}
		return nil
	case "Coroutine":
		if v := t.anns(rest, file, info); len(v) > 0 {
			return v[len(v)-1]
		}
		return nil
	case "Literal":
		return nil
	case "dict", "Dict", "Mapping", "Callable", "defaultdict", "OrderedDict":
		t.anns(rest, file, info)
		return nil
	}
	v := t.ann(base, file, info)
	t.anns(rest, file, info)
	return v
}

// isTypeParam: a PEP 695 type parameter of an enclosing class or function.
func isTypeParam(n *node, name string) bool {
	for p := n.Parent; p != nil; p = p.Parent {
		if !p.Is("class_definition", "function_definition") {
			continue
		}
		for _, tp := range p.Field("type_parameters").Named() {
			v, _, _ := strings.Cut(tp.Text(), ":")
			if strings.TrimSpace(v) == name {
				return true
			}
		}
	}
	return false
}

func isTypeVar(v *node) bool {
	return v.Kind == "call" && lastSeg(v.Field("function").Text()) == "TypeVar"
}

// ---- functions

// provided is the value FastAPI injects for `Depends(x)`.
func (t *infer) provided(dep *node, e *env) *ty {
	switch v := t.infer(dep, e); {
	case v.is(tFunc):
		r := t.returnTy(v.ids[0])
		if t.ix.funcs[v.ids[0]].isGenerator {
			return r.entered()
		}
		return r
	case v.is(tClass):
		return inst(v.id, true)
	case v.is(tInst):
		if m, ok := t.ix.findMethod(v.id, "__call__"); ok {
			return t.returnTy(m)
		}
	case v.is(tExt):
		return ext(v.text + "()")
	}
	return nil
}

func (t *infer) paramTy(fn, i int) *ty {
	f := t.ix.funcs[fn]
	p := f.params[i]
	if i == 0 && f.class != none && !f.isStatic {
		if p.name == "cls" {
			return classTy(f.class)
		}
		return inst(f.class, false)
	}
	var info annotation
	asked := t.ann(p.ann, f.file, &info)
	var dep dependency
	if len(info.depends) > 0 {
		dep = info.depends[0]
	} else if isDependsCall(p.deflt) {
		dep = dependency{dependsArg(p.deflt), f.file}
	}
	if dep.node == nil {
		return asked
	}
	e := fileEnv(dep.file)
	e.fn = f.parent
	given := t.provided(dep.node, e)
	if asked == nil || asked.is(tTypeVar) {
		return given
	}
	if !asked.is(tInst) {
		return asked
	}
	// The provider's body may show a concrete implementation of the abstract
	// type that was asked for.
	implements := func(c int) bool { return slices.Contains(t.ix.descendants(asked.id), c) }
	if given.is(tInst) && implements(given.id) {
		return given
	}
	if v := t.infer(dep.node, fileEnv(dep.file)); v.is(tFunc) {
		if r := t.bodyReturn(v.ids[0]).entered(); r.is(tInst) && (r.id == asked.id || implements(r.id)) {
			return r
		}
	}
	return asked
}

func (t *infer) paramEnv(fn int) *env {
	f := t.ix.funcs[fn]
	e := fileEnv(f.file)
	if f.parent != none {
		e.vars = maps.Clone(t.fnEnv(f.parent).vars)
	}
	e.fn = fn
	for i, p := range f.params {
		e.vars[p.name] = t.paramTy(fn, i)
	}
	for name, id := range f.nested {
		e.vars[name] = funcs(true, id)
	}
	return e
}

// fnEnv holds the variables at the end of a function: good enough for what its
// nested functions close over. The caller must not change it.
func (t *infer) fnEnv(fn int) *env {
	if e, ok := t.envs[fn]; ok {
		return e
	}
	e := fileEnv(t.ix.funcs[fn].file)
	e.fn = fn
	t.guarded(question{'e', fn, ""}, nil, func() *ty {
		e = t.paramEnv(fn)
		var b bindings
		t.bindAll(t.ix.funcs[fn].node.Field("body"), e, &b)
		return nil
	})
	t.envs[fn] = e
	return e
}

// bindings collects what a function returns and yields.
type bindings struct{ returns, yields []*ty }

// bindAll walks statements purely for their bindings and returned types.
func (t *infer) bindAll(n *node, e *env, b *bindings) {
	if n == nil {
		return
	}
	switch n.Kind {
	case "function_definition", "class_definition", "lambda":
		return
	case "return_statement":
		if c := n.NamedChild(0); c != nil {
			b.returns = append(b.returns, t.infer(c, e))
		}
	case "yield":
		if c := n.NamedChild(0); c != nil {
			b.yields = append(b.yields, t.infer(c, e))
		}
	}
	t.bind(n, e)
	for _, c := range n.Named() {
		t.bindAll(c, e, b)
	}
}

// bind adds the variables a node introduces, if any.
func (t *infer) bind(n *node, e *env) {
	switch n.Kind {
	case "assignment":
		l := n.Field("left")
		if l == nil {
			return
		}
		v := t.infer(n.Field("right"), e)
		if a := n.Field("type"); a != nil && !v.is(tInst) && !v.is(tStr) && !v.is(tRouter) {
			if a := t.ann(a, e.file, &annotation{}); a != nil {
				v = a
			}
		}
		t.assign(l, v, e)
	case "augmented_assignment":
		l, r := n.Field("left"), n.Field("right")
		if !l.Is("identifier") || r == nil {
			return
		}
		if a := e.vars[l.Text()]; a.is(tStr) {
			if b := t.infer(r, e); b.is(tStr) {
				e.vars[l.Text()] = str(a.text + " " + b.text)
			}
		}
	case "named_expression":
		if l, r := n.Field("name"), n.Field("value"); l != nil && r != nil {
			t.assign(l, t.infer(r, e), e)
		}
	case "for_statement", "for_in_clause":
		if l, r := n.Field("left"), n.Field("right"); l != nil && r != nil {
			t.assign(l, t.infer(r, e).elem(), e)
		}
	case "with_item":
		v := n.Field("value")
		if !v.Is("as_pattern") {
			return
		}
		if x, a := v.NamedChild(0), v.Field("alias"); x != nil && a != nil {
			target := a
			if c := a.NamedChild(0); c != nil {
				target = c
			}
			t.assign(target, t.infer(x, e).entered(), e)
		}
	}
}

func (t *infer) assign(l *node, v *ty, e *env) {
	switch l.Kind {
	case "identifier":
		// `x = None` or an untypeable reassignment should not forget what we
		// knew.
		if _, had := e.vars[l.Text()]; v != nil || !had {
			e.vars[l.Text()] = v
		}
	case "pattern_list", "tuple_pattern", "list_pattern":
		targets := l.Named()
		pairwise := v.is(tTuple) && len(v.parts) == len(targets)
		elem := v.elem()
		for i, x := range targets {
			if pairwise {
				t.assign(x, v.parts[i], e)
			} else {
				t.assign(x, elem, e)
			}
		}
	}
}

func (t *infer) bodyReturn(fn int) *ty {
	return t.guarded(question{'b', fn, ""}, nil, func() *ty {
		var b bindings
		t.bindAll(t.ix.funcs[fn].node.Field("body"), t.paramEnv(fn), &b)
		if len(b.yields) > 0 {
			return list(union(b.yields))
		}
		return union(b.returns)
	})
}

func (t *infer) returnTy(fn int) *ty {
	if v, ok := t.returns[fn]; ok {
		return v
	}
	v := t.guarded(question{'r', fn, ""}, nil, func() *ty {
		f := t.ix.funcs[fn]
		v := t.ann(f.node.Field("return_type"), f.file, &annotation{})
		vague := v == nil || v.is(tTypeVar) ||
			v.is(tExt) && (isRouterCtor(strings.TrimRight(v.text, "()")) || strings.Contains(v.text, "Any"))
		if vague {
			if b := t.bodyReturn(fn); b != nil {
				return b
			}
		}
		return v
	})
	t.returns[fn] = v
	return v
}

// ---- attributes

// dispatch finds the functions a method call may reach on an instance.
func (t *infer) dispatch(class int, exact bool, name string) *ty {
	base, hasBase := t.ix.findMethod(class, name)
	if exact && hasBase {
		return funcs(true, base)
	}
	var ids []int
	for _, d := range t.ix.descendants(class) {
		m, ok := t.ix.classes[d].methods[name]
		if ok && !t.ix.funcs[m].isAbstract && !slices.Contains(ids, m) {
			ids = append(ids, m)
		}
	}
	if hasBase && (len(ids) == 0 || !t.ix.funcs[base].isAbstract) {
		ids = slices.Insert(ids, 0, base)
	}
	if len(ids) == 0 {
		return nil
	}
	return funcs(len(ids) == 1, ids...)
}

func (t *infer) classAttr(class int, name string) *ty {
	key := member{class, name}
	if v, ok := t.attrs[key]; ok {
		return v
	}
	v := t.guarded(question{'c', class, name}, nil, func() *ty {
		for _, k := range t.ix.mro(class) {
			c := t.ix.classes[k]
			for _, a := range slices.Concat(c.attrs, c.selfAttrs) {
				if a.name != name {
					continue
				}
				e := fileEnv(c.file)
				if a.fn != none {
					e = t.paramEnv(a.fn)
					if a.value.Is("identifier") {
						if _, known := e.vars[a.value.Text()]; !known {
							e = t.fnEnv(a.fn)
						}
					}
				}
				v := t.infer(a.value, e)
				if a.ann != nil && !v.is(tStr) && !v.is(tRouter) {
					if x := t.ann(a.ann, c.file, &annotation{}); x != nil && !v.is(tInst) {
						v = x
					}
				}
				if v != nil {
					return v
				}
			}
		}
		return nil
	})
	t.attrs[key] = v
	return v
}

// attr is the type of `obj.name`.
func (t *infer) attr(obj *ty, name string) *ty {
	if obj == nil {
		return nil
	}
	switch obj.kind {
	case tModule:
		if m := obj.mod; m.kind == inFile {
			if v := t.nameTy(m.file, name); v != nil || t.ix.syms[m.file][name] != nil {
				return v
			}
		}
		return t.child(obj.mod, name)
	case tInst:
		if v := t.dispatch(obj.id, obj.certain, name); v != nil {
			if t.ix.funcs[v.ids[0]].isProperty {
				return t.returnTy(v.ids[0])
			}
			return v
		}
		return t.classAttr(obj.id, name)
	case tClass:
		c := t.ix.classes[obj.id]
		if m, ok := t.ix.findMethod(obj.id, name); ok {
			return funcs(true, m)
		}
		if name == "__table__" && c.table != "" {
			return &ty{kind: tTable, text: c.table}
		}
		if c.kind == ir.Enum {
			return inst(obj.id, true)
		}
		return t.classAttr(obj.id, name)
	case tExt:
		// Anything stashed on app.state is the app's own object.
		if len(obj.text) > 200 || name == "state" || strings.Contains(obj.text, ".state") {
			return nil
		}
		return ext(obj.text + "." + name)
	case tTable:
		if name == "c" || name == "columns" {
			return obj
		}
	case tUnion:
		return union(each(obj.parts, func(p *ty) *ty { return t.attr(p, name) }))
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

func (t *infer) inferAll(of []*node, e *env) []*ty {
	return each(of, func(n *node) *ty { return t.infer(n, e) })
}

func (t *infer) inferInner(n *node, e *env) *ty {
	switch n.Kind {
	case "identifier":
		if v, ok := e.vars[n.Text()]; ok {
			return v
		}
		return t.nameTy(e.file, n.Text())
	case "attribute":
		o, a := n.Field("object"), n.Field("attribute")
		if o == nil || a == nil {
			return nil
		}
		return t.attr(t.infer(o, e), a.Text())
	case "await", "parenthesized_expression", "as_pattern":
		return t.infer(n.NamedChild(0), e)
	case "call":
		return t.inferCall(n, e)
	case "string", "concatenated_string":
		return str(t.constStr(n, e))
	case "conditional_expression":
		var v []*ty
		for i, x := range n.Named() {
			if i == 0 || i == 2 {
				v = append(v, t.infer(x, e))
			}
		}
		return union(v)
	case "boolean_operator":
		return union([]*ty{t.infer(n.Field("left"), e), t.infer(n.Field("right"), e)})
	case "binary_operator":
		l, r := t.infer(n.Field("left"), e), t.infer(n.Field("right"), e)
		if l.is(tStr) && r.is(tStr) {
			return str(l.text + r.text)
		}
		return l
	case "list", "set":
		return list(union(t.inferAll(few(n.Named()), e)))
	case "tuple", "expression_list":
		return tuple(t.inferAll(few(n.Named()), e))
	case "list_comprehension", "set_comprehension", "generator_expression":
		e = e.clone()
		for _, c := range n.Named() {
			t.bind(c, e)
		}
		return list(t.infer(n.Field("body"), e))
	case "named_expression":
		return t.infer(n.Field("value"), e)
	case "subscript":
		v := t.infer(n.Field("value"), e)
		switch {
		case v.is(tList):
			return v.parts[0]
		case v.is(tClass):
			return v
		case v.is(tTuple):
			return union(v.parts)
		case v.is(tExt) && len(v.text) < 200:
			// Mongo-style `client["db"]["users"]` reads like attributes.
			return ext(v.text + "." + t.keyed(n.Field("subscript"), e))
		}
	}
	return nil
}

// few keeps long literals from taking forever.
func few(of []*node) []*node { return of[:min(len(of), 20)] }

// keyed is a string used the way an attribute name would be.
func (t *infer) keyed(n *node, e *env) string {
	return strings.ReplaceAll(t.constStr(n, e), ".", "·")
}

func (t *infer) inferCall(n *node, e *env) *ty {
	f := n.Field("function")
	if f == nil {
		return nil
	}
	ft := t.infer(f, e)
	a := args(n)
	var arg *node
	if len(a) > 0 {
		arg = a[0]
	}
	if ft != nil {
		switch ft.kind {
		case tFunc:
			v := union(each(ft.ids[:min(len(ft.ids), 4)], t.returnTy))
			if t.ix.funcs[ft.ids[0]].isProperty {
				return nil
			}
			return v
		case tClass:
			if t.ix.hasExtBase(ft.id, isRouterCtor) {
				return &ty{kind: tRouter, id: e.file, call: n}
			}
			return inst(ft.id, true)
		case tInst:
			if m, ok := t.ix.findMethod(ft.id, "__call__"); ok {
				return t.returnTy(m)
			}
			return nil
		case tExt:
			return t.externalCall(ft.text, n, a, arg, e)
		}
	}
	o := f.Field("object")
	if o == nil {
		return nil
	}
	method := f.Field("attribute").Text()
	obj := t.infer(o, e)
	if obj == nil {
		switch v := t.infer(arg, e); {
		case v.is(tQuery):
			return query(v.id)
		case v.is(tClass) && t.ix.classes[v.id].table != "":
			switch method {
			case "query":
				return query(v.id)
			case "get":
				return inst(v.id, false)
			}
		}
		return nil
	}
	switch obj.kind {
	case tInst:
		if oneOf(method, "copy", "model_copy", "__enter__", "__aenter__") {
			return inst(obj.id, false)
		}
	case tClass:
		if isValidator(method) {
			return inst(obj.id, true)
		}
	case tQuery:
		if obj.id != none {
			switch method {
			case "first", "one", "one_or_none", "scalar", "scalar_one", "scalar_one_or_none", "get", "fetchone":
				return inst(obj.id, false)
			case "all", "fetchall", "unique_all", "fetchmany":
				return list(inst(obj.id, false))
			}
		}
		return obj
	case tTable:
		if oneOf(method, "select", "insert", "update", "delete") {
			return query(none)
		}
	case tStr:
		if oneOf(method, "format", "strip", "lstrip", "rstrip", "replace") {
			return obj
		}
	}
	return nil
}

// externalCall is what calling something from outside the repo returns.
func (t *infer) externalCall(s string, n *node, a []*node, arg *node, e *env) *ty {
	if isRouterCtor(s) {
		return &ty{kind: tRouter, id: e.file, call: n}
	}
	last := lastSeg(s)
	if isSQLAlchemy(s) {
		switch last {
		case "select", "insert", "update", "delete", "query":
			for _, x := range a {
				if c, ok := t.ormClass(x, e); ok {
					return query(c)
				}
			}
			return query(none)
		case "Table":
			if v := t.infer(arg, e); v.is(tStr) {
				return &ty{kind: tTable, text: v.text}
			}
		case "get", "get_one", "merge":
			if c, ok := t.ormClass(arg, e); ok {
				return inst(c, false)
			}
		case "exec", "execute", "scalars", "stream", "stream_scalars":
			if v := t.infer(arg, e); v.is(tQuery) {
				return v
			}
		case "scalar":
			if v := t.infer(arg, e); v.is(tQuery) && v.id != none {
				return inst(v.id, false)
			}
		case "text":
			return t.infer(arg, e)
		}
	}
	base := strings.TrimSuffix(strings.TrimSuffix(s, last), ".")
	switch {
	case arg != nil && oneOf(last, "get_collection", "get_database", "collection"):
		return ext(base + "." + t.keyed(arg, e))
	case last == "get_default_database":
		return ext(base + ".default")
	case arg != nil && last == "Depends":
		return t.provided(arg, e)
	case arg != nil && last == "cast" && strings.HasPrefix(s, "typing"):
		return t.ann(arg, e.file, &annotation{})
	}
	return ext(s + "()")
}

// ormClass is the mapped class an expression such as `User` or `User.id`
// belongs to.
func (t *infer) ormClass(n *node, e *env) (int, bool) {
	if !n.Is("identifier", "attribute") {
		return none, false
	}
	if v := t.infer(n, e); v.is(tClass) && t.ix.classes[v.id].table != "" {
		return v.id, true
	}
	if n.Kind == "attribute" {
		return t.ormClass(n.Field("object"), e)
	}
	return none, false
}

// constStr is the text of a string expression, with anything dynamic left as
// `{expr}`.
func (t *infer) constStr(n *node, e *env) string {
	if n == nil {
		return ""
	}
	switch n.Kind {
	case "string":
		var out strings.Builder
		for _, part := range n.Children {
			switch part.Kind {
			case "string_content":
				out.WriteString(part.Text())
			case "interpolation":
				out.WriteString(t.constStr(part.NamedChild(0), e))
			}
		}
		return out.String()
	case "concatenated_string":
		var out strings.Builder
		for _, c := range n.Named() {
			out.WriteString(t.constStr(c, e))
		}
		return out.String()
	case "parenthesized_expression":
		return t.constStr(n.NamedChild(0), e)
	case "integer", "float":
		return n.Text()
	case "identifier", "attribute", "binary_operator", "call":
		if v := t.infer(n, e); v.is(tStr) {
			return v.text
		}
	}
	return "{" + strings.Join(strings.Fields(n.Text()), " ") + "}"
}

// tablesOfGeneric lists the tables a generic repository class may be bound to,
// from its subclasses' type arguments: `class UserRepo(BaseRepo[User])`.
func (t *infer) tablesOfGeneric(class int) []string {
	if out, ok := t.genericTables[class]; ok {
		return out
	}
	var out []string
	for _, k := range append([]int{class}, t.ix.descendants(class)...) {
		c := t.ix.classes[k]
		for _, b := range c.bases {
			if !b.Is("subscript", "generic_type") {
				continue
			}
			for i, x := range b.Named() {
				if i == 0 {
					continue
				}
				if m, ok := t.ormClass(x, fileEnv(c.file)); ok {
					if table := t.ix.classes[m].table; !slices.Contains(out, table) {
						out = append(out, table)
					}
				}
			}
		}
	}
	t.genericTables[class] = out
	return out
}

func isSQLAlchemy(s string) bool {
	return strings.HasPrefix(s, "sqlalchemy") || strings.HasPrefix(s, "sqlmodel") ||
		strings.HasPrefix(s, "flask_sqlalchemy")
}

func isValidator(m string) bool {
	return oneOf(m, "model_validate", "model_validate_json", "model_construct", "parse_obj", "parse_raw",
		"from_orm", "construct")
}
