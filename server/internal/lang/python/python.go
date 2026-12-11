// Package python reads Python: FastAPI routes; SQLAlchemy/SQLModel, raw SQL
// drivers, PyMongo/Motor and redis-py.
package python

import (
	"slices"
	"strings"

	grammar "github.com/tree-sitter/tree-sitter-python/bindings/go"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/facts"
	"github.com/rafael-aba/code-visualizer/server/internal/project"
	"github.com/rafael-aba/code-visualizer/server/internal/syntax"
)

// router is an app or router, by where it is constructed. No call means one
// passed in as a parameter: we cannot tell which.
type router struct {
	file int
	call *node
}

// include is a router mounted on another.
type include struct {
	parent, child router
	prefix        string
	deps          []dependency
}

type route struct {
	router   router
	methods  []string
	path     string
	fn       int
	response *node
	// file the response is named in
	file int
	deps []dependency
}

// mount is a way to reach a router.
type mount struct {
	prefix string
	deps   []dependency
}

type analyzer struct {
	*infer
	includes  []include
	routes    []route
	functions []*ir.Function
	mongoUsed bool
	// services holds the service of each file.
	services []string
	// calls holds every call to each function.
	calls map[int][]call
}

// call is a call, and the function it is in (or none).
type call struct {
	file, fn int
	node     *node
}

// Analyze adds a project's Python code to the program.
func Analyze(p *project.Project, out *ir.Program) {
	a := &analyzer{calls: map[int][]call{}}
	var files []*file
	var srcs []string
	for _, path := range p.Paths {
		name, isPython := strings.CutSuffix(path, ".py")
		if !isPython || project.IsTest(path) {
			continue
		}
		f := &file{path: path, src: p.Source(path), parts: strings.Split(name, "/")}
		if n := len(f.parts) - 1; f.parts[n] == "__init__" {
			f.isInit = true
			f.parts = f.parts[:n]
		}
		files = append(files, f)
		srcs = append(srcs, f.src)
		a.services = append(a.services, p.ServiceOf(path))
		a.mongoUsed = a.mongoUsed || strings.Contains(f.src, "pymongo") ||
			strings.Contains(f.src, "motor.motor_asyncio")
	}
	if len(files) == 0 {
		return
	}
	for i, root := range syntax.NewLanguage(grammar.Language()).Parse(srcs) {
		files[i].root = root
	}
	ix := newIndex(files)
	link(ix)
	a.infer = newInfer(ix)
	a.run(out)
	facts.Engines(a.services, p, out)
}

// link connects classes to their bases and works out what each class is.
func link(ix *index) {
	t := newInfer(ix)
	type bases struct {
		ids []int
		ext []string
	}
	var found []bases
	for _, c := range ix.classes {
		var of bases
		for _, b := range c.bases {
			switch v := t.infer(b, fileEnv(c.file)); {
			case v.is(tClass):
				of.ids = append(of.ids, v.id)
			case v.is(tExt):
				of.ext = append(of.ext, v.text)
			default:
				of.ext = append(of.ext, b.Text())
			}
		}
		found = append(found, of)
	}
	for i, of := range found {
		for _, b := range of.ids {
			if b != i {
				ix.classes[b].subclasses = append(ix.classes[b].subclasses, i)
			}
		}
		ix.classes[i].baseIDs, ix.classes[i].extBases = of.ids, of.ext
	}

	// Structural typing: anything with all of a Protocol's methods implements it.
	isProtocol := func(c *class) bool {
		return slices.ContainsFunc(c.extBases, func(b string) bool { return strings.Contains(b, "Protocol") })
	}
	implements := func(i int, p *class) bool {
		for name := range p.methods {
			if _, ok := ix.findMethod(i, name); !ok {
				return false
			}
		}
		return true
	}
	for p, protocol := range ix.classes {
		if len(protocol.methods) == 0 || !isProtocol(protocol) {
			continue
		}
		for i, c := range ix.classes {
			if i != p && !isProtocol(c) && !slices.Contains(protocol.subclasses, i) && implements(i, protocol) {
				protocol.subclasses = append(protocol.subclasses, i)
			}
		}
	}

	for i, c := range ix.classes {
		c.table = tableName(ix, i)
		dataclass := slices.ContainsFunc(c.decorators, func(d *node) bool {
			return strings.Contains(d.Text(), "dataclass")
		})
		switch {
		case ix.hasExtBase(i, func(b string) bool {
			return oneOf(lastSeg(b), "Enum", "StrEnum", "IntEnum", "Flag", "IntFlag")
		}):
			c.kind = ir.Enum
		case c.table != "" || dataclass || ix.hasExtBase(i, func(b string) bool {
			return oneOf(lastSeg(b), "BaseModel", "SQLModel", "TypedDict", "NamedTuple")
		}):
			c.kind = ir.Model
		}
	}
}

func tableName(ix *index, i int) string {
	c := ix.classes[i]
	mapped, abstract := false, false
	for _, a := range c.attrs {
		if a.name == "__tablename__" && a.value.Is("string") {
			return strings.Trim(a.value.Text(), `"'`)
		}
		ctor, _, _ := strings.Cut(a.value.Text(), "(")
		mapped = mapped || oneOf(lastSeg(ctor), "Column", "mapped_column")
		abstract = abstract || a.name == "__abstract__"
	}
	for _, k := range c.keywords {
		if k.name == "table" && k.value.Text() == "True" {
			return strings.ToLower(c.name)
		}
	}
	if mapped && !abstract && len(c.baseIDs) > 0 && ix.hasExtBase(i, isSQLAlchemy) {
		return strings.ToLower(c.name)
	}
	return ""
}

// isFramework: parameters FastAPI and Starlette supply, rather than the caller.
func isFramework(s string) bool {
	return (strings.HasPrefix(s, "fastapi") || strings.HasPrefix(s, "starlette")) &&
		oneOf(lastSeg(s), "Request()", "Response()", "BackgroundTasks()", "WebSocket()", "HTTPConnection()")
}

func (a *analyzer) run(out *ir.Program) {
	// Module level: only interesting for router wiring.
	for i, f := range a.ix.files {
		a.walk(f.root, fileEnv(i), &facts.Facts{})
	}
	for i := range a.ix.funcs {
		a.routesOf(i)
		a.functions = append(a.functions, a.function(i))
	}
	facts.FollowAddresses(a.functions, a.sites)
	out.Functions = append(out.Functions, a.functions...)
	for i := range a.ix.classes {
		out.Classes = append(out.Classes, a.class(i))
	}
	a.endpoints(out)
}

func (a *analyzer) typeRef(n *node, file int) (ir.TypeRef, *annotation) {
	info := &annotation{}
	a.ann(n, file, info)
	r := ir.TypeRef{Text: n.Snippet()}
	for _, c := range info.models {
		r.Models = append(r.Models, a.ix.classes[c].id)
	}
	return r, info
}

// ---- functions

func (a *analyzer) function(i int) *ir.Function {
	f := a.ix.funcs[i]
	var did facts.Facts
	e := a.paramEnv(i)
	out := &ir.Function{
		ID:      f.id,
		Label:   f.name,
		File:    a.ix.files[f.file].path,
		Line:    f.node.Line(),
		EndLine: f.node.EndLine(),
		Service: a.services[f.file],
	}
	if f.class != none {
		out.Label = a.ix.classes[f.class].name + "." + f.name
	}
	// Of the definition together with its decorators.
	whole := f.node
	if whole.Parent.Is("decorated_definition") {
		whole = whole.Parent
	}
	out.Hash = ir.Fingerprint(whole.Text())

	for k, p := range f.params {
		if k == 0 && f.class != none && !f.isStatic || p.name == "*" || p.name == "/" {
			continue
		}
		var ty ir.TypeRef
		if p.ann != nil {
			r, info := a.typeRef(p.ann, f.file)
			for _, d := range info.depends {
				a.depend(d, p.ann.Line(), &did)
			}
			ty = r
		}
		deflt := ""
		if p.deflt != nil {
			deflt = p.deflt.Snippet()
			if isDependsCall(p.deflt) {
				target := dependsArg(p.deflt)
				if target == nil {
					target = p.ann
				}
				if target != nil {
					a.depend(dependency{target, f.file}, p.deflt.Line(), &did)
				}
			}
		}
		out.Params = append(out.Params, ir.Param{Name: p.name, Type: ty, Default: deflt})
	}

	if r := f.node.Field("return_type"); r != nil {
		out.Returns, _ = a.typeRef(r, f.file)
	} else {
		out.Returns = a.workedOut(a.returnTy(i))
	}

	// A repo decorator wraps the function, so its code runs too.
	for _, d := range f.decorators {
		x := d
		if d.Kind == "call" {
			x = d.Field("function")
		}
		if x == nil || strings.Contains(x.Text(), ".setter") {
			continue
		}
		if v := a.infer.infer(x, fileEnv(f.file)); v.is(tFunc) {
			for _, id := range v.ids {
				if id != i && !a.ix.funcs[id].isProperty {
					a.callEdge(&did, id, true, d.Line(), d.Snippet())
				}
			}
		}
	}
	a.walk(f.node.Field("body"), e, &did)
	out.Calls, out.DB, out.HTTP = did.Calls, did.DB, did.HTTP
	return out
}

// workedOut says what an unannotated function returns, if it is something.
func (a *analyzer) workedOut(ty *ty) ir.TypeRef {
	var out ir.TypeRef
	for _, v := range ty.variants() {
		var name string
		switch {
		case v.is(tInst):
			name = a.ix.classes[v.id].name
		case v.is(tList) && v.parts[0].is(tInst):
			v = v.parts[0]
			name = "list[" + a.ix.classes[v.id].name + "]"
		default:
			continue
		}
		if out.Text != "" {
			out.Text += " | "
		}
		out.Text += name
		out.Models = append(out.Models, a.ix.classes[v.id].id)
	}
	return out
}

func (a *analyzer) callEdge(out *facts.Facts, id int, certain bool, line int, text string) {
	out.Calls = append(out.Calls, ir.Call{Target: a.ix.funcs[id].id, Certain: certain, Line: line, Text: text})
}

// depend handles `Depends(x)`: FastAPI calls x before the function runs.
func (a *analyzer) depend(d dependency, line int, out *facts.Facts) {
	e := fileEnv(d.file)
	a.invoke(a.infer.infer(d.node, e), true, line, "Depends("+d.node.Snippet()+")", out)
	// Depends(make_dep(...)) runs the factory as well
	a.walk(d.node, e, out)
}

// invoke records a call to whatever `t` is.
func (a *analyzer) invoke(t *ty, certain bool, line int, text string, out *facts.Facts) {
	if t == nil {
		return
	}
	switch t.kind {
	case tFunc:
		for _, id := range t.ids {
			a.callEdge(out, id, certain && t.certain, line, text)
		}
	case tClass:
		for _, init := range []string{"__init__", "__post_init__"} {
			if m, ok := a.ix.findMethod(t.id, init); ok {
				a.callEdge(out, m, certain, line, text)
			}
		}
	case tInst:
		a.invoke(a.dispatch(t.id, t.certain, "__call__"), certain, line, text, out)
	case tUnion:
		callable := 0
		for _, p := range t.parts {
			if p.is(tFunc) || p.is(tClass) || p.is(tInst) {
				callable++
			}
		}
		for _, p := range t.parts {
			a.invoke(p, certain && callable < 2, line, text, out)
		}
	}
}

func (a *analyzer) walk(n *node, e *env, out *facts.Facts) {
	if n == nil {
		return
	}
	switch n.Kind {
	case "function_definition", "class_definition", "decorated_definition":
		return
	case "list_comprehension", "set_comprehension", "dictionary_comprehension", "generator_expression":
		// The bindings come after the body in the source but before it in scope.
		inner := e.clone()
		var rest []*node
		for _, c := range n.Named() {
			if c.Is("for_in_clause", "if_clause") {
				a.walk(c, inner, out)
			} else {
				rest = append(rest, c)
			}
		}
		for _, c := range rest {
			a.walk(c, inner, out)
		}
		return
	case "call":
		a.call(n, e, out)
	case "attribute":
		if !(n.Parent.Is("call") && n.Parent.Field("function") == n) {
			a.property(n, e, out)
			a.reference(n, e, out)
		}
	case "identifier":
		a.reference(n, e, out)
	}
	// Bind after visiting the right-hand side, before visiting the body.
	if n.Kind == "for_statement" {
		a.walk(n.Field("right"), e, out)
		a.bind(n, e)
		a.walk(n.Field("body"), e, out)
		a.walk(n.Field("alternative"), e, out)
		return
	}
	for _, c := range n.Named() {
		a.walk(c, e, out)
	}
	a.bind(n, e)
}

// reference handles a function passed around as a value: handed to a
// background task, returned from a factory, picked by a conditional. Assume it
// gets called.
func (a *analyzer) reference(n *node, e *env, out *facts.Facts) {
	p := n.Parent
	if p == nil {
		return
	}
	isValue := false
	switch p.Kind {
	case "return_statement", "conditional_expression", "list", "tuple":
		isValue = true
	case "argument_list":
		// Depends(f) is handled as a dependency
		f := p.Parent.Field("function")
		isValue = f == nil || !isDepends(f.Text())
	case "keyword_argument", "pair":
		isValue = p.Field("value") == n
	case "assignment":
		isValue = p.Field("right") == n
	}
	if !isValue {
		return
	}
	if t := a.infer.infer(n, e); t.is(tFunc) && !a.ix.funcs[t.ids[0]].isProperty {
		for _, id := range t.ids {
			a.callEdge(out, id, t.certain, n.Line(), p.Snippet())
		}
	}
}

func (a *analyzer) property(n *node, e *env, out *facts.Facts) {
	o, name := n.Field("object"), n.Field("attribute")
	if o == nil || name == nil {
		return
	}
	obj := a.infer.infer(o, e)
	if !obj.is(tInst) {
		return
	}
	t := a.dispatch(obj.id, obj.certain, name.Text())
	if t == nil || !a.ix.funcs[t.ids[0]].isProperty {
		return
	}
	for _, id := range t.ids {
		a.callEdge(out, id, t.certain, n.Line(), n.Snippet())
	}
}

func (a *analyzer) call(n *node, e *env, out *facts.Facts) {
	f := n.Field("function")
	if f == nil {
		return
	}
	ft := a.infer.infer(f, e)
	method := f.Field("attribute").Text()
	recv := a.infer.infer(f.Field("object"), e)
	line, text := n.Line(), n.Snippet()

	a.invoke(ft, true, line, text, out)
	for _, v := range ft.variants() {
		if v.is(tFunc) {
			for _, id := range v.ids {
				a.calls[id] = append(a.calls[id], call{e.file, e.fn, n})
			}
		}
	}
	a.wire(n, method, recv, e)
	a.dataAccess(n, f, method, ft, recv, e, out)

	// Nothing known about the receiver: match on the method name alone.
	if ft != nil || recv != nil || len(method) < 5 || method != "create" && syntax.Generic(method) {
		return
	}
	var ids []int
	for _, i := range a.ix.methodsByName[method] {
		g := a.ix.funcs[i]
		if !g.isAbstract && !g.isProperty && a.services[g.file] == a.services[e.file] {
			ids = append(ids, i)
		}
	}
	if len(ids) <= 4 {
		for _, id := range ids {
			a.callEdge(out, id, false, line, text)
		}
	}
}

// sites lists the calls to a function.
func (a *analyzer) sites(fn int) []facts.Site {
	var out []facts.Site
	for _, c := range a.calls[fn] {
		out = append(out, facts.Site{Fn: c.fn, Arg: func(i int, name string) string {
			x := keywordArg(c.node, name)
			if pos := args(c.node); x == nil && i < len(pos) && !pos[i].Is("keyword_argument", "list_splat", "dictionary_splat") {
				x = pos[i]
			}
			e := fileEnv(c.file)
			if c.fn != none {
				e = a.fnEnv(c.fn)
			}
			return a.constStr(x, e)
		}})
	}
	return out
}

// ---- routes

func routers(t *ty, file int) []router {
	var out []router
	for _, v := range t.variants() {
		if v.is(tList) && v.parts[0].is(tRouter) {
			v = v.parts[0]
		}
		switch {
		case v.is(tRouter):
			out = append(out, router{v.id, v.call})
		case v.is(tExt) && isRouterCtor(strings.TrimRight(v.text, "()")):
			out = append(out, router{file: file})
		}
	}
	return out
}

// depList holds the x of every `Depends(x)` in a `dependencies=[...]` argument.
func depList(call *node, file int) []dependency {
	var out []dependency
	for _, c := range keywordArg(call, "dependencies").Named() {
		if c.Kind != "call" {
			continue
		}
		if x := dependsArg(c); x != nil {
			out = append(out, dependency{x, file})
		}
	}
	return out
}

// wire records routers being mounted and routes being added by a call.
func (a *analyzer) wire(n *node, method string, recv *ty, e *env) {
	if !oneOf(method, "include_router", "mount", "add_api_route") {
		return
	}
	parents := routers(recv, e.file)
	if len(parents) == 0 {
		return
	}
	var pos []*node
	for _, x := range args(n) {
		if x.Kind != "keyword_argument" {
			pos = append(pos, x)
		}
	}
	arg := func(i int, name string) *node {
		if i < len(pos) {
			return pos[i]
		}
		return keywordArg(n, name)
	}
	mount := func(child, prefix *node, deps []dependency) {
		for _, c := range routers(a.infer.infer(child, e), e.file) {
			for _, p := range parents {
				a.includes = append(a.includes, include{p, c, a.constStr(prefix, e), deps})
			}
		}
	}
	switch method {
	case "include_router":
		if c := arg(0, "router"); c != nil {
			mount(c, keywordArg(n, "prefix"), depList(n, e.file))
		}
	case "mount":
		if p, c := arg(0, "path"), arg(1, "app"); p != nil && c != nil {
			mount(c, p, nil)
		}
	case "add_api_route":
		p, h := arg(0, "path"), arg(1, "endpoint")
		if p == nil || h == nil {
			return
		}
		if f := a.infer.infer(h, e); f.is(tFunc) {
			for _, r := range parents {
				a.routes = append(a.routes, a.route(n, e, r, "get", p, f.ids[0]))
			}
		}
	}
}

func (a *analyzer) route(call *node, e *env, r router, verb string, path *node, fn int) route {
	out := route{router: r, path: a.constStr(path, e), fn: fn, file: e.file, deps: depList(call, e.file)}
	if l := keywordArg(call, "methods"); l != nil {
		for _, m := range l.Named() {
			out.methods = append(out.methods, strings.ToUpper(a.constStr(m, e)))
		}
	} else {
		out.methods = []string{strings.ToUpper(verb)}
	}
	if m := keywordArg(call, "response_model"); m != nil && m.Kind != "none" {
		out.response = m
	}
	return out
}

// routesOf records the route decorators on one function.
func (a *analyzer) routesOf(i int) {
	f := a.ix.funcs[i]
	if len(f.decorators) == 0 {
		return
	}
	e := fileEnv(f.file)
	if f.parent != none {
		e = a.fnEnv(f.parent).clone()
		e.file = f.file
	}
	for _, d := range f.decorators {
		x := d.Field("function")
		o, name := x.Field("object"), x.Field("attribute")
		if d.Kind != "call" || o == nil || name == nil {
			continue
		}
		verb := name.Text()
		switch verb {
		case "get", "post", "put", "patch", "delete", "head", "options", "trace":
		case "api_route":
			verb = "get"
		default:
			continue
		}
		path := firstArg(d)
		if path == nil {
			path = keywordArg(d, "path")
		}
		for _, r := range routers(a.infer.infer(o, e), f.file) {
			a.routes = append(a.routes, a.route(d, e, r, verb, path, i))
		}
	}
}

func (a *analyzer) routerPrefix(r router) string {
	if lastSeg(r.call.Field("function").Text()) == "FastAPI" {
		return ""
	}
	return a.constStr(keywordArg(r.call, "prefix"), fileEnv(r.file))
}

// mounts finds every way to reach a router.
func (a *analyzer) mounts(r router, seen map[router]bool) []mount {
	if seen[r] {
		return nil
	}
	seen[r] = true
	defer delete(seen, r)
	own := mount{a.routerPrefix(r), depList(r.call, r.file)}
	var out []mount
	for _, i := range a.includes {
		if i.child != r {
			continue
		}
		for _, base := range a.mounts(i.parent, seen) {
			out = append(out, mount{
				base.prefix + i.prefix + own.prefix,
				slices.Concat(base.deps, i.deps, own.deps),
			})
		}
	}
	if len(out) == 0 {
		return []mount{own}
	}
	return out
}

// contract is what a route's caller sends, and what it gets back.
func (a *analyzer) contract(r route) ([]ir.Param, []ir.TypeRef) {
	f := a.ix.funcs[r.fn]
	// Depends(SomeModel) is a form or a set of query parameters.
	isInput := func(d dependency) bool {
		v := a.infer.infer(unwrapType(d.node), fileEnv(d.file))
		return v.is(tClass) && a.ix.classes[v.id].kind == ir.Model ||
			v.is(tExt) && strings.Contains(v.text, "RequestForm")
	}
	var request []ir.Param
	for i, p := range f.params {
		var info annotation
		ty := a.ann(p.ann, f.file, &info)
		var dep dependency
		if len(info.depends) > 0 {
			dep = info.depends[0]
		} else if isDependsCall(p.deflt) {
			dep = dependency{dependsArg(p.deflt), f.file}
			if dep.node == nil {
				dep.node = p.ann
			}
		}
		// FastAPI fills these in itself.
		injected := dep.node != nil && !isInput(dep) || strings.HasPrefix(p.name, "*") ||
			oneOf(p.name, "self", "cls", "/") || ty.is(tExt) && isFramework(ty.text)
		if injected || i == 0 && f.class != none && !f.isStatic {
			continue
		}
		sent := ir.Param{Name: p.name}
		if p.ann != nil {
			sent.Type, _ = a.typeRef(p.ann, f.file)
		}
		if p.deflt != nil {
			sent.Default = p.deflt.Snippet()
		}
		request = append(request, sent)
	}
	var response []ir.TypeRef
	if r.response != nil {
		t, _ := a.typeRef(r.response, r.file)
		response = append(response, t)
	} else if t := a.functions[r.fn].Returns; t.Text != "" && t.Text != "None" {
		response = append(response, t)
	}
	return request, response
}

func (a *analyzer) endpoints(out *ir.Program) {
	type key struct {
		method, path string
		fn           int
	}
	cache, seen := map[router][]mount{}, map[key]bool{}
	for _, r := range a.routes {
		mounts, ok := cache[r.router]
		if !ok {
			mounts = a.mounts(r.router, map[router]bool{})
			cache[r.router] = mounts
		}
		f := a.ix.funcs[r.fn]
		for _, m := range mounts {
			path := m.prefix + r.path
			if path == "" {
				path = "/"
			}
			var did facts.Facts
			for _, d := range slices.Concat(m.deps, r.deps) {
				a.depend(d, d.node.Line(), &did)
			}
			for _, method := range r.methods {
				k := key{method, path, r.fn}
				if seen[k] {
					continue
				}
				seen[k] = true
				request, response := a.contract(r)
				out.Endpoints = append(out.Endpoints, &ir.Endpoint{
					Method: method, Path: path, Handler: f.id, Service: a.services[f.file],
					Request: request, Response: response, ExtraCalls: did.Calls,
				})
			}
		}
	}
}

// ---- classes

func (a *analyzer) class(i int) *ir.Class {
	c := a.ix.classes[i]
	out := &ir.Class{
		ID: c.id, Name: c.name, Kind: c.kind, File: a.ix.files[c.file].path, Line: c.node.Line(),
		Service: a.services[c.file], Table: c.table,
	}
	for _, k := range slices.Backward(a.ix.mro(i)) {
		k := a.ix.classes[k]
		for _, at := range slices.Concat(k.attrs, k.selfAttrs) {
			if strings.HasPrefix(at.name, "__") || oneOf(at.name, "model_config", "metadata") {
				continue
			}
			field := ir.Field{Name: at.name, Type: a.fieldType(i, k, at)}
			p := slices.IndexFunc(out.Fields, func(f ir.Field) bool { return f.Name == field.Name })
			if p < 0 {
				out.Fields = append(out.Fields, field)
			} else {
				out.Fields[p] = field
			}
		}
	}
	return out
}

// fieldType is the type of an attribute that class i has from k.
func (a *analyzer) fieldType(i int, k *class, at attr) ir.TypeRef {
	switch {
	case at.ann != nil:
		r, _ := a.typeRef(at.ann, k.file)
		return r
	case at.value != nil && a.ix.classes[i].kind == ir.Enum:
		return ir.TypeRef{Text: at.value.Snippet()}
	case at.fn == none && at.value.Is("call"):
		// Column(Integer, ...) -> Integer; relationship(...) -> itself
		if oneOf(lastSeg(at.value.Field("function").Text()), "Column", "mapped_column") {
			for _, x := range args(at.value) {
				if !x.Is("keyword_argument", "string") {
					return ir.TypeRef{Text: x.Snippet()}
				}
			}
		}
		return ir.TypeRef{Text: at.value.Snippet()}
	}
	if v := a.classAttr(i, at.name); v.is(tInst) {
		c := a.ix.classes[v.id]
		return ir.TypeRef{Text: c.name, Models: []string{c.id}}
	}
	return ir.TypeRef{}
}
