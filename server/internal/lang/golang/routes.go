package golang

import (
	"maps"
	"slices"
	"strings"
	"unicode"
)

// Finds endpoints by following routers through the code that sets them up:
// groups, prefixes and middleware are often spread over many functions.

const (
	ginPkg  = "github.com/gin-gonic/gin"
	httpPkg = "net/http"
)

var verbs = strings.Fields("GET POST PUT PATCH DELETE HEAD OPTIONS")

// middleware is a function a request passes through.
type middleware struct {
	fn      int
	certain bool
	// at is where it is put in place.
	at *node
}

type router struct {
	// mux: an `http.ServeMux` rather than gin.
	mux bool
	// Gin: the full prefix of this group, and what `Use` has added so far.
	prefix string
	mws    []middleware
	// Mux: where it is mounted in other muxes.
	mounts []mounted
	// Mux: middleware wrapped around the whole thing.
	wraps []middleware
	// Mux: prefix an `http.StripPrefix` around it takes off.
	strip string
}

type mounted struct {
	on     *router
	prefix string
}

type record struct {
	router  *router
	methods []string
	path    string
	handler int
	mws     []middleware
	// root is where this walk of the code started.
	root int
}

type route struct {
	method, path string
	handler      int
	mws          []middleware
}

func findRoutes(t *infer) []route {
	// Twice: routers kept in struct fields may be used by code that is read
	// before the code that puts them there.
	one := newWalk(t, map[member]*router{})
	one.all()
	two := newWalk(t, one.fields)
	two.all()
	return two.finish()
}

type walk struct {
	*infer
	records []record
	// fields holds routers kept in struct fields.
	fields map[member]*router
	// globals holds routers kept in package variables.
	globals    map[member]*router
	defaultMux *router
	// entered holds functions reached from others that hand them a router or
	// use theirs.
	entered map[int]bool
	stack   []int
	root    int
}

func newWalk(t *infer, fields map[member]*router) *walk {
	return &walk{
		infer: t, fields: fields, globals: map[member]*router{}, entered: map[int]bool{},
		defaultMux: &router{mux: true},
	}
}

// frame is one run of one function.
type frame struct {
	*env
	routers map[string]*router
	// exprs holds the expression each local was last set to.
	exprs    map[string]*node
	done     map[*node]*router
	returned *router
}

func newFrame(e *env, routers map[string]*router) *frame {
	return &frame{env: e, routers: routers, exprs: map[string]*node{}, done: map[*node]*router{}}
}

func (w *walk) isRouterType(file int, n *node) bool {
	v := w.typ(file, n)
	return v.is(tExt) &&
		(v.ext.pkg == ginPkg && oneOf(v.ext.path, "Engine", "RouterGroup", "IRouter", "IRoutes") ||
			v.ext.pkg == httpPkg && v.ext.path == "ServeMux")
}

func (w *walk) all() {
	// package-level `var router = gin.Default()`
	for id, p := range w.ix.pkgs {
		for _, name := range slices.Sorted(maps.Keys(p.vars)) {
			v := p.vars[name]
			if r := w.eval(v.value, newFrame(fileEnv(v.file), map[string]*router{})); r != nil {
				w.globals[member{id, name}] = r
			}
		}
	}
	// Functions that are given a router are run by the code that calls them.
	var given []int
	for i, f := range w.ix.funcs {
		if f.parent != none {
			continue
		}
		if slices.ContainsFunc(f.params, func(p binding) bool { return w.isRouterType(f.file, p.typ) }) {
			given = append(given, i)
			continue
		}
		w.root = i
		w.run(i, map[string]*router{})
	}
	// Set-up functions nobody in the repo calls with a router we know.
	for _, i := range given {
		if w.entered[i] {
			continue
		}
		w.root = i
		f := w.ix.funcs[i]
		bound := map[string]*router{}
		for _, p := range f.params {
			if w.isRouterType(f.file, p.typ) {
				bound[p.name] = &router{mux: strings.Contains(p.typ.Text(), "ServeMux")}
			}
		}
		w.run(i, bound)
	}
}

// telling holds signs that a function has something to do with routes.
var telling = []string{
	"gin.", "http.", ".GET(", ".POST(", ".PUT(", ".PATCH(", ".DELETE(", ".HandleFunc(",
	".Handle(", ".Any(", ".Use(", ".Group(", "outer", "oute(", "outes(", "andler(", "Mux", "mux",
}

func containsAny(s string, of []string) bool {
	return slices.ContainsFunc(of, func(k string) bool { return strings.Contains(s, k) })
}

// run goes through a function, with these routers as its parameters. It
// returns the router the function does.
func (w *walk) run(fn int, bound map[string]*router) *router {
	if slices.Contains(w.stack, fn) || len(w.stack) > 30 {
		return nil
	}
	body := w.ix.funcs[fn].node.Field("body")
	if body == nil || len(bound) == 0 && !containsAny(body.Text(), telling) {
		return nil
	}
	w.stack = append(w.stack, fn)
	f := newFrame(w.fnEnv(fn), bound)
	w.visit(body, f)
	w.stack = w.stack[:len(w.stack)-1]
	return f.returned
}

// visit goes through statements, in order.
func (w *walk) visit(n *node, f *frame) {
	switch n.Kind {
	case "short_var_declaration", "assignment_statement":
		r := n.Field("right").Named()
		for i, l := range n.Field("left").Named() {
			v := arg(r, i)
			if i == 0 && v == nil {
				v = arg(r, 0)
			}
			if v != nil {
				w.set(l, v, f)
			}
		}
	case "var_spec":
		values := n.Field("value").Named()
		for i, l := range n.Fields("name") {
			if i < len(values) {
				w.set(l, values[i], f)
			}
		}
	case "return_statement":
		for _, c := range n.Named() {
			items := []*node{c}
			if c.Kind == "expression_list" {
				items = c.Named()
			}
			for _, x := range items {
				if r := w.eval(x, f); r != nil && f.returned == nil {
					f.returned = r
				}
			}
		}
	case "call_expression", "composite_literal", "func_literal":
		w.eval(n, f)
	default:
		for _, c := range n.Named() {
			w.visit(c, f)
		}
	}
}

func (w *walk) set(l, v *node, f *frame) {
	r := w.eval(v, f)
	switch l.Kind {
	case "identifier":
		name := l.Text()
		f.exprs[name] = v
		if r == nil {
			return
		}
		id := w.ix.filePkg[f.file]
		_, local := f.vars[name]
		if _, global := w.ix.pkgs[id].vars[name]; global && !local {
			w.globals[member{id, name}] = r
		}
		f.routers[name] = r
	case "selector_expression":
		o, x := l.Field("operand"), l.Field("field")
		if r == nil || o == nil || x == nil {
			return
		}
		if v := w.infer.infer(o, f.env); v.is(tNamed) {
			w.fields[member{v.id, x.Text()}] = r
		}
	}
}

// eval is the router an expression evaluates to, running whatever it calls on
// the way.
func (w *walk) eval(n *node, f *frame) *router {
	if n == nil {
		return nil
	}
	if r, ok := f.done[n]; ok {
		return r
	}
	r := w.evalInner(n, f)
	f.done[n] = r
	return r
}

func (w *walk) evalInner(n *node, f *frame) *router {
	switch n.Kind {
	case "identifier":
		name := n.Text()
		if r := f.routers[name]; r != nil {
			return r
		}
		if _, local := f.vars[name]; local {
			return nil
		}
		return w.globals[member{w.ix.filePkg[f.file], name}]
	case "selector_expression":
		o, x := n.Field("operand"), n.Field("field")
		if o == nil || x == nil {
			return nil
		}
		switch v := w.infer.infer(o, f.env); {
		case v.is(tNamed):
			w.eval(o, f)
			return w.fieldRouter(v.id, x.Text())
		case v.is(tPkg) && v.pkg.id != none:
			return w.globals[member{v.pkg.id, x.Text()}]
		case v.is(tPkg) && v.pkg.path == httpPkg && x.Text() == "DefaultServeMux":
			return w.defaultMux
		}
		// engine.RouterGroup
		return w.eval(o, f)
	case "unary_expression", "parenthesized_expression", "literal_element":
		if inner := bare(n); inner != n {
			return w.eval(inner, f)
		}
	case "composite_literal":
		v := w.infer.infer(n, f.env)
		for _, e := range n.Field("body").Named() {
			key, value := (*node)(nil), e
			if e.Kind == "keyed_element" {
				key, value = e.Field("key"), e.Field("value")
			}
			if r := w.eval(value, f); r != nil && key != nil && v.is(tNamed) {
				w.fields[member{v.id, key.Text()}] = r
			}
		}
	case "func_literal":
		if b := n.Field("body"); b != nil {
			before := f.returned
			w.visit(b, f)
			f.returned = before
		}
	case "call_expression":
		return w.evalCall(n, f)
	default:
		for _, c := range n.Named() {
			w.eval(c, f)
		}
	}
	return nil
}

func (w *walk) fieldRouter(id int, name string) *router {
	// `s.GET` on a struct that embeds *gin.Engine
	for _, name := range []string{name, "Engine", "RouterGroup", "ServeMux"} {
		if r := w.fields[member{id, name}]; r != nil {
			return r
		}
	}
	return nil
}

func (w *walk) evalCall(n *node, f *frame) *router {
	fn := n.Field("function")
	if fn == nil {
		return nil
	}
	a := args(n)
	if fn.Kind == "selector_expression" {
		o, x := fn.Field("operand"), fn.Field("field")
		if o == nil || x == nil {
			return nil
		}
		name := x.Text()
		if v := w.infer.infer(o, f.env); v.is(tPkg) && v.pkg.id == none {
			switch {
			case v.pkg.path == ginPkg && oneOf(name, "New", "Default"):
				return &router{}
			case v.pkg.path == httpPkg && name == "NewServeMux":
				return &router{mux: true}
			case v.pkg.path == httpPkg && oneOf(name, "HandleFunc", "Handle"):
				return w.muxCall(w.defaultMux, name, a, f)
			case v.pkg.path == httpPkg && name == "StripPrefix":
				r := w.eval(arg(a, 1), f)
				if r != nil {
					r.strip = w.string(a[0], f.env)
				}
				return r
			}
		}
		if r := w.eval(o, f); r != nil {
			call := w.ginCall
			if r.mux {
				call = w.muxCall
			}
			if out := call(r, name, a, f); out != nil {
				return out
			}
		}
	}

	var given []*router
	for _, x := range a {
		given = append(given, w.eval(x, f))
	}
	v := w.infer.infer(fn, f.env)
	if !v.is(tFunc) {
		// A library wrapper, such as cors.Handler(mux), gives the mux back.
		for _, r := range given {
			if r != nil && r.mux {
				return r
			}
		}
		return nil
	}
	if len(v.ids) == 0 {
		return nil
	}
	callee := v.ids[0]
	g := w.ix.funcs[callee]
	givesHandler, givesRouter := false, false
	for _, r := range results(g.node) {
		givesHandler = givesHandler || strings.HasSuffix(r.Text(), "Handler")
		givesRouter = givesRouter || containsAny(r.Text(), []string{"Handler", "Engine", "ServeMux", "RouterGroup"})
	}
	bound := map[string]*router{}
	for i, r := range given {
		if r == nil || i >= len(g.params) {
			continue
		}
		p := g.params[i]
		if r.mux && givesHandler && strings.HasSuffix(p.typ.Text(), "Handler") {
			mw := middleware{callee, true, n}
			if !slices.Contains(r.wraps, mw) {
				r.wraps = append(r.wraps, mw)
			}
			return r
		}
		bound[p.name] = r
	}
	// Not when it only makes one handler: those are not set-up code.
	if len(bound) == 0 && (!givesRouter || !setsUpRoutes(g)) {
		return nil
	}
	if callee != w.root {
		w.entered[callee] = true
	}
	return w.run(callee, bound)
}

func setsUpRoutes(f *function) bool {
	return strings.Contains(f.label, "oute") ||
		containsAny(f.node.Field("body").Text(), []string{"gin.New", "gin.Default", "NewServeMux", "outer", "outes", "Mux"})
}

// ---- gin

func (w *walk) ginCall(r *router, name string, a []*node, f *frame) *router {
	var methods []string
	switch {
	case name == "Use":
		for _, x := range a {
			r.mws = append(r.mws, w.middleware(x, f)...)
		}
		return r
	case name == "Group":
		path := ""
		if len(a) > 0 {
			path = w.string(a[0], f.env)
		}
		out := &router{prefix: join(r.prefix, path), mws: slices.Clone(r.mws)}
		for _, x := range a[min(len(a), 1):] {
			out.mws = append(out.mws, w.middleware(x, f)...)
		}
		return out
	case oneOf(name, verbs...):
		methods = []string{name}
	case name == "Any":
		methods = []string{"ANY"}
	case name == "Handle" && len(a) > 0:
		methods, a = []string{methodName(a[0])}, a[1:]
	case name == "Match" && len(a) > 0 && a[0].Field("body") != nil:
		for _, m := range a[0].Field("body").Named() {
			methods = append(methods, methodName(m))
		}
		a = a[1:]
	default:
		return nil
	}
	if len(a) < 2 {
		return nil
	}
	path := join(r.prefix, w.string(a[0], f.env))
	mws := slices.Clone(r.mws)
	for _, x := range a[1 : len(a)-1] {
		mws = append(mws, w.middleware(x, f)...)
	}
	handler, more := w.handler(a[len(a)-1], f, 0)
	if handler != none {
		w.record(r, methods, path, handler, append(mws, more...))
	}
	return r
}

// methodName reads `http.MethodGet` or `"GET"`.
func methodName(n *node) string {
	n = bare(n)
	if i := strings.LastIndex(n.Text(), "Method"); i >= 0 && n.Kind == "selector_expression" {
		return strings.ToUpper(n.Text()[i+len("Method"):])
	}
	return strings.ToUpper(unquote(n.Text()))
}

func (w *walk) record(r *router, methods []string, path string, handler int, mws []middleware) {
	w.records = append(w.records, record{r, methods, path, handler, mws, w.root})
}

// ---- net/http

func (w *walk) muxCall(r *router, name string, a []*node, f *frame) *router {
	if !oneOf(name, "Handle", "HandleFunc") || len(a) < 2 {
		return nil
	}
	path := w.string(a[0], f.env)
	var methods []string
	// `GET /users`, or a lone path
	if i := strings.IndexFunc(path, unicode.IsSpace); i >= 0 && oneOf(path[:i], verbs...) {
		methods = []string{path[:i]}
		path = strings.TrimSpace(path[i:])
	}
	// `example.com/users` is a path on one host
	if i := strings.IndexByte(path, '/'); i > 0 && path[0] != '{' {
		path = path[i:]
	}
	if sub := w.eval(a[1], f); sub != nil {
		if sub != r {
			sub.mounts = append(sub.mounts, mounted{r, sub.strip})
			sub.strip = ""
		}
		return r
	}
	handler, mws := w.handler(a[1], f, 0)
	if handler == none {
		return r
	}
	if methods == nil {
		methods = checkedMethods(w.ix.funcs[handler].node)
	}
	if methods == nil {
		methods = []string{"ANY"}
	}
	w.record(r, methods, path, handler, mws)
	return r
}

// checkedMethods lists the methods a handler compares `r.Method` with.
func checkedMethods(n *node) []string {
	var out []string
	add := func(n *node) {
		t := n.Text()
		m := unquote(t)
		if i := strings.LastIndex(t, "Method"); i >= 0 && strings.HasPrefix(t, "http.") {
			m = t[i+len("Method"):]
		}
		if m = strings.ToUpper(m); oneOf(m, verbs...) && !slices.Contains(out, m) {
			out = append(out, m)
		}
	}
	isMethod := func(n *node) bool {
		return n.Is("selector_expression") && strings.HasSuffix(n.Text(), ".Method")
	}
	var look func(n *node)
	look = func(n *node) {
		switch n.Kind {
		case "binary_expression":
			if l, r := n.Field("left"), n.Field("right"); l != nil && r != nil {
				if isMethod(l) {
					add(r)
				} else if isMethod(r) {
					add(l)
				}
			}
		case "expression_switch_statement":
			if !isMethod(n.Field("value")) {
				break
			}
			for _, c := range n.Named() {
				if c.Kind == "expression_case" {
					for _, x := range c.Field("value").Named() {
						add(x)
					}
				}
			}
		}
		for _, c := range n.Named() {
			look(c)
		}
	}
	look(n)
	return out
}

// ---- handlers

// takesRequest reports whether any of these parameters is a request, or where
// the response goes.
func takesRequest(params []binding) bool {
	return slices.ContainsFunc(params, func(p binding) bool {
		return containsAny(p.typ.Text(), []string{"gin.Context", "http.Request"})
	})
}

// handlerLike: could this argument be a handler, rather than some option?
func (w *walk) handlerLike(n *node, f *frame, depth int) bool {
	if depth > 6 {
		return false
	}
	servesHTTP := func(v *ty) bool { return v.is(tNamed) && w.ix.findMethod(v.id, "ServeHTTP") != none }
	switch n.Kind {
	case "func_literal":
		return true
	case "identifier", "selector_expression":
		switch v := w.infer.infer(n, f.env); {
		case v.is(tFunc):
			return slices.ContainsFunc(v.ids, func(i int) bool {
				params := w.ix.funcs[i].params
				return takesRequest(params) || slices.ContainsFunc(params, func(p binding) bool {
					return strings.Contains(p.typ.Text(), "http.ResponseWriter")
				})
			})
		case v.is(tNamed):
			return servesHTTP(v)
		case v.is(tExt):
			return strings.HasSuffix(v.ext.path, "Handler") || strings.HasSuffix(v.ext.path, "HandlerFunc")
		}
		x := f.exprs[n.Text()]
		return x != nil && x != n && w.handlerLike(x, f, depth+1)
	case "call_expression":
		switch v := w.infer.infer(n.Field("function"), f.env); {
		case v.is(tFunc):
			return len(v.ids) > 0 && slices.ContainsFunc(results(w.ix.funcs[v.ids[0]].node), func(r *node) bool {
				return strings.Contains(r.Text(), "Handler")
			})
		case v.is(tExt):
			return slices.ContainsFunc(args(n), func(a *node) bool { return w.handlerLike(a, f, depth+1) })
		}
	case "unary_expression", "composite_literal", "parenthesized_expression":
		return servesHTTP(w.infer.infer(n, f.env))
	}
	return false
}

// handler is the function behind a handler expression, or none, and the
// middleware wrapped around it.
func (w *walk) handler(n *node, f *frame, depth int) (int, []middleware) {
	n = bare(n)
	if depth > 8 || n == nil {
		return none, nil
	}
	first := func(ids []int) int {
		if len(ids) == 0 {
			return none
		}
		return ids[0]
	}
	switch n.Kind {
	case "func_literal":
		if id, ok := w.ix.literals[n]; ok {
			return id, nil
		}
	case "variadic_argument":
		// `handlers...`
		return w.handler(n.NamedChild(0), f, depth+1)
	case "identifier", "selector_expression", "composite_literal":
		switch v := w.infer.infer(n, f.env); {
		case v.is(tFunc):
			return first(v.ids), nil
		case v.is(tNamed):
			return w.ix.findMethod(v.id, "ServeHTTP"), nil
		}
		if x := f.exprs[n.Text()]; x != nil && x != n {
			return w.handler(x, f, depth+1)
		}
	case "call_expression":
		a := args(n)
		at := len(a) - 1
		for at >= 0 && !w.handlerLike(a[at], f, 0) {
			at--
		}
		v := w.infer.infer(n.Field("function"), f.env)
		switch {
		case at < 0 && v.is(tFunc):
			// newHandler(deps)
			return first(v.ids), nil
		case at < 0:
			// a library's own middleware applied twice: auth.New(opts)(handler)
			return none, nil
		case !v.is(tFunc):
			// http.HandlerFunc(x), gin.WrapF(x)
			return w.handler(a[at], f, depth+1)
		}
		// auth(handler)
		h, more := w.handler(a[at], f, depth+1)
		if h == none {
			return first(v.ids), nil
		}
		mws := w.functions(v, n)
		// everything before the handler in the same call
		for _, y := range a[:at] {
			if w.handlerLike(y, f, 0) {
				mws = append(mws, w.middleware(y, f)...)
			}
		}
		return h, append(mws, more...)
	}
	return none, nil
}

// functions lists functions put in place as middleware.
func (w *walk) functions(v *ty, at *node) []middleware {
	var out []middleware
	for _, id := range v.ids {
		out = append(out, middleware{id, v.certain, at})
	}
	return out
}

func (w *walk) middleware(n *node, f *frame) []middleware {
	n = bare(n)
	switch n.Kind {
	case "func_literal":
		if id, ok := w.ix.literals[n]; ok {
			return []middleware{{id, true, n}}
		}
	case "identifier", "selector_expression":
		if v := w.infer.infer(n, f.env); v.is(tFunc) {
			return w.functions(v, n)
		}
		if x := f.exprs[n.Text()]; x != n && x.Is("call_expression") {
			return w.middleware(x, f)
		}
	case "call_expression":
		if v := w.infer.infer(n.Field("function"), f.env); v.is(tFunc) {
			return w.functions(v, n)
		}
	}
	return nil
}

// ---- results

func (w *walk) finish() []route {
	type key struct {
		method, path string
		handler      int
	}
	seen := map[key]bool{}
	var out []route
	for _, r := range w.records {
		// Seen better from the code that calls this function.
		if w.entered[r.root] {
			continue
		}
		for _, m := range mounts(r.router, 0) {
			path := r.path
			if r.router.mux {
				path = join(m.prefix, path)
			}
			path = clean(path)
			var mws []middleware
			for _, mw := range slices.Concat(m.wraps, r.mws) {
				same := func(o middleware) bool { return o.fn == mw.fn }
				if mw.fn != r.handler && !slices.ContainsFunc(mws, same) {
					mws = append(mws, mw)
				}
			}
			for _, method := range r.methods {
				if k := (key{method, path, r.handler}); !seen[k] {
					seen[k] = true
					out = append(out, route{method, path, r.handler, mws})
				}
			}
		}
	}
	return out
}

// reach is a way to get to a mux.
type reach struct {
	prefix string
	wraps  []middleware
}

func mounts(r *router, depth int) []reach {
	if len(r.mounts) == 0 || depth > 6 {
		return []reach{{"", r.wraps}}
	}
	// Often mounted twice: under a configurable base path, and without one.
	dynamic := func(m mounted) bool { return strings.HasPrefix(m.prefix, "{") }
	all := !slices.ContainsFunc(r.mounts, func(m mounted) bool { return !dynamic(m) })
	var out []reach
	for _, m := range r.mounts {
		if dynamic(m) && !all {
			continue
		}
		for _, parent := range mounts(m.on, depth+1) {
			full := join(parent.prefix, m.prefix)
			if !slices.ContainsFunc(out, func(o reach) bool { return o.prefix == full }) {
				out = append(out, reach{full, slices.Concat(parent.wraps, r.wraps)})
			}
		}
	}
	return out
}

func join(a, b string) string {
	if a != "" && b != "" && !strings.HasSuffix(a, "/") && !strings.HasPrefix(b, "/") {
		return a + "/" + b
	}
	return a + b
}

func clean(p string) string {
	if !strings.HasPrefix(p, "/") && !strings.HasPrefix(p, "{") {
		p = "/" + p
	}
	var out strings.Builder
	for i := range len(p) {
		if i == 0 || p[i] != '/' || p[i-1] != '/' {
			out.WriteByte(p[i])
		}
	}
	return out.String()
}
