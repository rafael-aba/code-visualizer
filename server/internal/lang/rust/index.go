package rust

import (
	"slices"
	"strconv"
	"strings"
	"unicode"

	"github.com/rafael-aba/code-visualizer/server/internal/syntax"
)

// The symbol table: crates, modules and items in the repo's Rust code, and how
// paths resolve between them.

type node = syntax.Node

type file struct {
	path, src string
	root      *node
	// macros holds parsed macro contents, by where the macro's tokens start.
	macros map[int][]*node
}

// none stands for "no type" or "no function".
const none = -1

type defKind uint8

const (
	// dExt: from outside the repo.
	dExt defKind = iota
	dFunc
	dType
	dModule
	dConst
	// dVariant: a variant of an enum.
	dVariant
	// dMember: something a type has that we cannot see: derived or inherited.
	dMember
	// dTable: Diesel table.
	dTable
	// dSea: what SeaORM derives next to a `Model`: `Entity`, `ActiveModel`, ...
	dSea
)

// def is what a name stands for.
type def struct {
	kind defKind
	// id of the function, type, module or constant
	id int
	// name of the variant, member or derived type; or an external path
	name  string
	table string
}

type modul struct {
	crate int
	path  []string
	items map[string]def
	uses  map[string][]string
	globs [][]string
	// sea is the SeaORM table described by this module's `Model`.
	sea string
}

type shape uint8

const (
	structShape shape = iota
	enumShape
	traitShape
	aliasShape
)

type fieldInfo struct {
	name string
	typ  *node
}

type variant struct {
	name  string
	types []*node
}

type typeInfo struct {
	id, name   string
	file, home int
	node       *node
	shape      shape
	params     []string
	fields     []fieldInfo
	variants   []variant
	// methods holds inherent and trait methods alike.
	methods map[string][]int
	attrs   []*node
	// traits holds the repo traits it implements; implementors, for a trait,
	// the types that implement it.
	traits, implementors []int
	// extTraits holds other traits it implements, and the functions that do.
	extTraits map[string][]int
	// target is `type Target = X` of its Deref impl, or the aliased type.
	target     *node
	targetFile int
}

type param struct{ pattern, typ *node }

type function struct {
	id, label, name string
	file, home      int
	// owner is the type it belongs to, or none.
	owner int
	// block is the impl or trait it is in, if any.
	block   *node
	node    *node
	params  []param
	hasSelf bool
	ret     *node
	attrs   []*node
	hasBody bool
	// captured holds, for a closure, the variables around it.
	captured map[string]*ty
}

type constInfo struct {
	file, home int
	typ, value *node
}

// extension is a method a repo trait adds to a type from outside.
type extension struct {
	fn int
	of string
}

type implBlock struct {
	file, home int
	node       *node
}

// crate is a package: its directory and name.
type crate struct{ dir, name string }

type index struct {
	files         []*file
	modules       []*modul
	fileModule    []int
	types         []*typeInfo
	funcs         []*function
	consts        []*constInfo
	extensions    map[string][]extension
	methodsByName map[string][]int
	tables        map[string]bool
	crates        map[string]int
	byPath        map[string]int
	ids           map[string]int
	impls         []implBlock
}

func oneOf(s string, of ...string) bool { return slices.Contains(of, s) }

func startsUpper(s string) bool {
	for _, c := range s {
		return unicode.IsUpper(c)
	}
	return false
}

// pathOf is `a::b::<T>::c` as a, b, c.
func pathOf(n *node) []string {
	if n == nil {
		return nil
	}
	switch n.Kind {
	case "scoped_identifier", "scoped_type_identifier":
		out := pathOf(n.Field("path"))
		if x := n.Field("name"); x != nil {
			out = append(out, x.Text())
		}
		return out
	case "generic_type":
		return pathOf(n.Field("type"))
	case "generic_function":
		return pathOf(n.Field("function"))
	case "bracketed_type":
		// `<T as Trait>::f`
		t := n.NamedChild(0)
		if x := t.Field("type"); x != nil {
			t = x
		}
		return pathOf(t)
	}
	return []string{n.Text()}
}

func last(path []string) string {
	if len(path) == 0 {
		return ""
	}
	return path[len(path)-1]
}

// item is a node and the attributes right above it.
type item struct {
	*node
	attrs []*node
}

func items(n *node) []item {
	var out []item
	var attrs []*node
	for _, c := range n.Named() {
		switch c.Kind {
		case "attribute_item":
			if a := c.NamedChild(0); a != nil {
				attrs = append(attrs, a)
			}
		case "line_comment", "block_comment":
		default:
			out = append(out, item{c, attrs})
			attrs = nil
		}
	}
	return out
}

// attrName is the `get` in `#[get("/x")]` and `#[rocket::get("/x")]`.
func attrName(a *node) string { return lastSeg(a.NamedChild(0).Text()) }

func attrArgs(a *node) string { return a.Field("arguments").Text() }

// attrValue is the `x` in `(table_name = x)` or `(table_name = "x")`.
func attrValue(args, key string) string {
	_, rest, ok := strings.Cut(args, key)
	if !ok {
		return ""
	}
	rest, ok = strings.CutPrefix(strings.TrimSpace(rest), "=")
	if !ok {
		return ""
	}
	v := strings.TrimLeft(strings.TrimSpace(rest), `"`)
	if i := strings.IndexFunc(v, func(c rune) bool {
		return !unicode.IsLetter(c) && !unicode.IsNumber(c) && !strings.ContainsRune("_:.", c)
	}); i >= 0 {
		v = v[:i]
	}
	return lastSeg(v)
}

// lastSeg is the `c` in `a::b::c`.
func lastSeg(path string) string {
	if i := strings.LastIndex(path, "::"); i >= 0 {
		return path[i+2:]
	}
	return path
}

func isTest(attrs []*node) bool {
	return slices.ContainsFunc(attrs, func(a *node) bool {
		name := attrName(a)
		return name == "test" || name == "bench" ||
			name == "cfg" && strings.HasPrefix(strings.ReplaceAll(attrArgs(a), " ", ""), "(test")
	})
}

// newIndex: crates come longest directory first.
func newIndex(files []*file, crates []crate) *index {
	ix := &index{
		files:         files,
		extensions:    map[string][]extension{},
		methodsByName: map[string][]int{},
		tables:        map[string]bool{},
		crates:        map[string]int{},
		byPath:        map[string]int{},
		ids:           map[string]int{},
	}
	for i, c := range crates {
		ix.crates[strings.ReplaceAll(c.name, "-", "_")] = ix.module(i, nil)
	}
	for _, f := range files {
		home := slices.IndexFunc(crates, func(c crate) bool {
			return c.dir == "" || strings.HasPrefix(f.path, c.dir+"/")
		})
		rel := f.path
		if home >= 0 {
			rel = strings.TrimLeft(rel[len(crates[home].dir):], "/")
		} else {
			home = len(crates)
		}
		rel = strings.TrimSuffix(strings.TrimPrefix(rel, "src/"), ".rs")
		path := strings.Split(rel, "/")
		if oneOf(last(path), "mod", "lib", "main") {
			path = path[:len(path)-1]
		}
		ix.fileModule = append(ix.fileModule, ix.module(home, path))
	}
	for i, f := range files {
		ix.scan(i, f.root, ix.fileModule[i], "")
	}
	ix.link()
	for i, f := range ix.funcs {
		if f.owner != none && f.hasSelf {
			ix.methodsByName[f.name] = append(ix.methodsByName[f.name], i)
		}
	}
	return ix
}

func pathKey(crate int, path []string) string {
	return strconv.Itoa(crate) + "::" + strings.Join(path, "::")
}

// module is the module at a path, made along with its parents if new.
func (ix *index) module(crate int, path []string) int {
	key := pathKey(crate, path)
	if id, ok := ix.byPath[key]; ok {
		return id
	}
	id := len(ix.modules)
	ix.modules = append(ix.modules, &modul{
		crate: crate, path: path, items: map[string]def{}, uses: map[string][]string{},
	})
	ix.byPath[key] = id
	if len(path) > 0 {
		ix.modules[ix.module(crate, path[:len(path)-1])].defineOnce(last(path), def{kind: dModule, id: id})
	}
	return id
}

func (m *modul) defineOnce(name string, d def) {
	if _, taken := m.items[name]; !taken {
		m.items[name] = d
	}
}

func (m *modul) use(name string, path []string) {
	if _, taken := m.uses[name]; !taken {
		m.uses[name] = path
	}
}

func (ix *index) unique(id string) string {
	ix.ids[id]++
	if n := ix.ids[id]; n > 1 {
		return id + "#" + strconv.Itoa(n)
	}
	return id
}

func (ix *index) scan(file int, n *node, home int, qual string) {
	m := ix.modules[home]
	for _, c := range items(n) {
		if isTest(c.attrs) {
			continue
		}
		name := c.Field("name").Text()
		switch c.Kind {
		case "use_declaration":
			m.addUse(c.Field("argument"), nil)
		case "mod_item":
			// `mod x;` just names a file that has its own turn
			if b := c.Field("body"); b != nil {
				inner := ix.module(m.crate, slices.Concat(m.path, []string{name}))
				ix.scan(file, b, inner, qual+name+"::")
			}
		case "function_item":
			m.items[name] = def{kind: dFunc, id: ix.addFunc(file, c, home, qual, none, nil)}
		case "struct_item", "enum_item", "trait_item", "type_item", "union_item":
			ix.addType(file, c, home, qual)
		case "const_item", "static_item":
			m.items[name] = def{kind: dConst, id: len(ix.consts)}
			ix.consts = append(ix.consts, &constInfo{file, home, c.Field("type"), c.Field("value")})
		case "impl_item":
			ix.impls = append(ix.impls, implBlock{file, home, c.node})
		case "macro_invocation":
			ix.itemMacro(c.node, m)
		case "expression_statement":
			if x := c.NamedChild(0); x.Is("macro_invocation") {
				ix.itemMacro(x, m)
			}
		}
	}
}

// itemMacro reads `diesel::table! { users (id) { ... } }`.
func (ix *index) itemMacro(n *node, m *modul) {
	if macroName(n) != "table" {
		return
	}
	// the last identifier before the key or the columns, past any `use`s
	table := ""
	for _, c := range tokensOf(n).Named() {
		if c.Kind == "identifier" {
			table = c.Text()
		} else if table != "" && c.Kind == "token_tree" && strings.ContainsAny(c.Text()[:1], "({") {
			break
		}
	}
	if table != "" {
		ix.tables[table] = true
		m.items[table] = def{kind: dTable, table: table}
	}
}

func (m *modul) addUse(n *node, prefix []string) {
	if n == nil {
		return
	}
	within := func(p *node) []string { return slices.Concat(prefix, pathOf(p)) }
	switch n.Kind {
	case "scoped_use_list":
		m.addUse(n.Field("list"), within(n.Field("path")))
	case "use_list":
		for _, c := range n.Named() {
			m.addUse(c, prefix)
		}
	case "use_as_clause":
		if p, a := n.Field("path"), n.Field("alias"); p != nil && a != nil {
			m.use(a.Text(), within(p))
		}
	case "use_wildcard":
		m.globs = append(m.globs, within(n.NamedChild(0)))
	default:
		full := within(n)
		// `use a::{self, b}`
		if last(full) == "self" {
			full = full[:len(full)-1]
		}
		if len(full) > 0 {
			m.use(last(full), full)
		}
	}
}

func (ix *index) addType(file int, n item, home int, qual string) {
	if n.Field("name") == nil {
		return
	}
	t := &typeInfo{
		name: n.Field("name").Text(), file: file, home: home, node: n.node, attrs: n.attrs,
		methods: map[string][]int{}, extTraits: map[string][]int{},
	}
	m := ix.modules[home]
	switch n.Kind {
	case "enum_item":
		t.shape = enumShape
	case "trait_item":
		t.shape = traitShape
	case "type_item":
		t.shape = aliasShape
		t.target, t.targetFile = n.Field("type"), file
	default:
		for _, a := range n.attrs {
			if table := attrValue(attrArgs(a), "table_name"); attrName(a) == "sea_orm" && table != "" {
				m.sea = table
				break
			}
		}
	}
	for _, p := range n.Field("type_parameters").Named() {
		if x := p.Field("name"); x != nil && p.Kind != "lifetime_parameter" {
			t.params = append(t.params, x.Text())
		}
	}
	body := n.Field("body")
	switch {
	case body.Is("field_declaration_list"):
		for _, d := range body.Named() {
			if x, typ := d.Field("name"), d.Field("type"); x != nil && typ != nil {
				t.fields = append(t.fields, fieldInfo{x.Text(), typ})
			}
		}
	case body.Is("ordered_field_declaration_list"):
		for i, typ := range body.Fields("type") {
			t.fields = append(t.fields, fieldInfo{strconv.Itoa(i), typ})
		}
	case body.Is("enum_variant_list"):
		for _, v := range body.Named() {
			x := v.Field("name")
			if v.Kind != "enum_variant" || x == nil {
				continue
			}
			types := v.Field("body").Fields("type")
			for _, d := range v.Field("body").Named() {
				if typ := d.Field("type"); typ != nil {
					types = append(types, typ)
				}
			}
			t.variants = append(t.variants, variant{x.Text(), types})
		}
	}
	t.id = ix.unique("class:" + ix.files[file].path + "::" + qual + t.name)
	id := len(ix.types)
	m.items[t.name] = def{kind: dType, id: id}
	ix.types = append(ix.types, t)
	if t.shape != traitShape {
		return
	}
	for _, c := range items(body) {
		if c.Is("function_item", "function_signature_item") {
			name := c.Field("name").Text()
			t.methods[name] = append(t.methods[name], ix.addFunc(file, c, home, qual, id, n.node))
		}
	}
}

func (ix *index) addFunc(file int, n item, home int, qual string, owner int, block *node) int {
	m := ix.modules[home]
	f := &function{
		name: n.Field("name").Text(), file: file, home: home, owner: owner, block: block, node: n.node,
		ret: n.Field("return_type"), attrs: n.attrs, hasBody: n.Field("body") != nil,
	}
	for i, p := range n.Field("parameters").Named() {
		pattern, typ := p.Field("pattern"), p.Field("type")
		isSelf := pattern != nil && pattern.Text() == "self"
		f.hasSelf = f.hasSelf || p.Kind == "self_parameter" || i == 0 && isSelf
		if p.Kind == "parameter" && pattern != nil && typ != nil && !isSelf {
			f.params = append(f.params, param{pattern, typ})
		}
	}
	// `articles::create`: modules tell Rust functions apart
	inner := f.name
	if owner != none {
		inner = ix.types[owner].name + "::" + f.name
		f.label = inner
	} else if len(m.path) > 0 {
		f.label = last(m.path) + "::" + f.name
	} else {
		f.label = f.name
	}
	if t := block.Field("trait"); t != nil {
		name, _, _ := strings.Cut(t.Text(), "<")
		inner = name + " for " + inner
	}
	f.id = ix.unique("fn:" + ix.files[file].path + "::" + qual + inner)
	id := len(ix.funcs)
	ix.funcs = append(ix.funcs, f)
	// items inside a function body: `use` and nested functions
	for _, c := range items(n.Field("body")) {
		switch c.Kind {
		case "use_declaration":
			m.addUse(c.Field("argument"), nil)
		case "function_item":
			k := ix.addFunc(file, c, home, qual+f.name+"::", none, nil)
			if x := c.Field("name"); x != nil {
				m.defineOnce(x.Text(), def{kind: dFunc, id: k})
			}
		}
	}
	return id
}

// link attaches impl blocks to their types, now that all of those are known.
func (ix *index) link() {
	for _, b := range ix.impls {
		base := b.node.Field("type")
		for base.Is("reference_type") && base.Field("type") != nil {
			base = base.Field("type")
		}
		if base == nil {
			continue
		}
		of, owner := pathOf(base), none
		if d := ix.resolve(b.home, of); d.kind == dType {
			owner = d.id
		}
		tr := pathOf(b.node.Field("trait"))
		trait := ix.resolve(b.home, tr)
		var made []int
		for _, c := range items(b.node.Field("body")) {
			name := c.Field("name").Text()
			switch {
			case c.Kind == "function_item" && !isTest(c.attrs):
				id := ix.addFunc(b.file, c, b.home, "", owner, b.node)
				made = append(made, id)
				if owner != none {
					t := ix.types[owner]
					t.methods[name] = append(t.methods[name], id)
				} else {
					ix.funcs[id].label = last(of) + "::" + name
					ix.extensions[name] = append(ix.extensions[name], extension{id, last(of)})
				}
			case c.Kind == "type_item" && name == "Target" && owner != none:
				t := ix.types[owner]
				t.target, t.targetFile = c.Field("type"), b.file
			}
		}
		if owner == none || len(tr) == 0 {
			continue
		}
		t := ix.types[owner]
		if trait.kind == dType && ix.types[trait.id].shape == traitShape {
			t.traits = append(t.traits, trait.id)
			x := ix.types[trait.id]
			x.implementors = append(x.implementors, owner)
		} else {
			t.extTraits[last(tr)] = append(t.extTraits[last(tr)], made...)
		}
	}
}

// ---- names

func external(path []string) def { return def{kind: dExt, name: strings.Join(path, "::")} }

// resolve finds what a path stands for, seen from a module.
func (ix *index) resolve(m int, path []string) def { return ix.resolveAt(m, path, 0) }

func (ix *index) resolveAt(m int, path []string, depth int) def {
	if len(path) == 0 || depth > 14 {
		return external(path)
	}
	var cur def
	switch path[0] {
	case "crate":
		cur = def{kind: dModule, id: m}
		if root, ok := ix.byPath[pathKey(ix.modules[m].crate, nil)]; ok {
			cur.id = root
		}
	case "self":
		cur = def{kind: dModule, id: m}
	case "super":
		cur = def{kind: dModule, id: ix.parent(m)}
	default:
		d, ok := ix.lookup(m, path[0], depth)
		if c, isCrate := ix.crates[path[0]]; !ok && isCrate {
			d, ok = def{kind: dModule, id: c}, true
		}
		if !ok {
			return external(path)
		}
		cur = d
	}
	for i, s := range path[1:] {
		switch cur.kind {
		case dModule:
			if s == "super" {
				cur.id = ix.parent(cur.id)
				continue
			}
			d, ok := ix.lookup(cur.id, s, depth)
			if !ok {
				return external(path)
			}
			cur = d
		case dType:
			if f := ix.method(cur.id, s); f != none {
				cur = def{kind: dFunc, id: f}
			} else if ix.types[cur.id].hasVariant(s) {
				cur = def{kind: dVariant, id: cur.id, name: s}
			} else {
				return def{kind: dMember, id: cur.id, name: s}
			}
		case dTable:
			// users::id, users::dsl::users
		case dExt:
			return def{kind: dExt, name: cur.name + "::" + strings.Join(path[i+1:], "::")}
		case dFunc, dConst:
			// a function and a crate of the same name: `rocket::build()`
			return external(path)
		default:
			return cur
		}
	}
	return cur
}

func (t *typeInfo) hasVariant(name string) bool {
	return slices.ContainsFunc(t.variants, func(v variant) bool { return v.name == name })
}

func (ix *index) parent(m int) int {
	x := ix.modules[m]
	if len(x.path) == 0 {
		return m
	}
	if p, ok := ix.byPath[pathKey(x.crate, x.path[:len(x.path)-1])]; ok {
		return p
	}
	return m
}

func (ix *index) lookup(m int, name string, depth int) (def, bool) {
	x := ix.modules[m]
	if d, ok := x.items[name]; ok {
		return d, true
	}
	// `use foo::foo` would look itself up forever
	if p, ok := x.uses[name]; ok && depth < 14 {
		d := ix.resolveUse(m, p, depth+1)
		// a derived SeaORM type, reached through its module
		if d.kind == dExt && len(p) > 1 {
			if h := ix.resolveUse(m, p[:len(p)-1], depth+1); h.kind == dModule {
				if s, ok := ix.sea(h.id, last(p)); ok {
					return s, true
				}
			}
		}
		return d, true
	}
	if s, ok := ix.sea(m, name); ok {
		return s, true
	}
	if depth >= 8 {
		return def{}, false
	}
	for _, g := range x.globs {
		switch d := ix.resolveUse(m, g, depth+1); {
		case d.kind == dModule && d.id != m:
			if d, ok := ix.lookup(d.id, name, depth+1); ok {
				return d, true
			}
		case d.kind == dTable && d.table == name:
			// use schema::users::dsl::*
			return d, true
		case d.kind == dType && ix.types[d.id].hasVariant(name):
			return def{kind: dVariant, id: d.id, name: name}, true
		}
	}
	return def{}, false
}

// resolveUse: a path in a `use` starts from a crate or the current module, but
// not from other imports of the same name.
func (ix *index) resolveUse(m int, p []string, depth int) def {
	first := ""
	if len(p) > 0 {
		first = p[0]
	}
	x := ix.modules[m]
	c, isCrate := ix.crates[first]
	if u, own := x.uses[first]; own && len(p) == 1 && slices.Equal(u, p) {
		if isCrate {
			return def{kind: dModule, id: c}
		}
		return external(p)
	}
	if _, taken := x.items[first]; isCrate && !taken {
		return ix.resolveAt(c, slices.Concat([]string{"crate"}, p[1:]), depth)
	}
	return ix.resolveAt(m, p, depth)
}

// functionNamedLike is a function that shares its name with the module it is
// re-exported from, or none: `mod home; pub use home::*;`
func (ix *index) functionNamedLike(m int) int {
	path := ix.modules[m].path
	if len(path) > 0 {
		if d, ok := ix.lookup(m, last(path), 0); ok && d.kind == dFunc {
			return d.id
		}
	}
	return none
}

func (ix *index) sea(m int, name string) (def, bool) {
	table := ix.modules[m].sea
	ok := table != "" && oneOf(name, "Entity", "ActiveModel", "Column", "PrimaryKey")
	return def{kind: dSea, table: table, name: name}, ok
}

// method is a type's own method, or the default one of a trait it implements,
// or none.
func (ix *index) method(id int, name string) int {
	t := ix.types[id]
	withBody := func(of []int) int {
		for _, f := range of {
			if ix.funcs[f].hasBody {
				return f
			}
		}
		return none
	}
	if v := t.methods[name]; len(v) > 0 {
		// an implementation over a bare declaration
		if f := withBody(v); f != none {
			return f
		}
		return v[0]
	}
	for _, x := range t.traits {
		if f := withBody(ix.types[x].methods[name]); f != none {
			return f
		}
	}
	return none
}
