// Package csharp reads C#: ASP.NET controllers; Entity Framework Core, Dapper,
// ADO.NET and the MongoDB driver.
package csharp

import (
	"regexp"
	"slices"
	"strings"

	grammar "github.com/tree-sitter/tree-sitter-c-sharp/bindings/go"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/facts"
	"github.com/rafael-aba/code-visualizer/server/internal/project"
	"github.com/rafael-aba/code-visualizer/server/internal/sqltext"
	"github.com/rafael-aba/code-visualizer/server/internal/syntax"
)

type analyzer struct {
	*infer
	// services holds the service of each file.
	services []string
	// tables holds the table of each entity type.
	tables map[int]string
	// dbSets holds the names of properties that are DbSets.
	dbSets map[string]bool
	// procedures holds stored procedures defined in the repo's .sql files, and
	// what they touch.
	procedures map[string][]sqltext.Use
	// baseURLs holds the base address registered for a typed HttpClient.
	baseURLs map[int]string
	// calls holds every call to each function.
	calls map[int][]call
}

// call is a call of a method, and the function it is in.
type call struct {
	fn     int
	node   *node
	method *ty
}

// Analyze adds a project's C# code to the program.
func Analyze(p *project.Project, out *ir.Program) {
	var files []*file
	var srcs, services []string
	for _, path := range p.Paths {
		generated := slices.ContainsFunc([]string{".Designer.cs", ".g.cs", "ModelSnapshot.cs", ".generated.cs"},
			func(s string) bool { return strings.HasSuffix(path, s) })
		if !strings.HasSuffix(path, ".cs") || project.IsTest(path) || generated {
			continue
		}
		// without any byte order mark
		src := strings.TrimLeft(p.Source(path), "\ufeff")
		files = append(files, &file{path: path, src: src})
		srcs = append(srcs, src)
		services = append(services, p.ServiceOf(path))
	}
	if len(files) == 0 {
		return
	}
	for i, root := range syntax.NewLanguage(grammar.Language()).Parse(srcs) {
		files[i].root = root
	}
	a := &analyzer{
		infer: newInfer(newIndex(files)), services: services, tables: map[int]string{},
		dbSets: map[string]bool{}, procedures: procedures(p), baseURLs: map[int]string{},
		calls: map[int][]call{},
	}
	a.entities()
	for i, f := range files {
		if strings.Contains(f.src, "AddHttpClient") {
			a.findBaseURLs(i, f.root)
		}
	}
	a.run(out)
	facts.Engines(services, p, out)
}

// entities works out which table each entity lives in: `ToTable`, then
// `[Table]`, then the name of its DbSet.
func (a *analyzer) entities() {
	for id, info := range a.ix.types {
		isContext := a.isA(id, dbContexts...)
		for _, m := range info.members {
			v := a.typ(m.file, id, m.typ)
			if !v.is(tExt) || v.name != "DbSet" {
				continue
			}
			a.dbSets[m.name] = true
			if isContext && len(v.args) > 0 && v.args[0].is(tNamed) && a.tables[v.args[0].id] == "" {
				a.tables[v.args[0].id] = m.name
			}
		}
	}
	for id, info := range a.ix.types {
		for _, at := range info.attrs {
			if args := attrArgs(at.node); attrName(at.node) == "Table" && len(args) > 0 {
				if v := a.infer.infer(args[0].value, newEnv(at.file, none)); v.is(tStr) {
					a.tables[id] = v.name
				}
			}
		}
	}
	for i, f := range a.ix.files {
		if strings.Contains(f.src, "ToTable") {
			a.toTables(i, f.root)
		}
	}
}

func (a *analyzer) toTables(file int, n *node) {
	f := n.Field("function")
	if v := firstValue(n); n.Kind == "invocation_expression" && f.Field("name").Text() == "ToTable" && v != nil {
		class := a.classAt(n)
		isEntity := func(x *node) bool { return x.Is("generic_name") && simpleName(x) == "Entity" }
		// modelBuilder.Entity<User>().ToTable("x"), or inside Entity<User>(b => ...)
		entity := f.Field("expression").FindFunc(isEntity)
		for p := n.Parent; p != nil && entity == nil; p = p.Parent {
			if x := p.Field("function").Field("name"); p.Kind == "invocation_expression" && isEntity(x) {
				entity = x
			}
		}
		var of *ty
		if args := typeArgs(entity); len(args) > 0 {
			of = a.typ(file, class, args[0])
		} else if class != none {
			// class UserConfiguration : IEntityTypeConfiguration<User>
			for _, b := range a.extBases(class, nil) {
				if b.name == "IEntityTypeConfiguration" {
					of = b.elem()
					break
				}
			}
		}
		if s := a.infer.infer(v, newEnv(file, class)); of.is(tNamed) && s.is(tStr) {
			a.tables[of.id] = s.name
		}
	}
	for _, c := range n.Named() {
		a.toTables(file, c)
	}
}

// findBaseURLs reads
// `AddHttpClient<ICatalog, Catalog>(c => c.BaseAddress = new Uri(...))`.
func (a *analyzer) findBaseURLs(file int, n *node) {
	x := n.Field("function").Field("name")
	if args := typeArgs(x); n.Kind == "invocation_expression" && simpleName(x) == "AddHttpClient" && len(args) > 0 {
		class := a.classAt(n)
		set := n.FindFunc(func(x *node) bool {
			return x.Kind == "assignment_expression" && strings.HasSuffix(x.Field("left").Text(), "BaseAddress")
		})
		client := a.typ(file, class, args[len(args)-1])
		if url := set.Field("right"); client.is(tNamed) && url != nil {
			if v := firstValue(url); v != nil {
				url = v
			}
			a.baseURLs[client.id] = a.string(url, newEnv(file, class))
		}
	}
	for _, c := range n.Named() {
		a.findBaseURLs(file, c)
	}
}

var createProcedure = regexp.MustCompile(
	`(?i)\bCREATE\s+(?:OR\s+(?:ALTER|REPLACE)\s+)?PROC(?:EDURE)?\s+([\w\[\].]+)`)

func procedures(p *project.Project) map[string][]sqltext.Use {
	out := map[string][]sqltext.Use{}
	for _, path := range p.Paths {
		if !strings.HasSuffix(path, ".sql") {
			continue
		}
		src := p.Source(path)
		found := createProcedure.FindAllStringSubmatchIndex(src, -1)
		for i, m := range found {
			end := len(src)
			if i+1 < len(found) {
				end = found[i+1][0]
			}
			name := procName(src[m[2]:m[3]])
			if _, known := out[name]; !known {
				out[name] = sqltext.Tables(src[m[1]:end])
			}
		}
	}
	return out
}

func (a *analyzer) run(out *ir.Program) {
	var functions []*ir.Function
	for i := range a.ix.funcs {
		functions = append(functions, a.function(i))
	}
	facts.FollowAddresses(functions, a.sites)
	a.dropTrivial(functions)
	out.Functions = append(out.Functions, functions...)
	for i := range a.ix.types {
		out.Classes = append(out.Classes, a.class(i))
	}
	everywhere := a.appWide()
	for _, r := range a.findRoutes() {
		f := a.ix.funcs[r.fn]
		e := &ir.Endpoint{
			Method: r.method, Path: r.path, Handler: f.id,
			Service: a.services[a.ix.types[r.controller].file],
		}
		e.Request, e.Response = a.contract(r.fn)
		for _, w := range everywhere {
			if w.service == e.Service {
				e.ExtraCalls = append(e.ExtraCalls, a.callTo(w.fn, w.at))
			}
		}
		attrs := a.classAttrs(r.controller)
		for _, x := range f.attrs {
			attrs = append(attrs, placed{f.file, x})
		}
		for _, x := range attrs {
			for _, id := range a.filterMethods(x.file, f.class, x.node) {
				e.ExtraCalls = append(e.ExtraCalls, a.callTo(id, x.node))
			}
		}
		out.Endpoints = append(out.Endpoints, e)
	}
}

func (a *analyzer) callTo(id int, at *node) ir.Call {
	return ir.Call{Target: a.ix.funcs[id].id, Certain: true, Line: at.Line(), Text: at.Snippet()}
}

// dropTrivial removes calls to property getters and constructors that call
// nothing themselves: they are not worth a block.
func (a *analyzer) dropTrivial(functions []*ir.Function) {
	dull := map[string]bool{}
	for _, f := range a.ix.funcs {
		dull[f.id] = f.role != method
	}
	for changed := true; changed; {
		changed = false
		for _, f := range functions {
			busy := len(f.DB)+len(f.HTTP) > 0 || slices.ContainsFunc(f.Calls, func(c ir.Call) bool {
				return !dull[c.Target] && c.Target != f.ID
			})
			if dull[f.ID] && busy {
				dull[f.ID] = false
				changed = true
			}
		}
	}
	for _, f := range functions {
		f.Calls = slices.DeleteFunc(f.Calls, func(c ir.Call) bool { return dull[c.Target] })
	}
}

func (a *analyzer) typeRef(file, class int, n *node) ir.TypeRef {
	var models []int
	a.typeWith(file, class, n, nil, &models)
	out := ir.TypeRef{Text: n.Snippet()}
	for _, id := range models {
		out.Models = append(out.Models, a.ix.types[id].id)
	}
	return out
}

// ---- functions

// declared is where something's name is.
func declared(n *node) *node {
	if x := n.Field("name"); x != nil {
		return x
	}
	return n
}

func (a *analyzer) function(i int) *ir.Function {
	f := a.ix.funcs[i]
	var did facts.Facts
	e := a.paramEnv(i)
	// the body, plus `: base(...)`; not the attributes
	for _, c := range f.node.Named() {
		switch c.Kind {
		case "accessor_list":
			for _, x := range c.Named() {
				if x.Field("name").Text() == "get" {
					a.walk(x.Field("body"), e, &did)
				}
			}
		case "block", "arrow_expression_clause", "constructor_initializer":
			a.walk(c, e, &did)
		}
	}
	out := &ir.Function{
		ID: f.id, Label: f.label, File: a.ix.files[f.file].path,
		Line: declared(f.node).Line(), EndLine: f.node.EndLine(),
		Hash: ir.Fingerprint(f.node.Text()), Service: a.services[f.file],
		Calls: did.Calls, DB: did.DB, HTTP: did.HTTP,
	}
	for _, p := range f.params {
		out.Params = append(out.Params, a.sent(f, p))
	}
	if f.ret != nil {
		out.Returns = a.typeRef(f.file, f.class, f.ret)
	}
	return out
}

func (a *analyzer) sent(f *function, p param) ir.Param {
	out := ir.Param{Name: p.name}
	if p.typ != nil {
		out.Type = a.typeRef(f.file, f.class, p.typ)
	}
	if p.deflt != nil {
		out.Default = p.deflt.Snippet()
	}
	return out
}

func (a *analyzer) callEdge(out *facts.Facts, id int, certain bool, n *node) {
	out.Call(a.ix.funcs[id].id, certain, n)
}

func (a *analyzer) walk(n *node, e *env, out *facts.Facts) {
	if n == nil {
		return
	}
	all := func(but *node) {
		for _, c := range n.Named() {
			if c != but {
				a.walk(c, e, out)
			}
		}
	}
	switch n.Kind {
	case "typeof_expression", "attribute_list":
	case "invocation_expression":
		a.invocation(n, e, out)
	case "lambda_expression":
		inner := e.clone()
		a.lambdaParams(n, nil, inner)
		a.walk(n.Field("body"), inner, out)
	case "object_creation_expression":
		v := a.infer.infer(n, e)
		a.construct(n, v, e, out)
		a.creation(n, v, e, out)
		all(n.Field("type"))
	case "cast_expression":
		all(n.Field("type"))
	case "member_access_expression":
		a.value(n, e, out)
		a.dbSet(n, e, out)
		// a.b: only `a` is an expression of its own
		a.walk(n.Field("expression"), e, out)
	// Bind a clause before the body it scopes over.
	case "foreach_statement":
		a.walk(n.Field("right"), e, out)
		a.bind(n, e)
		a.walk(n.Field("body"), e, out)
	case "variable_declaration":
		for _, v := range n.Named() {
			if v.Kind != "variable_declarator" {
				continue
			}
			for _, c := range v.Named() {
				if c != v.Field("name") {
					a.walk(c, e, out)
				}
			}
		}
		a.bind(n, e)
	case "from_clause":
		all(n.Field("name"))
		a.bind(n, e)
	case "declaration_pattern", "declaration_expression":
		a.bind(n, e)
	default:
		switch n.Kind {
		case "implicit_object_creation_expression":
			// Foo x = new(...)
			if n.Parent != nil {
				a.construct(n, a.typ(e.file, e.class, n.Parent.Parent.Field("type")), e, out)
			}
		case "assignment_expression":
			a.commandText(n, e, out)
		case "constructor_initializer":
			a.baseConstructor(n, e, out)
		case "identifier":
			a.value(n, e, out)
			a.dbSet(n, e, out)
		}
		all(nil)
		a.bind(n, e)
	}
}

func (a *analyzer) invocation(n *node, e *env, out *facts.Facts) {
	a.call(n, e, out)
	a.dbSet(n, e, out)
	// The part before the parentheses: only what it is called on.
	switch f := n.Field("function"); {
	case f.Is("member_access_expression"):
		a.walk(f.Field("expression"), e, out)
	case f.Is("conditional_access_expression"):
		a.walk(f.Field("condition"), e, out)
	}
	for i, x := range arguments(n) {
		v := valueOf(x)
		if !v.Is("lambda_expression") {
			a.walk(v, e, out)
			continue
		}
		given := a.lambdaGiven(n, i, e)
		inner := e.clone()
		a.lambdaParams(v, given, inner)
		a.walk(v.Field("body"), inner, out)
	}
	// out var x
	for _, x := range arguments(n) {
		for _, c := range x.Named() {
			a.bind(c, e)
		}
	}
}

func (a *analyzer) construct(n *node, v *ty, e *env, out *facts.Facts) {
	if !v.is(tNamed) {
		return
	}
	f := &ty{kind: tFunc, ids: a.ix.types[v.id].ctors, exact: true}
	if id := a.pick(f, n, e); id != none {
		a.callEdge(out, id, true, n)
	}
}

// baseConstructor handles `: base(...)`.
func (a *analyzer) baseConstructor(n *node, e *env, out *facts.Facts) {
	if e.class == none {
		return
	}
	if strings.Contains(n.Text(), "this(") {
		a.construct(n, named(e.class, nil), e, out)
		return
	}
	for _, b := range a.baseTypes[e.class] {
		if b.is(tNamed) && a.ix.types[b.id].shape == classShape {
			a.construct(n, named(b.id, nil), e, out)
			return
		}
	}
}

// value handles a property read, or a method passed around without being
// called.
func (a *analyzer) value(n *node, e *env, out *facts.Facts) {
	p := n.Parent
	if p == nil || p.Kind == "assignment_expression" && p.Field("left") == n {
		return
	}
	name := n.Text()
	if n.Kind != "identifier" {
		name = simpleName(n.Field("name"))
	}
	if _, local := e.vars[name]; a.ix.getters[name] && !local {
		a.property(n, name, e, out)
	}
	passed := p.Is("argument", "return_statement", "arrow_expression_clause") ||
		p.Kind == "assignment_expression" && p.Field("right") == n
	if passed {
		if f := a.infer.infer(n, e); f.is(tFunc) && len(f.ids) == 1 {
			a.callEdge(out, f.ids[0], true, p)
		}
	}
}

func (a *analyzer) property(n *node, name string, e *env, out *facts.Facts) {
	var on *ty
	if n.Kind != "identifier" {
		on = a.infer.infer(n.Field("expression"), e)
	} else if e.class != none {
		on = a.this(e.class)
	}
	if !on.is(tNamed, tClass) {
		return
	}
	m, ok := a.findMember(on.id, on.args, name)
	if !ok {
		return
	}
	if g := a.getter(m.class, name); g != none {
		a.callEdge(out, g, true, n)
		return
	}
	if a.ix.types[m.class].shape != interfaceShape {
		return
	}
	// declared in an interface: look at who implements it
	var ids []int
	for _, s := range a.subs[m.class] {
		if g := a.getter(s, name); g != none && (len(ids) == 0 || ids[len(ids)-1] != g) {
			ids = append(ids, g)
		}
	}
	if len(ids) <= 4 {
		for _, id := range ids {
			a.callEdge(out, id, len(ids) == 1, n)
		}
	}
}

func (a *analyzer) call(n *node, e *env, out *facts.Facts) {
	fn := n.Field("function")
	if fn == nil {
		return
	}
	f := a.infer.infer(fn, e)
	name := calledName(fn)
	switch {
	case f.is(tFunc):
		ids, certain := a.targets(f, n, e)
		for _, id := range ids {
			a.callEdge(out, id, certain, n)
			a.calls[id] = append(a.calls[id], call{e.fn, n, f})
		}
		// A module's own dispatcher: module.ExecuteAsync(new SomeCommand())
		id := a.pick(f, n, e)
		if id == none || strings.HasPrefix(a.ix.funcs[id].name, "Handle") {
			break
		}
		g := a.ix.funcs[id]
		for i, x := range arguments(n) {
			v := a.infer.infer(valueOf(x), e)
			if !v.is(tNamed) {
				continue
			}
			if i += skip(f); i < len(g.params) {
				if want := a.typ(g.file, g.class, g.params[i].typ); want.is(tNamed) && want.id == v.id {
					continue
				}
			}
			a.send(v.id, n, out)
		}
	case f.is(tExtMethod):
		if oneOf(strings.TrimSuffix(name, "Async"), "Send", "Publish", "Query", "Command", "Dispatch", "Execute") {
			if v := a.infer.infer(firstValue(n), e); v.is(tNamed) {
				a.send(v.id, n, out)
			}
		}
	}
	a.dataAccess(n, f, name, e, out)
}

// sites lists the calls to a function.
func (a *analyzer) sites(fn int) []facts.Site {
	var out []facts.Site
	for _, c := range a.calls[fn] {
		out = append(out, facts.Site{Fn: c.fn, Arg: func(i int, name string) string {
			all, at := arguments(c.node), i-skip(c.method)
			for k, x := range all {
				named := x.Field("name")
				if named != nil && named.Text() == name || named == nil && k == at {
					return a.string(valueOf(x), a.fnEnv(c.fn))
				}
			}
			return ""
		}})
	}
	return out
}

// send records that a MediatR-style message goes to whatever handles its type.
func (a *analyzer) send(message int, n *node, out *facts.Facts) {
	for _, id := range a.handlerMethods(message) {
		a.callEdge(out, id, true, n)
	}
}

// calledName is the method name in `a.b.Method<T>`.
func calledName(n *node) string {
	switch n.Kind {
	case "identifier", "generic_name":
		return simpleName(n)
	case "member_access_expression", "member_binding_expression":
		return simpleName(n.Field("name"))
	case "conditional_access_expression":
		if c := n.Named(); len(c) > 0 {
			return calledName(c[len(c)-1])
		}
	}
	return ""
}

// ---- filters and middleware

var entryNames = strings.Fields(`
	Invoke InvokeAsync OnActionExecuting OnActionExecuted OnActionExecutionAsync OnAuthorization
	OnAuthorizationAsync OnResultExecuting OnResultExecutionAsync OnException OnExceptionAsync
	OnResourceExecuting OnResourceExecutionAsync`)

// entryPoints lists the methods of a filter or middleware that get called.
func (a *analyzer) entryPoints(id int) []int {
	var out []int
	for _, name := range entryNames {
		for _, m := range a.methods(id, name) {
			if f := a.ix.funcs[m]; f.hasBody && !f.isEmpty {
				out = append(out, m)
			}
		}
	}
	return out
}

// filterMethods lists what a filter attribute runs: its own methods, or those
// of the filter it names.
func (a *analyzer) filterMethods(file, class int, at *node) []int {
	name := attrName(at)
	id := none
	if oneOf(name, "ServiceFilter", "TypeFilter", "MiddlewareFilter") {
		if v := a.typ(file, class, attrType(at)); v.is(tNamed) {
			id = v.id
		}
	} else if id = a.ix.resolve(file, class, []string{name + "Attribute"}, 0); id == none {
		id = a.ix.resolve(file, class, []string{name}, 0)
	}
	if id == none {
		return nil
	}
	return a.entryPoints(id)
}

// attrType is the type in `[X<T>]` or `[X(typeof(T))]`.
func attrType(at *node) *node {
	if args := typeArgs(at.Field("name")); len(args) > 0 {
		return args[0]
	}
	for _, x := range attrArgs(at) {
		if x.value.Kind == "typeof_expression" {
			return x.value.Field("type")
		}
	}
	return nil
}

// global is middleware or a filter that applies to a whole service.
type global struct {
	service string
	fn      int
	at      *node
}

func (a *analyzer) appWide() []global {
	var out []global
	var look func(file int, n *node)
	look = func(file int, n *node) {
		f := n.Field("function")
		if x := f.Field("name"); n.Kind == "invocation_expression" && x != nil {
			name := simpleName(x)
			isFilter := name == "Add" && strings.HasSuffix(f.Field("expression").Text(), "Filters")
			if name == "UseMiddleware" || isFilter {
				var typ *node
				if args := typeArgs(x); len(args) > 0 {
					typ = args[0]
				} else if v := firstValue(n); v.Is("typeof_expression", "object_creation_expression") {
					typ = v.Field("type")
				}
				if v := a.typ(file, a.classAt(n), typ); v.is(tNamed) {
					for _, m := range a.entryPoints(v.id) {
						out = append(out, global{a.services[file], m, n})
					}
				}
			}
		}
		for _, c := range n.Named() {
			look(file, c)
		}
	}
	for i, f := range a.ix.files {
		if strings.Contains(f.src, "UseMiddleware") || strings.Contains(f.src, "Filters") {
			look(i, f.root)
		}
	}
	return out
}

// ---- contracts

// contract is what an action's caller sends, and what it gets back.
func (a *analyzer) contract(fn int) ([]ir.Param, []ir.TypeRef) {
	f := a.ix.funcs[fn]
	var request []ir.Param
	for _, p := range f.params {
		injected := slices.ContainsFunc(p.attrs, func(x *node) bool { return attrName(x) == "FromServices" })
		if !injected && !oneOf(simpleName(p.typ), "CancellationToken", "HttpContext", "HttpRequest", "HttpResponse") {
			request = append(request, a.sent(f, p))
		}
	}
	var response []ir.TypeRef
	add := func(t ir.TypeRef) {
		if !slices.ContainsFunc(response, t.Same) {
			response = append(response, t)
		}
	}
	// Task<ActionResult<User>> -> User
	for ret := f.ret; ret != nil; {
		name, args := simpleName(ret), typeArgs(ret)
		wrapper := oneOf(name, "Task", "ValueTask", "ActionResult")
		switch {
		case wrapper && len(args) > 0:
			ret = args[0]
			continue
		case len(args) == 0 && (wrapper || oneOf(name, "IActionResult", "IResult", "void", "JsonResult", "ObjectResult")):
		default:
			add(a.typeRef(f.file, f.class, ret))
		}
		break
	}
	// [ProducesResponseType(typeof(User), 200)]
	for _, x := range f.attrs {
		if typ := attrType(x); typ != nil && oneOf(attrName(x), "ProducesResponseType", "SwaggerResponse", "Produces") {
			add(a.typeRef(f.file, f.class, typ))
		}
	}
	if len(response) == 0 {
		a.returned(f.node, a.fnEnv(fn), add)
	}
	return request, response
}

// returned finds what an action hands to `Ok(...)`, `Created(...)` and so on.
func (a *analyzer) returned(n *node, e *env, add func(ir.TypeRef)) {
	if n.Kind == "lambda_expression" {
		return
	}
	if f := n.Field("function"); n.Kind == "invocation_expression" && f != nil {
		args := arguments(n)
		if len(args) > 0 && oneOf(calledName(f), "Ok", "Json", "Accepted", "Created", "CreatedAtAction",
			"CreatedAtRoute", "StatusCode", "BadRequest", "NotFound", "Conflict", "ObjectResult") {
			v := a.infer.infer(valueOf(args[len(args)-1]), e)
			isList := v.isCollection()
			if isList {
				v = v.elem()
			}
			if v.is(tNamed) {
				t := a.ix.types[v.id]
				ref := ir.TypeRef{Text: t.name, Models: []string{t.id}}
				if isList {
					ref.Text = "List<" + t.name + ">"
				}
				add(ref)
			}
		}
	}
	for _, c := range n.Named() {
		a.returned(c, e, add)
	}
}

// ---- types

func (a *analyzer) class(i int) *ir.Class {
	t := a.ix.types[i]
	out := &ir.Class{
		ID: t.id, Name: t.name, Kind: ir.PlainClass, File: a.ix.files[t.file].path,
		Line: declared(t.node).Line(), Service: a.services[t.file], Table: a.tables[i],
	}
	switch {
	case t.shape == enumShape:
		out.Kind = ir.Enum
	case t.shape == interfaceShape:
		out.Kind = ir.Interface
	case len(t.methods) == 0:
		out.Kind = ir.Model
	}
	for _, v := range t.values {
		out.Fields = append(out.Fields, ir.Field{Name: v.name, Type: ir.TypeRef{Text: v.value}})
	}
	for _, b := range slices.Backward(a.allBases(i, nil)) {
		info := a.ix.types[b.id]
		if info.shape == interfaceShape && t.shape != interfaceShape {
			continue
		}
		for _, m := range info.members {
			if !m.listed {
				continue
			}
			field := ir.Field{Name: m.name}
			if m.typ != nil {
				field.Type = a.typeRef(m.file, b.id, m.typ)
			}
			at := slices.IndexFunc(out.Fields, func(f ir.Field) bool { return f.Name == m.name })
			if at < 0 {
				out.Fields = append(out.Fields, field)
			} else {
				out.Fields[at] = field
			}
		}
		if info.shape == interfaceShape {
			for _, m := range info.methodIDs() {
				f := a.ix.funcs[m]
				text := f.node.Field("parameters").Snippet() + " " + f.ret.Snippet()
				out.Fields = append(out.Fields, ir.Field{Name: f.name, Type: ir.TypeRef{Text: text}})
			}
		}
	}
	return out
}
