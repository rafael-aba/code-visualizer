package csharp

import (
	"cmp"
	"slices"
	"strings"
)

// Finds ASP.NET controllers, their actions and routes.

type route struct {
	method, path string
	fn           int
	// controller it is served by, which may inherit the action.
	controller int
}

var verbs = map[string]string{
	"HttpGet": "GET", "HttpPost": "POST", "HttpPut": "PUT", "HttpPatch": "PATCH",
	"HttpDelete": "DELETE", "HttpHead": "HEAD", "HttpOptions": "OPTIONS",
}

// classAttrs lists the attributes of a class, its own first and then inherited
// ones.
func (t *infer) classAttrs(id int) []placed {
	var out []placed
	for _, b := range t.allBases(id, nil) {
		if info := t.ix.types[b.id]; info.shape != interfaceShape {
			out = append(out, info.attrs...)
		}
	}
	return out
}

// attrArg is an argument of an attribute. name is nil unless it has one.
type attrArg struct{ name, value *node }

func attrArgs(a *node) []attrArg {
	var out []attrArg
	for _, x := range a.Child("attribute_argument_list").Named() {
		if v := valueOf(x); v != nil {
			out = append(out, attrArg{x.Field("name"), v})
		}
	}
	return out
}

// template is the unnamed string in `[HttpGet("{id}", Name = "x")]`.
func (t *infer) template(file, class int, a *node) (string, bool) {
	for _, x := range attrArgs(a) {
		if x.name == nil {
			v := t.infer(x.value, newEnv(file, class))
			if v.is(tStr) {
				return v.name, true
			}
			break
		}
	}
	return "", false
}

func hasAttr(attrs []placed, name string) bool {
	return slices.ContainsFunc(attrs, func(a placed) bool { return attrName(a.node) == name })
}

func (t *infer) findRoutes() []route {
	var out []route
	seen := map[route]bool{}
	for id, info := range t.ix.types {
		if info.shape != classShape || info.isAbstract {
			continue
		}
		attrs := t.classAttrs(id)
		isController := t.isA(id, "Controller", "ControllerBase", "ApiController", "ODataController") ||
			hasAttr(attrs, "ApiController") ||
			strings.HasSuffix(info.name, "Controller") && hasAttr(attrs, "Route")
		if !isController || hasAttr(attrs, "NonController") {
			continue
		}
		for _, r := range t.controller(id, attrs) {
			if !seen[r] {
				seen[r] = true
				out = append(out, r)
			}
		}
	}
	return out
}

// templates lists what these attributes say, for the ones of a given name.
func (t *infer) templates(class int, attrs []placed, name string) []string {
	var out []string
	for _, a := range attrs {
		if attrName(a.node) == name {
			if s, ok := t.template(a.file, class, a.node); ok {
				out = append(out, s)
			}
		}
	}
	return out
}

func (t *infer) controller(id int, attrs []placed) []route {
	info := t.ix.types[id]
	// Routes on the class itself win over inherited ones.
	prefixes := t.templates(id, info.attrs, "Route")
	if len(prefixes) == 0 {
		prefixes = t.templates(id, attrs, "Route")
		prefixes = prefixes[:min(len(prefixes), 1)]
	}
	tokens := []string{"[controller]", cmp.Or(strings.TrimSuffix(info.name, "Controller"), info.name)}
	for _, a := range attrs {
		if attrName(a.node) == "Area" {
			if s, ok := t.template(a.file, id, a.node); ok {
				tokens = append(tokens, "[area]", s)
			}
			break
		}
	}
	var out []route
	for _, m := range t.actions(id) {
		f := t.ix.funcs[m]
		tokens := append(slices.Clone(tokens), "[action]", strings.TrimSuffix(f.name, "Async"))
		for _, r := range t.actionRoutes(f) {
			bases := prefixes
			tpl := r.template
			switch {
			case strings.HasPrefix(tpl, "/"), strings.HasPrefix(tpl, "~/"):
				bases = []string{""}
			case len(prefixes) == 0 && r.hasTemplate:
				bases = []string{""}
			case len(prefixes) == 0:
				// conventional routing: {controller}/{action}
				bases = []string{"[controller]/[action]"}
			}
			for _, base := range bases {
				path := strings.TrimLeft(base, "~") + "/" + strings.TrimLeft(tpl, "~")
				path = strings.NewReplacer(tokens...).Replace(path)
				out = append(out, route{r.method, clean(path), m, id})
			}
		}
	}
	return out
}

// actions lists a controller's own actions, and those of base controllers it
// does not override.
func (t *infer) actions(id int) []int {
	var out []int
	for _, b := range t.allBases(id, nil) {
		info := t.ix.types[b.id]
		if info.shape == interfaceShape {
			continue
		}
		for _, m := range info.methodIDs() {
			f := t.ix.funcs[m]
			hidden := slices.ContainsFunc(out, func(o int) bool {
				g := t.ix.funcs[o]
				return g.class != f.class && g.name == f.name && len(g.params) == len(f.params)
			})
			if f.isPublic && !f.isStatic && !hidden {
				out = append(out, m)
			}
		}
	}
	return out
}

type actionRoute struct {
	method, template string
	hasTemplate      bool
}

// actionRoutes lists the routes an action's own attributes give it.
func (t *infer) actionRoutes(f *function) []actionRoute {
	var own []actionRoute
	var attrs []placed
	for _, a := range f.attrs {
		attrs = append(attrs, placed{f.file, a})
		name := attrName(a)
		if name == "NonAction" {
			return nil
		}
		if verb := verbs[name]; verb != "" {
			s, ok := t.template(f.file, f.class, a)
			own = append(own, actionRoute{verb, s, ok})
		}
		if name == "AcceptVerbs" {
			for _, x := range attrArgs(a) {
				if v := t.infer(x.value, newEnv(f.file, f.class)); x.name == nil && v.is(tStr) {
					own = append(own, actionRoute{method: strings.ToUpper(v.name)})
				}
			}
		}
	}
	extra := t.templates(f.class, attrs, "Route")
	if len(own) == 0 {
		if len(extra) == 0 {
			// plain MVC page, not an API
			return nil
		}
		own = append(own, actionRoute{method: "ANY"})
	}
	var out []actionRoute
	for _, r := range own {
		if r.hasTemplate || len(extra) == 0 {
			out = append(out, r)
			continue
		}
		for _, s := range extra {
			out = append(out, actionRoute{r.method, s, true})
		}
	}
	return out
}

// clean leaves one leading slash, no doubled or trailing ones, and `{id:int}`
// as `{id}`.
func clean(p string) string {
	out := []rune{'/'}
	// Constraints can themselves contain braces, so go by the outermost pair.
	depth, skip := 0, false
	for _, c := range p {
		switch {
		case c == '{':
			depth++
		case c == '}':
			depth--
			if depth == 0 {
				skip = false
			}
		case (c == ':' || c == '=') && depth > 0:
			skip = true
		}
		if !skip && !(c == '/' && out[len(out)-1] == '/' && depth == 0) {
			out = append(out, c)
		}
	}
	if len(out) > 1 && out[len(out)-1] == '/' {
		out = out[:len(out)-1]
	}
	return string(out)
}
