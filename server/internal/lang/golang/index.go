package golang

import (
	"slices"
	"strconv"
	"strings"
	"unicode"

	"github.com/rafael-aba/code-visualizer/server/internal/syntax"
)

// The symbol table: every package, function, method and type in the repo's Go
// code.

type node = syntax.Node

type file struct {
	path, src string
	root      *node
}

// none stands for "no function", "no type" or "no package".
const none = -1

// pkgRef is a package an import leads to.
type pkgRef struct {
	// id of a package in the repo, or none.
	id int
	// path of one outside it
	path string
}

// variable is a package-level variable or constant: where it is, its type and
// its value.
type variable struct {
	file       int
	typ, value *node
}

type pkg struct {
	name         string
	funcs, types map[string]int
	vars         map[string]variable
}

// binding is a name and the type that goes with it.
type binding struct {
	name string
	typ  *node
}

type function struct {
	id, label, name string
	file            int
	// recv is the receiver's type, or none; recvName its variable.
	recv     int
	recvName string
	// parent is, for a function literal, the function it is written in.
	parent int
	node   *node
	params []binding
}

type shape uint8

const (
	// otherShape: `type Status string`, `type Users []User`, `type A = B`.
	otherShape shape = iota
	structShape
	interfaceShape
)

type constant struct{ name, value string }

type typeInfo struct {
	id, name string
	file     int
	// node is the `type_spec`, and body what comes after the name.
	node, body *node
	shape      shape
	fields     []binding
	embeds     []*node
	methods    map[string]int
	// specs holds the methods an interface asks for.
	specs []binding
	// consts holds the `const X Status = "x"` values of this type.
	consts []constant
	// Filled in by link.
	embedIDs, impls []int
}

// module is a go.mod: its directory, and the module path it declares.
type module struct{ dir, path string }

type index struct {
	files   []*file
	pkgs    []*pkg
	filePkg []int
	imports []map[string]pkgRef
	funcs   []*function
	types   []*typeInfo
	// literals holds function literals that are handed to a router.
	literals      map[*node]int
	methodsByName map[string][]int
	ids           map[string]int
	signatures    map[*node]string
}

// routing holds router methods whose function-literal arguments are handlers.
var routing = strings.Fields(
	"GET POST PUT PATCH DELETE HEAD OPTIONS Any Match Handle HandleFunc Use Group")

func unquote(s string) string { return strings.Trim(s, "\"`") }

func oneOf(s string, of ...string) bool { return slices.Contains(of, s) }

// defaultName is the name an import is used under when the code does not give
// one.
func defaultName(path string) string {
	parts := strings.Split(path, "/")
	last := parts[len(parts)-1]
	isVersion := len(last) > 1 && last[0] == 'v' && strings.Trim(last[1:], "0123456789") == ""
	if isVersion && len(parts) > 1 {
		last = parts[len(parts)-2]
	}
	// gopkg.in/yaml.v3, go-redis, redis-go
	last, _, _ = strings.Cut(last, ".v")
	last = strings.TrimSuffix(strings.TrimPrefix(last, "go-"), "-go")
	return strings.ReplaceAll(last, "-", "_")
}

// params reads `(a, b int, c ...string)`; unnamed parameters get "".
func params(fn *node) []binding { return bindings(fn.Field("parameters")) }

func bindings(list *node) []binding {
	var out []binding
	for _, p := range list.Named() {
		typ := p.Field("type")
		if typ == nil {
			continue
		}
		names := p.Fields("name")
		if len(names) == 0 {
			out = append(out, binding{"", typ})
		}
		for _, n := range names {
			out = append(out, binding{n.Text(), typ})
		}
	}
	return out
}

// results holds the types of a function's results.
func results(fn *node) []*node {
	r := fn.Field("result")
	if r == nil {
		return nil
	}
	if r.Kind != "parameter_list" {
		return []*node{r}
	}
	var out []*node
	for _, b := range bindings(r) {
		out = append(out, b.typ)
	}
	return out
}

func newIndex(files []*file, modules []module) *index {
	ix := &index{
		files:         files,
		literals:      map[*node]int{},
		methodsByName: map[string][]int{},
		ids:           map[string]int{},
		signatures:    map[*node]string{},
	}
	dirs := map[string]int{}
	for _, f := range files {
		dir := f.path[:max(strings.LastIndexByte(f.path, '/'), 0)]
		id, ok := dirs[dir]
		if !ok {
			id = len(ix.pkgs)
			dirs[dir] = id
			ix.pkgs = append(ix.pkgs, &pkg{
				funcs: map[string]int{}, types: map[string]int{}, vars: map[string]variable{},
			})
		}
		ix.filePkg = append(ix.filePkg, id)
		for _, n := range f.root.Named() {
			if name := n.NamedChild(0); n.Kind == "package_clause" && name != nil {
				ix.pkgs[id].name = name.Text()
				break
			}
		}
	}
	ix.readImports(dirs, modules)

	for i, f := range files {
		for _, d := range f.root.Named() {
			switch d.Kind {
			case "type_declaration":
				for _, s := range d.Named() {
					ix.addType(i, s)
				}
			case "var_declaration", "const_declaration":
				for _, s := range d.Named() {
					if s.Kind != "var_spec_list" {
						ix.addVars(i, s)
						continue
					}
					for _, s := range s.Named() {
						ix.addVars(i, s)
					}
				}
			}
		}
	}
	// Methods need their types to exist.
	for i, f := range files {
		for _, d := range f.root.Named() {
			switch d.Kind {
			case "function_declaration", "method_declaration":
				ix.addFunc(i, d)
			case "const_declaration":
				ix.addConsts(i, d)
			}
		}
	}
	for i, f := range ix.funcs {
		if f.recv != none {
			ix.methodsByName[f.name] = append(ix.methodsByName[f.name], i)
		}
	}
	ix.link()
	return ix
}

func (ix *index) readImports(dirs map[string]int, modules []module) {
	// Import path of every package in the repo.
	byImport := map[string]int{}
	for dir, id := range dirs {
		home := -1
		for i, m := range modules {
			inside := m.dir == "" || dir == m.dir || strings.HasPrefix(dir, m.dir+"/")
			if inside && (home < 0 || len(m.dir) >= len(modules[home].dir)) {
				home = i
			}
		}
		if home < 0 {
			continue
		}
		m := modules[home]
		rest := strings.TrimLeft(dir[len(m.dir):], "/")
		if rest == "" {
			byImport[m.path] = id
		} else {
			byImport[m.path+"/"+rest] = id
		}
	}
	for _, f := range ix.files {
		imports := map[string]pkgRef{}
		for _, d := range f.root.Named() {
			if d.Kind != "import_declaration" {
				continue
			}
			var specs []*node
			for _, c := range d.Named() {
				if c.Kind == "import_spec" {
					specs = append(specs, c)
				} else {
					specs = append(specs, c.Named()...)
				}
			}
			for _, s := range specs {
				if s.Field("path") == nil {
					continue
				}
				path := unquote(s.Field("path").Text())
				target, name := pkgRef{none, path}, defaultName(path)
				if id, ok := byImport[path]; ok {
					target, name = pkgRef{id: id}, ix.pkgs[id].name
				}
				if n := s.Field("name"); n != nil {
					name = n.Text()
				}
				imports[name] = target
			}
		}
		ix.imports = append(ix.imports, imports)
	}
}

func (ix *index) pkgOf(file int) *pkg { return ix.pkgs[ix.filePkg[file]] }

func (ix *index) unique(id string) string {
	ix.ids[id]++
	if n := ix.ids[id]; n > 1 {
		return id + "#" + strconv.Itoa(n)
	}
	return id
}

func (ix *index) addType(file int, spec *node) {
	n, body := spec.Field("name"), spec.Field("type")
	if n == nil || body == nil {
		return
	}
	t := &typeInfo{name: n.Text(), file: file, node: spec, body: body, methods: map[string]int{}}
	switch body.Kind {
	case "struct_type":
		t.shape = structShape
		for _, list := range body.Named() {
			for _, b := range bindings(list) {
				if b.name == "" {
					t.embeds = append(t.embeds, b.typ)
				} else {
					t.fields = append(t.fields, b)
				}
			}
		}
	case "interface_type":
		t.shape = interfaceShape
		for _, m := range body.Named() {
			switch m.Kind {
			case "method_elem":
				if n := m.Field("name"); n != nil {
					t.specs = append(t.specs, binding{n.Text(), m})
				}
			case "type_elem":
				t.embeds = append(t.embeds, m.Named()...)
			}
		}
	}
	t.id = ix.unique("class:" + ix.files[file].path + "::" + t.name)
	ix.pkgOf(file).types[t.name] = len(ix.types)
	ix.types = append(ix.types, t)
}

func (ix *index) addVars(file int, spec *node) {
	values := spec.Field("value").Named()
	for i, n := range spec.Fields("name") {
		v := variable{file: file, typ: spec.Field("type")}
		if i < len(values) {
			v.value = values[i]
		} else if len(values) > 0 {
			// `var a, b = f()` gives both names the one call
			v.value = values[0]
		}
		ix.pkgOf(file).vars[n.Text()] = v
	}
}

// addConsts collects `const ( A Status = iota; B; C )` under the type `Status`.
func (ix *index) addConsts(file int, decl *node) {
	current := none
	for _, s := range decl.Named() {
		value := s.Field("value")
		if t := s.Field("type"); t != nil {
			current = none
			if id, ok := ix.pkgOf(file).types[t.Text()]; ok {
				current = id
			}
		} else if value != nil {
			current = none
		}
		if current == none {
			continue
		}
		for _, n := range s.Fields("name") {
			if name := n.Text(); name != "_" {
				t := ix.types[current]
				t.consts = append(t.consts, constant{name, value.Text()})
			}
		}
	}
}

func (ix *index) addFunc(file int, n *node) {
	if n.Field("name") == nil {
		return
	}
	f := &function{
		name: n.Field("name").Text(), file: file, recv: none, parent: none, node: n, params: params(n),
	}
	f.label = f.name
	if r := bindings(n.Field("receiver")); len(r) > 0 {
		if t, ok := ix.pkgOf(file).types[baseName(r[0].typ)]; ok {
			f.recv, f.recvName = t, r[0].name
			f.label = ix.types[t].name + "." + f.name
		}
	}
	f.id = ix.unique("fn:" + ix.files[file].path + "::" + f.label)
	id := len(ix.funcs)
	ix.funcs = append(ix.funcs, f)
	var home map[string]int
	if f.recv != none {
		home = ix.types[f.recv].methods
	} else if n.Kind == "function_declaration" {
		home = ix.pkgOf(file).funcs
	}
	if _, taken := home[f.name]; home != nil && !taken {
		home[f.name] = id
	}
	ix.findLiterals(id, n.Field("body"))
}

// findLiterals gives inline route handlers an identity of their own.
func (ix *index) findLiterals(parent int, n *node) {
	if n == nil {
		return
	}
	if n.Kind == "call_expression" && oneOf(n.Field("function").Field("field").Text(), routing...) {
		outer := ix.funcs[parent]
		for _, l := range literalsIn(n.Field("arguments")) {
			ix.literals[l] = len(ix.funcs)
			ix.funcs = append(ix.funcs, &function{
				id:    ix.unique("fn:" + ix.files[outer.file].path + "::" + outer.label + ".func"),
				label: "inline handler", file: outer.file, recv: none, parent: parent, node: l,
				params: params(l),
			})
		}
	}
	for _, c := range n.Named() {
		ix.findLiterals(parent, c)
	}
}

func literalsIn(n *node) []*node {
	if n.Is("func_literal") {
		return []*node{n}
	}
	var out []*node
	for _, c := range n.Named() {
		out = append(out, literalsIn(c)...)
	}
	return out
}

// ---- types

// typeOf is the repo type a type expression names, pointers and generics
// aside, or none.
func (ix *index) typeOf(file int, n *node) int {
	if n == nil {
		return none
	}
	switch n.Kind {
	case "type_identifier", "identifier":
		if t, ok := ix.pkgOf(file).types[n.Text()]; ok {
			return t
		}
	case "qualified_type":
		p, ok := ix.imports[file][n.Field("package").Text()]
		if !ok || p.id == none {
			return none
		}
		if t, ok := ix.pkgs[p.id].types[n.Field("name").Text()]; ok {
			return t
		}
	case "pointer_type", "parenthesized_type":
		return ix.typeOf(file, n.NamedChild(0))
	case "generic_type":
		return ix.typeOf(file, n.Field("type"))
	}
	return none
}

func (ix *index) link() {
	for i, t := range ix.types {
		for _, e := range t.embeds {
			if x := ix.typeOf(t.file, e); x != none && x != i {
				t.embedIDs = append(t.embedIDs, x)
			}
		}
	}
	// Go interfaces are satisfied by having the methods.
	for i, t := range ix.types {
		if t.shape != interfaceShape {
			continue
		}
		specs := ix.specSignatures(i, 0)
		if len(specs) == 0 {
			continue
		}
		for j, o := range ix.types {
			if o.shape != interfaceShape && !slices.ContainsFunc(specs, func(s constant) bool {
				got, ok := ix.methodSignature(j, s.name, 0)
				return !ok || got != s.value
			}) {
				t.impls = append(t.impls, j)
			}
		}
	}
}

// specSignatures holds the name and signature of each method an interface asks
// for.
func (ix *index) specSignatures(i, depth int) []constant {
	t := ix.types[i]
	var out []constant
	for _, s := range t.specs {
		out = append(out, constant{s.name, ix.signature(s.typ)})
	}
	if depth < 6 {
		for _, e := range t.embedIDs {
			out = append(out, ix.specSignatures(e, depth+1)...)
		}
	}
	return out
}

func (ix *index) methodSignature(i int, name string, depth int) (string, bool) {
	t := ix.types[i]
	if m, ok := t.methods[name]; ok {
		return ix.signature(ix.funcs[m].node), true
	}
	if m := spec(t, name); m != nil {
		return ix.signature(m), true
	}
	if depth <= 5 {
		for _, e := range t.embedIDs {
			if s, ok := ix.methodSignature(e, name, depth+1); ok {
				return s, true
			}
		}
	}
	return "", false
}

// spec is the declaration of a method an interface asks for itself.
func spec(t *typeInfo, name string) *node {
	for _, s := range t.specs {
		if s.name == name {
			return s.typ
		}
	}
	return nil
}

// signature holds parameter and result types, without package names: `User`
// and `model.User` are the same type seen from different packages.
func (ix *index) signature(n *node) string {
	if s, ok := ix.signatures[n]; ok {
		return s
	}
	clean := func(t *node) string {
		var out, word strings.Builder
		for _, c := range t.Text() {
			switch {
			case c == '.' && word.Len() > 0:
				word.Reset()
			case unicode.IsLetter(c) || unicode.IsNumber(c) || c == '_':
				word.WriteRune(c)
			default:
				out.WriteString(word.String())
				word.Reset()
				if !unicode.IsSpace(c) {
					out.WriteRune(c)
				}
			}
		}
		out.WriteString(word.String())
		return strings.ReplaceAll(out.String(), "interface{}", "any")
	}
	var p, r []string
	for _, b := range params(n) {
		p = append(p, clean(b.typ))
	}
	for _, t := range results(n) {
		r = append(r, clean(t))
	}
	s := "(" + strings.Join(p, ",") + ")(" + strings.Join(r, ",") + ")"
	ix.signatures[n] = s
	return s
}

// findMethod is a type's own or promoted method, or none.
func (ix *index) findMethod(t int, name string) int { return ix.findMethodAt(t, name, 0) }

func (ix *index) findMethodAt(i int, name string, depth int) int {
	t := ix.types[i]
	if m, ok := t.methods[name]; ok {
		return m
	}
	if depth <= 5 {
		for _, e := range t.embedIDs {
			if m := ix.findMethodAt(e, name, depth+1); m != none {
				return m
			}
		}
	}
	return none
}

// findSpec is the interface method a type has, itself or through an embedded
// interface: the interface it is declared in, and its declaration.
func (ix *index) findSpec(i int, name string, depth int) (int, *node) {
	t := ix.types[i]
	if m := spec(t, name); m != nil {
		return i, m
	}
	if depth <= 5 {
		for _, e := range t.embedIDs {
			if owner, m := ix.findSpec(e, name, depth+1); m != nil {
				return owner, m
			}
		}
	}
	return none, nil
}

// findField is the type of a struct's own or promoted field, and the file that
// type is written in.
func (ix *index) findField(i int, name string, depth int) (int, *node) {
	t := ix.types[i]
	for _, f := range t.fields {
		if f.name == name {
			return t.file, f.typ
		}
	}
	// an embedded type is a field named after itself
	for _, e := range t.embeds {
		if baseName(e) == name {
			return t.file, e
		}
	}
	if depth <= 5 {
		for _, e := range t.embedIDs {
			if file, n := ix.findField(e, name, depth+1); n != nil {
				return file, n
			}
		}
	}
	return none, nil
}

// baseName is the `User` in `*pkg.User[T]`.
func baseName(n *node) string {
	for n != nil {
		switch n.Kind {
		case "type_identifier", "identifier":
			return n.Text()
		case "qualified_type":
			return n.Field("name").Text()
		case "generic_type":
			n = n.Field("type")
		default:
			n = n.NamedChild(0)
		}
	}
	return ""
}
