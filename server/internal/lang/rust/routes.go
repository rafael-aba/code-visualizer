package rust

import (
	"maps"
	"regexp"
	"slices"
	"strings"
)

// Finds routes by following routers through the code that builds them. Axum,
// Actix and Rocket all do it with chains of calls on a value, spread over
// functions; Actix and Rocket also put routes in attributes on handlers.

var verbs = strings.Fields("get post put patch delete head options trace")

// middleware is a function a request passes through, and where it is put in
// place.
type middleware struct {
	fn int
	at *node
}

type route struct {
	method, path string
	handler      int
	mws          []middleware
}

// routing is a router, scope, resource or list of routes under construction.
// They are copied rather than changed.
type routing struct {
	routes   []route
	prefix   string
	resource bool
	// wraps is Actix and Rocket middleware, which covers routes added later as
	// well.
	wraps []middleware
}

func (r routing) with(more ...route) routing {
	r.routes = slices.Concat(r.routes, more)
	return r
}

// flat lists the routes with everything around them applied.
func (r routing) flat() []route {
	return under(r.prefix, wrapped(r.routes, r.wraps))
}

func under(prefix string, routes []route) []route {
	out := slices.Clone(routes)
	for i := range out {
		out[i].path = join(prefix, out[i].path)
	}
	return out
}

func wrapped(routes []route, mws []middleware) []route {
	out := slices.Clone(routes)
	for i := range out {
		out[i].mws = slices.Clone(out[i].mws)
		for _, m := range mws {
			if !slices.Contains(out[i].mws, m) {
				out[i].mws = append(out[i].mws, m)
			}
		}
	}
	return out
}

type walk struct {
	*infer
	memo map[int][]route
	// entered holds functions whose routes were picked up by another.
	entered map[int]bool
	stack   []int
	// closures holds handlers written in place.
	closures map[*node]int
}

// frame is one run of one function.
type frame struct {
	*env
	vars map[string]routing
	used map[string]bool
	out  []route
}

func findRoutes(t *infer) []route {
	w := &walk{
		infer: t, memo: map[int][]route{}, entered: map[int]bool{}, closures: map[*node]int{},
	}
	var candidates []int
	for i, f := range t.ix.funcs {
		if mentionsRoutes(f) {
			candidates = append(candidates, i)
		}
	}
	for _, i := range candidates {
		w.function(i)
	}
	type key struct {
		method, path string
		handler      int
	}
	seen, reached := map[key]bool{}, map[int]bool{}
	var out []route
	add := func(routes []route) {
		for _, r := range routes {
			r.path = clean(r.path)
			if k := (key{r.method, r.path, r.handler}); !seen[k] {
				seen[k] = true
				out = append(out, r)
			}
		}
	}
	for _, i := range candidates {
		if !w.entered[i] {
			add(w.memo[i])
		}
	}
	// Handlers with a route of their own that nothing was seen mounting.
	for _, r := range out {
		reached[r.handler] = true
	}
	for i := range t.ix.funcs {
		if !reached[i] {
			add(w.attributeRoutes(i, false))
		}
	}
	return out
}

func mentionsRoutes(f *function) bool {
	s := f.node.Field("body").Text()
	return slices.ContainsFunc(
		[]string{"Router", "outes", ".route", "scope(", "mount(", ".service(", "resource(", "configure("},
		func(k string) bool { return strings.Contains(s, k) })
}

// function lists the routes a function sets up.
func (w *walk) function(i int) []route {
	if r, ok := w.memo[i]; ok {
		return r
	}
	b := w.ix.funcs[i].node.Field("body")
	if b == nil || slices.Contains(w.stack, i) || len(w.stack) > 40 {
		return nil
	}
	w.stack = append(w.stack, i)
	f := &frame{env: w.bodyEnv(i), vars: map[string]routing{}, used: map[string]bool{}}
	v := w.block(b, f)
	out := append(f.out, v.flat()...)
	for _, name := range slices.Sorted(maps.Keys(f.vars)) {
		if !f.used[name] {
			out = append(out, f.vars[name].flat()...)
		}
	}
	w.stack = w.stack[:len(w.stack)-1]
	w.memo[i] = out
	return out
}

func variable(n *node) string { return strings.TrimPrefix(n.Text(), "mut ") }

// block goes through statements in order, and gives back what the block
// evaluates to.
func (w *walk) block(b *node, f *frame) routing {
	var result routing
	list := b.Named()
	for i, c := range list {
		final := i == len(list)-1
		var v routing
		switch c.Kind {
		case "let_declaration":
			p, x := c.Field("pattern"), c.Field("value")
			if p == nil || x == nil {
				continue
			}
			v := w.eval(x, f)
			// `let (router, api) = ...`
			if c := p.NamedChild(0); p.Kind == "tuple_pattern" && c != nil {
				p = c
			}
			delete(f.used, variable(p))
			f.vars[variable(p)] = v
			continue
		case "function_item", "use_declaration", "line_comment", "block_comment":
			continue
		case "expression_statement":
			x := c.NamedChild(0)
			if x == nil {
				continue
			}
			v = w.statement(x, f)
			final = final && !strings.HasSuffix(c.Text(), ";")
		default:
			v = w.statement(c, f)
		}
		if final {
			result = v
		} else {
			f.out = append(f.out, v.flat()...)
		}
	}
	return result
}

func (w *walk) statement(x *node, f *frame) routing {
	switch x.Kind {
	case "assignment_expression":
		l, r := x.Field("left"), x.Field("right")
		if l != nil && r != nil {
			v := w.eval(r, f)
			delete(f.used, l.Text())
			f.vars[l.Text()] = v
		}
		return routing{}
	case "call_expression":
		// routes.append(&mut other::routes())
		g := x.Field("function")
		on := g.Field("value")
		if g.Is("field_expression") && on.Is("identifier") && oneOf(g.Field("field").Text(), "append", "extend", "push") {
			v := f.vars[on.Text()]
			f.vars[on.Text()] = v.with(w.union(args(x), f).routes...)
			return routing{}
		}
	}
	return w.eval(x, f)
}

// union is the routes of several expressions.
func (w *walk) union(of []*node, f *frame) routing {
	var out routing
	for _, x := range of {
		out = out.with(w.eval(x, f).flat()...)
	}
	return out
}

func (w *walk) eval(n *node, f *frame) routing {
	if n == nil {
		return routing{}
	}
	switch n.Kind {
	case "identifier":
		v, ok := f.vars[n.Text()]
		if ok {
			f.used[n.Text()] = true
		}
		return v
	case "call_expression":
		return w.call(n, f)
	case "macro_invocation":
		a := w.macroArgs(f.file, n)
		if macroName(n) != "routes" {
			return w.union(a, f)
		}
		var v routing
		for _, x := range a {
			if h := w.handler(x, f.env); h != none {
				v = v.with(w.attributeRoutes(h, true)...)
			}
		}
		return v
	case "block", "unsafe_block":
		return w.block(n, f)
	case "closure_expression":
		return w.eval(n.Field("body"), f)
	case "if_expression":
		return w.union([]*node{n.Field("consequence"), n.Field("alternative")}, f)
	case "match_expression":
		var arms []*node
		for _, a := range n.Field("body").Named() {
			arms = append(arms, a.Field("value"))
		}
		return w.union(arms, f)
	case "reference_expression":
		return w.eval(n.Field("value"), f)
	case "await_expression", "try_expression", "parenthesized_expression", "expression_statement",
		"return_expression", "else_clause", "async_block":
		if c := n.Named(); len(c) > 0 {
			return w.eval(c[len(c)-1], f)
		}
	case "array_expression", "tuple_expression":
		return w.union(n.Named(), f)
	}
	return routing{}
}

func (w *walk) call(n *node, f *frame) routing {
	fn := n.Field("function")
	if inner := fn.Field("function"); fn.Is("generic_function") && inner != nil {
		fn = inner
	}
	if fn == nil {
		return routing{}
	}
	a := args(n)
	if fn.Kind != "field_expression" {
		return w.pathCall(fn, a, f)
	}
	on, m := fn.Field("value"), fn.Field("field")
	if on == nil || m == nil {
		return routing{}
	}
	// cfg.service(...): the routes belong to whoever called this function
	v := w.eval(on, f)
	switch name := m.Text(); {
	case oneOf(name, "route", "api_route", "api_route_with", "route_service", "route_with_tsr"):
		if len(a) == 0 {
			return v
		}
		path, spec := "", a[0]
		if len(a) > 1 {
			path, spec = w.string(a[0], f.env), a[1]
		}
		for _, r := range w.methods(spec, f) {
			r.path = path
			v = v.with(r)
		}
	case oneOf(name, "nest", "nest_api_service", "nest_service", "mount") && len(a) >= 2:
		path := w.prefix(a[0], f)
		v = v.with(under(path, w.eval(a[1], f).flat())...)
	case oneOf(name, "merge", "routes", "service", "register_routes"):
		for _, x := range a {
			v = v.with(w.service(x, f)...)
		}
	case name == "configure" && len(a) > 0:
		v = v.with(w.service(a[0], f)...)
	case oneOf(name, "layer", "route_layer"):
		v.routes = wrapped(v.routes, w.middlewares(a, f))
	case oneOf(name, "wrap", "attach"):
		v.wraps = slices.Concat(v.wraps, w.middlewares(a, f))
	case v.resource && (oneOf(name, verbs...) || name == "to"):
		// web::resource("/x").get(handler), .to(handler)
		if h := w.routeHandler(arg(a, 0), f); h != none {
			method := strings.ToUpper(name)
			if name == "to" {
				method = "ANY"
			}
			v = v.with(route{method: method, handler: h})
		}
	case oneOf(name, "append", "extend", "chain"):
		v = v.with(w.union(a, f).routes...)
	}
	// HttpServer::new(|| App::new()...).bind(...): keep what we have
	return v
}

func (w *walk) pathCall(fn *node, a []*node, f *frame) routing {
	name := last(pathOf(fn))
	if oneOf(name, "scope", "resource") && len(a) > 0 {
		return routing{prefix: w.string(a[0], f.env), resource: name == "resource"}
	}
	if v := w.infer.infer(fn, f.env); v.is(tFunc) && len(v.ids) > 0 {
		i := v.ids[0]
		ret := w.ix.funcs[i].ret.Text()
		gives := ret == "_" || slices.ContainsFunc(
			[]string{"Router", "Route", "Scope", "Rocket", "App<", "ServiceFactory", "Resource"},
			func(k string) bool { return strings.Contains(ret, k) })
		if gives && !slices.Contains(w.stack, i) {
			w.entered[i] = true
			return routing{routes: w.function(i)}
		}
	}
	return w.union(a, f)
}

// service lists what is handed to `.service(...)`, `.merge(...)` or
// `.configure(...)`.
func (w *walk) service(x *node, f *frame) []route {
	var out []route
	switch x.Kind {
	case "tuple_expression", "array_expression":
		for _, c := range x.Named() {
			out = append(out, w.service(c, f)...)
		}
		return out
	case "identifier", "scoped_identifier":
		h := w.handler(x, f.env)
		if h == none {
			break
		}
		if own := w.attributeRoutes(h, false); len(own) > 0 {
			return own
		}
		// .configure(users::config)
		w.entered[h] = true
		return w.function(h)
	case "closure_expression":
		// .configure(|cfg| { cfg.service(...); })
		before := len(f.out)
		out = w.eval(x, f).flat()
		out = append(out, f.out[before:]...)
		f.out = f.out[:before]
		return out
	}
	return w.eval(x, f).flat()
}

// verb is the HTTP method that `get`, `get_with` or `get_service` stands for.
func verb(name string) string {
	name = strings.TrimSuffix(strings.TrimSuffix(name, "_with"), "_service")
	switch {
	case oneOf(name, verbs...):
		return strings.ToUpper(name)
	case oneOf(name, "any", "route"):
		return "ANY"
	}
	return ""
}

// methods reads `get(list).post(create)` and `web::get().to(list)`.
func (w *walk) methods(n *node, f *frame) []route {
	fn := n.Field("function")
	if n.Kind != "call_expression" || fn == nil {
		return nil
	}
	a := args(n)
	one := func(method string, x *node) []route {
		if method == "" {
			return nil
		}
		if h := w.routeHandler(x, f); h != none {
			return []route{{method: method, handler: h}}
		}
		return nil
	}
	if fn.Kind != "field_expression" {
		name := last(pathOf(fn))
		if name == "on" && len(a) == 2 {
			return one(lastSeg(a[0].Text()), a[1])
		}
		return one(verb(name), arg(a, 0))
	}
	on, m := fn.Field("value"), fn.Field("field")
	if on == nil || m == nil {
		return nil
	}
	name := m.Text()
	if name == "to" {
		// web::get().guard(...).to(handler)
		root := on
		for g := root.Field("function"); g.Is("field_expression") && g.Field("value") != nil; g = root.Field("function") {
			root = g.Field("value")
		}
		method := verb(last(pathOf(root.Field("function"))))
		if method == "" {
			method = "ANY"
		}
		return one(method, arg(a, 0))
	}
	out := w.methods(on, f)
	if v := verb(name); v != "" {
		return append(out, one(v, arg(a, 0))...)
	}
	if oneOf(name, "layer", "route_layer", "wrap") {
		return wrapped(out, w.middlewares(a, f))
	}
	return out
}

// handler is the function a handler expression names, or none.
func (w *walk) handler(n *node, e *env) int {
	if n = bare(n); !n.Is("identifier", "scoped_identifier", "generic_function") {
		return none
	}
	if v := w.infer.infer(n, e); v.is(tFunc) && len(v.ids) > 0 {
		return v.ids[0]
	}
	return none
}

// routeHandler is the same, but a handler can also be written in place:
// `get(|| async { ... })`.
func (w *walk) routeHandler(n *node, f *frame) int {
	n = bare(n)
	if !n.Is("closure_expression") {
		return w.handler(n, f.env)
	}
	if id, ok := w.closures[n]; ok {
		return id
	}
	outer := w.ix.funcs[w.stack[len(w.stack)-1]]
	c := &function{
		id: w.ix.unique(outer.id + ".closure"), label: "inline handler", file: f.file, home: f.home,
		owner: f.owner, node: n, ret: n.Field("return_type"), hasBody: true, captured: f.env.vars,
	}
	for _, p := range n.Field("parameters").Named() {
		x := param{p, nil}
		if p.Kind == "parameter" {
			x = param{p.Field("pattern"), p.Field("type")}
		}
		if x.pattern != nil {
			c.params = append(c.params, x)
		}
	}
	id := len(w.ix.funcs)
	w.closures[n] = id
	w.ix.funcs = append(w.ix.funcs, c)
	return id
}

var literal = regexp.MustCompile(`"([^"]*)"`)

// prefix is `"/api"`, or `[base, "/api"].concat()` without the part that is
// configured.
func (w *walk) prefix(n *node, f *frame) string {
	s := w.string(n, f.env)
	if !strings.HasPrefix(s, "{") {
		return s
	}
	fixed := ""
	found := literal.FindAllStringSubmatch(n.Text(), -1)
	for _, m := range found {
		fixed += m[1]
	}
	if len(found) == 0 {
		return s
	}
	return fixed
}

func (w *walk) middlewares(of []*node, f *frame) []middleware {
	var out []middleware
	for _, n := range of {
		out = append(out, w.middleware(n, f)...)
	}
	return out
}

func (w *walk) middleware(n *node, f *frame) []middleware {
	if g := n.Field("function"); n.Kind == "call_expression" && g != nil && g.Kind != "field_expression" {
		name := last(pathOf(g))
		if strings.HasPrefix(name, "from_fn") || strings.HasPrefix(name, "map_request") || strings.HasPrefix(name, "map_response") {
			// the last argument: from_fn_with_state(state, auth)
			if a := args(n); len(a) > 0 {
				if h := w.handler(a[len(a)-1], f.env); h != none {
					return []middleware{{h, n}}
				}
			}
			return nil
		}
	}
	// a middleware type of the repo's own: wrap(Auth), attach(Cors::new())
	if n.Is("identifier", "scoped_identifier", "call_expression", "struct_expression") {
		if v := w.infer.infer(n, f.env); v.is(tNamed) {
			var out []middleware
			for _, i := range w.serviceMethods(v.id) {
				out = append(out, middleware{i, n})
			}
			return out
		}
	}
	return w.middlewares(n.Named(), f)
}

// serviceMethods lists the code a tower layer, Actix transform or Rocket
// fairing runs per request.
func (w *walk) serviceMethods(id int) []int {
	info := w.ix.types[id]
	called := func(of []int, names ...string) []int {
		var out []int
		for _, i := range of {
			if oneOf(w.ix.funcs[i].name, names...) {
				out = append(out, i)
			}
		}
		return out
	}
	if v, ok := info.extTraits["Fairing"]; ok {
		return called(v, "on_request", "on_response")
	}
	_, transforms := info.extTraits["Transform"]
	_, layers := info.extTraits["Layer"]
	if !transforms && !layers {
		return nil
	}
	// the Service it makes, which lives next to it
	var out []int
	for _, x := range w.ix.types {
		if x.home == info.home {
			out = append(out, called(x.extTraits["Service"], "call")...)
		}
	}
	return out
}

// attributeRoutes lists routes in attributes: `#[get("/x")]`,
// `#[utoipa::path(get, path = "/x")]`.
func (w *walk) attributeRoutes(i int, docs bool) []route {
	var out []route
	add := func(method, path string) {
		// Rocket: `/x?<page>`
		path, _, _ = strings.Cut(path, "?")
		out = append(out, route{method: strings.ToUpper(method), path: path, handler: i})
	}
	for _, a := range w.ix.funcs[i].attrs {
		name, args := attrName(a), attrArgs(a)
		// `#[get(uri = "/x")]` is fine too
		first := literal.FindStringSubmatch(args)
		switch {
		case oneOf(name, verbs...):
			if first != nil {
				add(name, first[1])
			}
		case name == "route" && first != nil:
			found := false
			for _, v := range verbs {
				v := strings.ToUpper(v)
				if strings.Contains(args, `"`+v+`"`) || strings.Contains(args, "("+v) {
					add(v, first[1])
					found = true
				}
			}
			if !found {
				add("ANY", first[1])
			}
		case docs && name == "path":
			at := strings.Index(args, "path")
			if at < 0 {
				break
			}
			path := literal.FindStringSubmatch(args[at:])
			for x := range strings.SplitSeq(strings.TrimLeft(args, "("), ",") {
				if x = strings.TrimSpace(x); path != nil && oneOf(x, verbs...) {
					add(x, path[1])
					break
				}
			}
		}
	}
	return out
}

func join(a, b string) string {
	switch {
	case a == "":
		return b
	case b == "", b == "/":
		return a
	}
	return strings.TrimRight(a, "/") + "/" + strings.TrimLeft(b, "/")
}

func clean(p string) string {
	if !strings.HasPrefix(p, "/") {
		p = "/" + p
	}
	for strings.Contains(p, "//") {
		p = strings.ReplaceAll(p, "//", "/")
	}
	return p
}
