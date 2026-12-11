// Package rust reads Rust: Axum, Actix Web and Rocket routes; SQLx, Diesel,
// SeaORM, and the mongodb and redis crates.
package rust

import (
	"cmp"
	"slices"
	"strings"

	grammar "github.com/tree-sitter/tree-sitter-rust/bindings/go"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/facts"
	"github.com/rafael-aba/code-visualizer/server/internal/project"
	"github.com/rafael-aba/code-visualizer/server/internal/syntax"
)

type analyzer struct {
	*infer
	project *project.Project
	// services holds the service of each file.
	services []string
	// tables holds the table of each Diesel and SeaORM model.
	tables map[int]string
	// calls holds every call to each function.
	calls map[int][]call
}

// call is a call, and the function it is in.
type call struct {
	fn   int
	node *node
}

// inputs are extractors that carry what the caller sent, rather than the app's
// own state.
var inputs = strings.Fields("Json Query Path Form Multipart TypedHeader Lenient")

// Analyze adds a project's Rust code to the program.
func Analyze(p *project.Project, out *ir.Program) {
	a := &analyzer{project: p, tables: map[int]string{}, calls: map[int][]call{}}
	var files []*file
	var crates []crate
	for _, path := range p.Paths {
		if dir, ok := strings.CutSuffix("/"+path, "/Cargo.toml"); ok {
			if name := packageName(p.Source(path)); name != "" {
				crates = append(crates, crate{strings.TrimPrefix(dir, "/"), name})
			}
		}
		if !strings.HasSuffix(path, ".rs") || project.IsTest(path) || strings.HasSuffix(path, "/tests.rs") {
			continue
		}
		files = append(files, &file{path: path, src: p.Source(path)})
		a.services = append(a.services, p.ServiceOf(path))
	}
	if len(files) == 0 {
		return
	}
	slices.SortStableFunc(crates, func(x, y crate) int { return cmp.Compare(len(y.dir), len(x.dir)) })
	syntax.NewLanguage(grammar.Language()).Each(len(files), func(p *syntax.Parser, i int) {
		f := files[i]
		f.root = p.Parse(f.src)
		f.macros = parseMacros(p, f.src, f.root)
	})
	a.infer = newInfer(newIndex(files, crates))
	a.findTables()
	a.run(out)
	facts.Engines(a.services, p, out)
}

// packageName is the name a Cargo.toml gives its package.
func packageName(toml string) string {
	_, rest, ok := strings.Cut(toml, "[package]")
	if !ok {
		return ""
	}
	for l := range strings.Lines(rest) {
		if k, v, ok := strings.Cut(l, "="); ok && strings.TrimSpace(k) == "name" {
			return strings.Trim(strings.TrimSpace(v), `"`)
		}
	}
	return ""
}

func (a *analyzer) findTables() {
	for i, info := range a.ix.types {
		for _, at := range info.attrs {
			name := ""
			switch attrName(at) {
			case "diesel", "sea_orm":
				name = attrValue(attrArgs(at), "table_name")
			case "table_name":
				// older Diesel: #[table_name = "users"]
				if m := literal.FindStringSubmatch(at.Text()); m != nil {
					name = m[1]
				}
			}
			if name != "" {
				a.tables[i] = name
			}
		}
	}
}

func (a *analyzer) run(out *ir.Program) {
	// First, as it finds functions of its own: handlers written in place.
	routes := findRoutes(a.infer)
	var functions []*ir.Function
	for i := range a.ix.funcs {
		functions = append(functions, a.function(i))
	}
	facts.FollowAddresses(functions, a.sites)
	out.Functions = append(out.Functions, functions...)
	for i := range a.ix.types {
		out.Classes = append(out.Classes, a.class(i))
	}
	for _, r := range routes {
		f := a.ix.funcs[r.handler]
		e := &ir.Endpoint{Method: r.method, Path: r.path, Handler: f.id, Service: a.services[f.file]}
		for _, m := range r.mws {
			e.ExtraCalls = append(e.ExtraCalls, ir.Call{
				Target: a.ix.funcs[m.fn].id, Certain: true, Line: m.at.Line(), Text: m.at.Snippet(),
			})
		}
		e.ExtraCalls = append(e.ExtraCalls, a.extractors(r.handler)...)
		e.Request, e.Response = a.contract(r.handler)
		out.Endpoints = append(out.Endpoints, e)
	}
}

func (a *analyzer) typeRef(n *node, e *env) ir.TypeRef {
	var models []int
	a.typeWith(n, e, nil, &models)
	out := ir.TypeRef{Text: n.Snippet()}
	for _, id := range models {
		out.Models = append(out.Models, a.ix.types[id].id)
	}
	return out
}

// ---- functions

func (a *analyzer) function(i int) *ir.Function {
	f := a.ix.funcs[i]
	e := a.fnEnv(i)
	out := &ir.Function{
		ID: f.id, Label: f.label, File: a.ix.files[f.file].path,
		Line: f.node.Line(), EndLine: f.node.EndLine(), Service: a.services[f.file],
	}
	// Of the function and its attributes, where Actix and Rocket keep routes.
	var src strings.Builder
	for _, at := range f.attrs {
		src.WriteString(at.Text() + "\n")
	}
	out.Hash = ir.Fingerprint(src.String() + "\n" + f.node.Text())
	for _, p := range f.params {
		out.Params = append(out.Params, ir.Param{Name: paramName(p.pattern), Type: a.typeRef(p.typ, e)})
	}
	if f.ret != nil {
		out.Returns = a.typeRef(f.ret, e)
	}
	var did facts.Facts
	a.walk(f.node.Field("body"), e, &did)
	out.Calls, out.DB, out.HTTP = did.Calls, did.DB, did.HTTP
	return out
}

// paramName is the `body` in `Json(body): Json<Request>`.
func paramName(p *node) string {
	if p.Kind == "tuple_struct_pattern" {
		if c := p.Named(); len(c) > 0 {
			return paramName(c[len(c)-1])
		}
		return ""
	}
	return p.Snippet()
}

// sites lists the calls to a function.
func (a *analyzer) sites(fn int) []facts.Site {
	var out []facts.Site
	for _, c := range a.calls[fn] {
		out = append(out, facts.Site{Fn: c.fn, Arg: func(i int, _ string) string {
			// Type::method(x, ...)
			if a.ix.funcs[fn].hasSelf && !c.node.Field("function").Is("field_expression") {
				i++
			}
			if x := arg(args(c.node), i); x != nil {
				return a.string(x, a.bodyEnv(c.fn))
			}
			return ""
		}})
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
	switch n.Kind {
	case "function_item", "use_declaration", "attribute_item", "impl_item":
	case "macro_invocation":
		a.sqlMacro(n, e, out)
		for _, root := range a.macroTrees(e.file, n) {
			a.walk(macroBody(root), e.clone(), out)
		}
	case "closure_expression":
		inner := e.clone()
		a.bindClosure(n, a.closureGiven(n, e), inner)
		a.walk(n.Field("body"), inner, out)
	case "identifier", "scoped_identifier":
		a.tablePath(n, e, out)
		a.reference(n, e, out)
	// Bind a clause before the code it scopes over.
	case "for_expression":
		a.walk(n.Field("value"), e, out)
		a.bind(n, e)
		a.walk(n.Field("body"), e, out)
	case "let_declaration", "let_condition":
		a.walk(n.Field("value"), e, out)
		a.bind(n, e)
		a.walk(n.Field("alternative"), e, out)
	case "match_expression":
		x := n.Field("value")
		if x == nil {
			return
		}
		a.walk(x, e, out)
		v := a.infer.infer(x, e)
		for _, arm := range n.Field("body").Named() {
			inner := e.clone()
			if p := arm.Field("pattern"); p != nil {
				a.bindPattern(p, v, inner)
			}
			a.walk(arm.Field("value"), inner, out)
		}
	case "field_expression", "field_initializer":
		a.walk(n.Field("value"), e, out)
	case "generic_function":
		a.walk(n.Field("function"), e, out)
	case "struct_expression":
		a.walk(n.Field("body"), e, out)
	default:
		if n.Kind == "call_expression" {
			a.call(n, e, out)
		}
		for _, c := range n.Named() {
			a.walk(c, e, out)
		}
	}
}

// closureGiven is what a closure passed to a method is called with:
// `users.iter().map(|u| ...)`.
func (a *analyzer) closureGiven(c *node, e *env) *ty {
	if !c.Parent.Is("arguments") {
		return nil
	}
	if f := a.infer.infer(c.Parent.Parent.Field("function"), e); f.is(tExtMethod) {
		return f.on.elem()
	}
	return nil
}

// reference handles a function handed on without being called:
// `.map(Folder::to_json)`.
func (a *analyzer) reference(n *node, e *env, out *facts.Facts) {
	p := n.Parent
	if !p.Is("arguments", "array_expression", "tuple_expression", "field_initializer") {
		return
	}
	if f := a.infer.infer(n, e); f.is(tFunc) {
		site := p
		if p.Parent != nil {
			site = p.Parent
		}
		for _, id := range f.ids {
			a.callEdge(out, id, f.certain, site)
		}
	}
}

func (a *analyzer) call(n *node, e *env, out *facts.Facts) {
	f := n.Field("function")
	if f == nil {
		return
	}
	v := a.infer.infer(f, e)
	inner := f
	if x := f.Field("function"); f.Kind == "generic_function" && x != nil {
		inner = x
	}
	method := ""
	if inner.Kind == "field_expression" {
		method = inner.Field("field").Text()
	}
	switch {
	case v.is(tFunc):
		for _, id := range v.ids {
			a.callEdge(out, id, v.certain, n)
			a.calls[id] = append(a.calls[id], call{e.fn, n})
		}
	case v.is(tSea) && f.Kind != "field_expression":
		// application::Entity::secure_find(...): the repo's own addition
		a.seaMethod(v, last(pathOf(f)), n, out)
	case v == nil && method != "":
		if on := a.infer.infer(inner.Field("value"), e); on.is(tSea) {
			a.seaMethod(on, method, n, out)
		} else if on == nil {
			a.guess(method, n, e, out)
		}
	}
	// request.guard::<Auth>(), parts.extract::<Auth>()
	if oneOf(method, "guard", "extract") {
		if t := a.typ(f.Field("type_arguments").NamedChild(0), e); t.is(tNamed) {
			for _, id := range a.extractorOf(t.id) {
				a.callEdge(out, id, true, n)
			}
		}
	}
	a.dataAccess(n, f, v, e, out)
}

func (a *analyzer) seaMethod(on *ty, name string, n *node, out *facts.Facts) {
	for _, x := range a.ix.extensions[name] {
		if x.of == on.path && a.ix.modules[a.ix.funcs[x.fn].home].sea == on.table {
			a.callEdge(out, x.fn, true, n)
		}
	}
}

// common methods say nothing about what they are called on.
var common = facts.Words(`
	clone default build finish parse contains iter is_empty deref serialize deserialize fetch
	fetch_one fetch_all fetch_optional with filter select limit offset order order_by group_by values
	inner_join left_join load returning context check apply begin into_iter iter_mut from_iter as_str
	as_ref as_bytes to_string to_owned into_inner is_some is_none unwrap expect map_err collect extend
	insert entry split starts_with`)

// guess: nothing known about the receiver, so match on the method name alone.
func (a *analyzer) guess(method string, n *node, e *env, out *facts.Facts) {
	if len(method) < 5 || syntax.Generic(method) || common[method] {
		return
	}
	var same []int
	for _, i := range a.ix.methodsByName[method] {
		if f := a.ix.funcs[i]; f.hasBody && a.services[f.file] == a.services[e.file] {
			same = append(same, i)
		}
	}
	if len(same) <= 3 {
		for _, id := range same {
			a.callEdge(out, id, false, n)
		}
	}
}

// ---- extractors

// extractorOf lists the code that builds a handler parameter of the repo's own
// type.
func (a *analyzer) extractorOf(id int) []int {
	var out []int
	for _, k := range []string{"FromRequestParts", "FromRequest", "OptionalFromRequestParts", "FromParam", "FromData", "FromForm"} {
		for _, f := range a.ix.types[id].extTraits[k] {
			if oneOf(a.ix.funcs[f].name, "from_request_parts", "from_request", "from_param", "from_data", "extract") {
				out = append(out, f)
			}
		}
	}
	return out
}

// namedTypes lists the repo types a type is made of.
func namedTypes(v *ty) []int {
	if !v.is(tNamed, tExt, tTuple) {
		return nil
	}
	var out []int
	if v.kind == tNamed {
		out = append(out, v.id)
	}
	for _, x := range v.args {
		out = append(out, namedTypes(x)...)
	}
	return out
}

func (a *analyzer) extractors(handler int) []ir.Call {
	f, e := a.ix.funcs[handler], a.fnEnv(handler)
	var out []ir.Call
	for _, p := range f.params {
		for _, t := range namedTypes(a.typ(p.typ, e)) {
			for _, id := range a.extractorOf(t) {
				out = append(out, ir.Call{
					Target: a.ix.funcs[id].id, Certain: true, Line: p.pattern.Line(),
					Text: p.pattern.Snippet() + ": " + p.typ.Snippet(),
				})
			}
		}
	}
	return out
}

// ---- contracts

// contract is what a handler's caller sends, and what it gets back.
func (a *analyzer) contract(handler int) ([]ir.Param, []ir.TypeRef) {
	f, e := a.ix.funcs[handler], a.fnEnv(handler)
	var request []ir.Param
	for _, p := range f.params {
		path := pathOf(p.typ)
		isInput := slices.ContainsFunc(inputs, func(i string) bool { return strings.Contains(last(path), i) })
		wraps := isInput
		if d := a.ix.resolve(f.home, path); d.kind == dType {
			// the repo's own: ValidatedJson<T>, or a struct deriving its extraction
			wraps = isInput && p.typ.Kind == "generic_type" ||
				slices.ContainsFunc(a.ix.types[d.id].attrs, func(at *node) bool {
					return strings.Contains(attrArgs(at), "FromRequestParts") || strings.Contains(attrArgs(at), "FromForm")
				})
		}
		// Rocket names its path, query and body parameters in the attribute
		name := paramName(p.pattern)
		inRoute := slices.ContainsFunc(f.attrs, func(at *node) bool {
			return strings.Contains(attrArgs(at), "<"+name+">") || strings.Contains(attrArgs(at), "<"+name+"..>")
		})
		if !wraps && !inRoute {
			continue
		}
		// Json<Body> -> Body
		typ := p.typ
		if isInput {
			for _, x := range typ.Field("type_arguments").Named() {
				if x.Kind != "lifetime" {
					typ = x
					break
				}
			}
		}
		request = append(request, ir.Param{Name: name, Type: a.typeRef(typ, e)})
	}
	var response []ir.TypeRef
	if f.ret != nil {
		response = a.responses(f.ret, e)
	}
	if len(response) == 0 {
		a.sent(f.node.Field("body"), a.bodyEnv(handler), &response)
	}
	return request, response
}

// responses: `Result<(StatusCode, Json<User>), Error>` gives back `User`.
func (a *analyzer) responses(n *node, e *env) []ir.TypeRef {
	if n == nil {
		return nil
	}
	name := last(pathOf(n))
	switch n.Kind {
	case "tuple_type":
		var out []ir.TypeRef
		for _, c := range n.Named() {
			out = append(out, a.responses(c, e)...)
		}
		return out
	case "generic_type":
		if !isWrapper(name) && name != "Json" {
			return []ir.TypeRef{a.typeRef(n, e)}
		}
		for _, x := range n.Field("type_arguments").Named() {
			if x.Kind != "lifetime" {
				return a.responses(x, e)
			}
		}
	case "type_identifier", "scoped_type_identifier":
		if !oneOf(name, "HttpResponse", "Response", "StatusCode", "HeaderMap", "Value", "Redirect") &&
			!strings.HasSuffix(name, "Result") {
			return []ir.TypeRef{a.typeRef(n, e)}
		}
		// the repo's own alias: JsonResult = Result<Json<X>, E>
		if d := a.ix.resolve(e.home, pathOf(n)); d.kind == dType {
			if info := a.ix.types[d.id]; info.shape == aliasShape {
				return a.responses(info.target, newEnv(info.targetFile, info.home, none))
			}
		}
	case "reference_type":
		return a.responses(n.Field("type"), e)
	}
	return nil
}

// sent finds `HttpResponse::Ok().json(user)` and `Json(user)`.
func (a *analyzer) sent(n *node, e *env, out *[]ir.TypeRef) {
	if n == nil {
		return
	}
	if f := n.Field("function"); n.Kind == "call_expression" && f != nil {
		name := lastSeg(f.Text())
		if f.Kind == "field_expression" {
			name = f.Field("field").Text()
		}
		if x := args(n); oneOf(name, "json", "Json") && len(x) > 0 {
			v := a.infer.infer(x[0], e)
			isList := v.is(tExt) && v.name() == "Vec"
			if isList {
				v = v.elem()
			}
			if v.is(tNamed) {
				t := a.ix.types[v.id]
				ref := ir.TypeRef{Text: t.name, Models: []string{t.id}}
				if isList {
					ref.Text = "Vec<" + t.name + ">"
				}
				if !slices.ContainsFunc(*out, ref.Same) {
					*out = append(*out, ref)
				}
			}
		}
	}
	for _, c := range n.Named() {
		a.sent(c, e, out)
	}
}

// ---- types

func (a *analyzer) class(i int) *ir.Class {
	t := a.ix.types[i]
	out := &ir.Class{
		ID: t.id, Name: t.name, Kind: ir.PlainClass, File: a.ix.files[t.file].path, Line: t.node.Line(),
		Service: a.services[t.file], Table: a.tables[i],
	}
	switch {
	case t.shape == traitShape:
		out.Kind = ir.Interface
	case t.shape == enumShape:
		out.Kind = ir.Enum
	case len(t.methods) == 0:
		out.Kind = ir.Model
	}
	e := newEnv(t.file, t.home, i)
	add := func(name string, typ ir.TypeRef) {
		out.Fields = append(out.Fields, ir.Field{Name: name, Type: typ})
	}
	for _, f := range t.fields {
		add(f.name, a.typeRef(f.typ, e))
	}
	for _, v := range t.variants {
		var typ ir.TypeRef
		for k, x := range v.types {
			r := a.typeRef(x, e)
			if k > 0 {
				typ.Text += ", "
			}
			typ.Text += r.Text
			typ.Models = append(typ.Models, r.Models...)
		}
		add(v.name, typ)
	}
	if t.shape == aliasShape && t.target != nil {
		add("stands for", a.typeRef(t.target, e))
	}
	if t.shape != traitShape {
		return out
	}
	var ids []int
	for _, m := range t.methods {
		ids = append(ids, m...)
	}
	slices.Sort(ids)
	for _, m := range ids {
		f := a.ix.funcs[m]
		text := f.node.Field("parameters").Snippet()
		if f.ret != nil {
			text += " -> " + f.ret.Snippet()
		}
		add(f.name, ir.TypeRef{Text: text})
	}
	return out
}
