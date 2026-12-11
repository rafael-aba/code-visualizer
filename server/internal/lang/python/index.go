package python

import (
	"maps"
	"slices"
	"strconv"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/syntax"
)

// The symbol table: every module, function and class in the repo's Python
// code, and how names resolve between them.

type node = syntax.Node

type file struct {
	path string
	src  string
	root *node
	// parts is the path split into package parts, `__init__` dropped.
	parts  []string
	isInit bool
}

// importPath is the module an import names; level counts the leading dots.
type importPath struct {
	level int
	parts []string
}

type symKind uint8

const (
	symFunc symKind = iota
	symClass
	// `import a.b` binds `a`; `import a.b as c` binds the whole path.
	symImportModule
	symImportName
	symVar
)

// sym is what a name in a module stands for.
type sym struct {
	kind symKind
	// id of the function or class
	id int
	// for imports
	path    importPath
	aliased bool
	name    string
	// for variables
	ann, value *node
}

// none stands for "no function" or "no class".
const none = -1

type param struct {
	name       string
	ann, deflt *node
}

type function struct {
	id, name string
	file     int
	// class it is a method of, and function it is nested in, if any
	class, parent int
	node          *node
	// decorators holds the expressions, `@` stripped.
	decorators []*node
	params     []param
	nested     map[string]int
	isProperty, isStatic,
	isAbstract, isGenerator bool
}

type attr struct {
	name       string
	ann, value *node
	// fn is the function the assignment lives in (`self.x = ...`), or none for
	// the class body.
	fn int
}

type keyword struct {
	name  string
	value *node
}

type class struct {
	id, name         string
	file             int
	node             *node
	bases            []*node
	keywords         []keyword
	decorators       []*node
	methods          map[string]int
	attrs, selfAttrs []attr
	// Filled in once every file is indexed.
	baseIDs    []int
	extBases   []string
	subclasses []int
	kind       ir.ClassKind
	table      string
}

type index struct {
	files []*file
	syms  []map[string]*sym
	// symNames holds the names in syms in the order they appear.
	symNames      [][]string
	stars         [][]importPath
	funcs         []*function
	classes       []*class
	methodsByName map[string][]int
	byPath        map[string]int
	byLast        map[string][]int
	packages      map[string]bool
	ids           map[string]int
	resolved      map[string]module
}

type moduleKind uint8

const (
	// external: outside the repo
	external moduleKind = iota
	inFile
	// inPackage: a directory without `__init__.py`
	inPackage
)

// module is what an import leads to.
type module struct {
	kind moduleKind
	file int
	// path is the full dotted path, unless it is a file.
	path string
}

type scope struct{ file, class, fn int }

func newIndex(files []*file) *index {
	ix := &index{
		files:         files,
		syms:          make([]map[string]*sym, len(files)),
		symNames:      make([][]string, len(files)),
		stars:         make([][]importPath, len(files)),
		methodsByName: map[string][]int{},
		byPath:        map[string]int{},
		byLast:        map[string][]int{},
		packages:      map[string]bool{},
		ids:           map[string]int{},
		resolved:      map[string]module{},
	}
	for i, f := range files {
		ix.syms[i] = map[string]*sym{}
		ix.byPath[strings.Join(f.parts, ".")] = i
		if n := len(f.parts); n > 0 {
			ix.byLast[f.parts[n-1]] = append(ix.byLast[f.parts[n-1]], i)
		}
		for n := 1; n < len(f.parts); n++ {
			ix.packages[strings.Join(f.parts[:n], ".")] = true
		}
	}
	for i, f := range files {
		ix.block(f.root, scope{i, none, none}, "")
	}
	for i, f := range ix.funcs {
		if f.class != none {
			ix.methodsByName[f.name] = append(ix.methodsByName[f.name], i)
		}
	}
	return ix
}

func (ix *index) define(file int, name string, s *sym) {
	if ix.syms[file][name] == nil {
		ix.symNames[file] = append(ix.symNames[file], name)
	}
	ix.syms[file][name] = s
}

// defineOnce leaves a name that is already taken alone.
func (ix *index) defineOnce(file int, name string, s *sym) {
	if ix.syms[file][name] == nil {
		ix.define(file, name, s)
	}
}

func (ix *index) unique(id string) string {
	ix.ids[id]++
	if n := ix.ids[id]; n > 1 {
		return id + "#" + strconv.Itoa(n)
	}
	return id
}

func (ix *index) block(b *node, s scope, qual string) {
	for _, n := range b.Named() {
		ix.statement(n, s, qual, nil)
	}
}

func (ix *index) statement(n *node, s scope, qual string, decorators []*node) {
	switch n.Kind {
	case "decorated_definition":
		var decs []*node
		for _, c := range n.Named() {
			if d := c.NamedChild(0); c.Kind == "decorator" && d != nil {
				decs = append(decs, d)
			}
		}
		if d := n.Field("definition"); d != nil {
			ix.statement(d, s, qual, decs)
		}
	case "function_definition":
		ix.function(n, s, qual, decorators)
	case "class_definition":
		ix.class(n, s, qual, decorators)
	case "import_statement":
		ix.importModules(n, s.file)
	case "import_from_statement":
		ix.importNames(n, s.file)
	case "type_alias_statement":
		if c := n.Named(); len(c) > 1 {
			ix.define(s.file, c[0].Text(), &sym{kind: symVar, value: c[1]})
		}
	case "expression_statement":
		for _, c := range n.Named() {
			if c.Kind == "assignment" {
				ix.assignment(c, s)
			}
		}
	default:
		// if / try / with / for / while / match: same scope, keep looking
		ix.block(n, s, qual)
	}
}

// dull: a value that says nothing about a variable.
func dull(value *node) bool { return value == nil || value.Kind == "none" }

func (ix *index) assignment(n *node, s scope) {
	ann, value, left := n.Field("type"), n.Field("right"), n.Field("left")
	if left == nil {
		return
	}
	// a = b = c
	if value.Is("assignment") {
		ix.assignment(value, s)
	}
	switch {
	case left.Kind == "identifier" && s.fn == none && s.class == none:
		name := left.Text()
		if old := ix.syms[s.file][name]; old != nil {
			switch old.kind {
			case symFunc, symClass:
				return
			case symVar:
				if !dull(old.value) && dull(value) {
					return
				}
			default:
				if dull(value) {
					return
				}
			}
		}
		ix.define(s.file, name, &sym{kind: symVar, ann: ann, value: value})
	case left.Kind == "identifier" && s.fn == none:
		c := ix.classes[s.class]
		c.attrs = append(c.attrs, attr{left.Text(), ann, value, none})
	case left.Kind == "attribute" && s.fn != none && s.class != none:
		params := ix.funcs[s.fn].params
		obj, name := left.Field("object"), left.Field("attribute")
		if obj == nil || name == nil || len(params) == 0 || params[0].name != obj.Text() {
			return
		}
		c, a := ix.classes[s.class], attr{name.Text(), ann, value, s.fn}
		i := slices.IndexFunc(c.selfAttrs, func(x attr) bool { return x.name == a.name })
		if i < 0 {
			c.selfAttrs = append(c.selfAttrs, a)
		} else if old := c.selfAttrs[i]; old.ann == nil && dull(old.value) && !(ann == nil && dull(value)) {
			c.selfAttrs[i] = a
		}
	}
}

func qualified(qual, name string) string {
	if qual == "" {
		return name
	}
	return qual + "." + name
}

func (ix *index) function(n *node, s scope, qual string, decorators []*node) {
	f := ix.files[s.file]
	if n.Field("name") == nil {
		return
	}
	name := n.Field("name").Text()
	q := qualified(qual, name)
	decorated := func(with string) bool {
		return slices.ContainsFunc(decorators, func(d *node) bool {
			t := d.Text()
			return t == with || strings.HasSuffix(t, "."+with) || strings.HasPrefix(t, with+"(")
		})
	}
	body := n.Field("body")
	fn := &function{
		id:          ix.unique("fn:" + f.path + "::" + q),
		name:        name,
		file:        s.file,
		class:       none,
		parent:      s.fn,
		node:        n,
		decorators:  decorators,
		params:      params(n),
		nested:      map[string]int{},
		isProperty:  decorated("property") || decorated("cached_property") || decorated("computed_field"),
		isStatic:    decorated("staticmethod"),
		isAbstract:  decorated("abstractmethod") || isStub(body),
		isGenerator: body != nil && yields(body),
	}
	// class means "is a method", so a function nested in a method has none.
	if s.fn == none {
		fn.class = s.class
	}
	id := len(ix.funcs)
	ix.funcs = append(ix.funcs, fn)
	switch {
	case s.fn != none:
		ix.funcs[s.fn].nested[name] = id
	case s.class != none:
		// keep the getter when a setter redefines the name
		if _, taken := ix.classes[s.class].methods[name]; !taken {
			ix.classes[s.class].methods[name] = id
		}
	default:
		ix.define(s.file, name, &sym{kind: symFunc, id: id})
	}
	ix.block(body, scope{s.file, s.class, id}, q)
}

func (ix *index) class(n *node, s scope, qual string, decorators []*node) {
	if n.Field("name") == nil {
		return
	}
	name := n.Field("name").Text()
	q := qualified(qual, name)
	c := &class{
		id:         ix.unique("class:" + ix.files[s.file].path + "::" + q),
		name:       name,
		file:       s.file,
		node:       n,
		decorators: decorators,
		methods:    map[string]int{},
		kind:       ir.PlainClass,
	}
	for _, b := range n.Field("superclasses").Named() {
		if b.Kind != "keyword_argument" {
			c.bases = append(c.bases, b)
		} else if k, v := b.Field("name"), b.Field("value"); k != nil && v != nil {
			c.keywords = append(c.keywords, keyword{k.Text(), v})
		}
	}
	id := len(ix.classes)
	ix.classes = append(ix.classes, c)
	if s.fn == none && s.class == none {
		ix.define(s.file, name, &sym{kind: symClass, id: id})
	}
	ix.block(n.Field("body"), scope{s.file, id, none}, q)
}

// Imports inside functions are registered on the module too: names rarely
// clash, and it keeps lookups simple.
func (ix *index) importModules(n *node, file int) {
	for _, c := range n.Named() {
		dotted, alias := c, (*node)(nil)
		if c.Kind == "aliased_import" {
			dotted, alias = c.Field("name"), c.Field("alias")
		}
		if dotted == nil {
			continue
		}
		parts := strings.Split(dotted.Text(), ".")
		bind := parts[0]
		if alias != nil {
			bind = alias.Text()
		}
		ix.defineOnce(file, bind, &sym{kind: symImportModule, path: importPath{0, parts}, aliased: alias != nil})
	}
}

func (ix *index) importNames(n *node, file int) {
	m := n.Field("module_name")
	if m == nil {
		return
	}
	text := m.Text()
	rest := strings.TrimLeft(text, ".")
	path := importPath{level: len(text) - len(rest)}
	if rest = strings.TrimSpace(rest); rest != "" {
		for p := range strings.SplitSeq(rest, ".") {
			path.parts = append(path.parts, strings.TrimSpace(p))
		}
	}
	for _, c := range n.Named() {
		if c == m {
			continue
		}
		name, alias := c, c
		switch c.Kind {
		case "wildcard_import":
			ix.stars[file] = append(ix.stars[file], path)
			continue
		case "aliased_import":
			name, alias = c.Field("name"), c.Field("alias")
		}
		ix.defineOnce(file, alias.Text(), &sym{kind: symImportName, path: path, name: name.Text()})
	}
}

// resolve finds where an import written in a file points.
func (ix *index) resolve(from int, p importPath) module {
	key := strconv.Itoa(from) + strings.Repeat(".", p.level+1) + strings.Join(p.parts, ".")
	m, ok := ix.resolved[key]
	if !ok {
		m = ix.find(from, p)
		ix.resolved[key] = m
	}
	return m
}

func (ix *index) find(from int, p importPath) module {
	me := ix.files[from]
	if p.level > 0 {
		drop := p.level
		if me.isInit {
			drop--
		}
		keep := max(len(me.parts)-drop, 0)
		return ix.exact(strings.Join(slices.Concat(me.parts[:keep], p.parts), "."))
	}
	if len(p.parts) == 0 {
		return module{}
	}
	dir := me.parts
	if !me.isInit && len(dir) > 0 {
		dir = dir[:len(dir)-1]
	}
	// Scores a candidate by how close the import root sits to the importer.
	score := func(full []string) (int, bool) {
		n := len(full) - len(p.parts)
		if n < 0 || !slices.Equal(full[n:], p.parts) {
			return 0, false
		}
		root, common := full[:n], 0
		for common < min(len(root), len(dir)) && root[common] == dir[common] {
			common++
		}
		if common == len(root) {
			return 1000 + common, true
		}
		// `src/` and `lib/` are import roots; a long enough match speaks for itself.
		last := root[len(root)-1]
		return common, last == "src" || last == "lib" || len(p.parts) >= 2
	}
	best, bestScore := none, -1
	for _, i := range ix.byLast[p.parts[len(p.parts)-1]] {
		if s, ok := score(ix.files[i].parts); ok && s >= bestScore {
			best, bestScore = i, s
		}
	}
	if best != none {
		return module{kind: inFile, file: best}
	}
	// Namespace package: some file lives below that directory.
	full := ""
	for _, f := range ix.files {
		for n := len(p.parts); n < len(f.parts); n++ {
			if s, ok := score(f.parts[:n]); ok && s > bestScore {
				full, bestScore = strings.Join(f.parts[:n], "."), s
			}
		}
	}
	if full != "" {
		return module{kind: inPackage, path: full}
	}
	return module{path: strings.Join(p.parts, ".")}
}

func (ix *index) exact(full string) module {
	if i, ok := ix.byPath[full]; ok {
		return module{kind: inFile, file: i}
	}
	return module{kind: inPackage, path: full}
}

func (ix *index) submodule(full string) (module, bool) {
	m := ix.exact(full)
	return m, m.kind == inFile || ix.packages[full]
}

// mro lists a class and its ancestors in lookup order.
func (ix *index) mro(c int) []int {
	out := []int{c}
	for i := 0; i < len(out); i++ {
		for _, b := range ix.classes[out[i]].baseIDs {
			if !slices.Contains(out, b) {
				out = append(out, b)
			}
		}
	}
	return out
}

func (ix *index) descendants(c int) []int {
	seen := map[int]bool{}
	todo := slices.Clone(ix.classes[c].subclasses)
	for len(todo) > 0 {
		x := todo[len(todo)-1]
		todo = todo[:len(todo)-1]
		if x != c && !seen[x] {
			seen[x] = true
			todo = append(todo, ix.classes[x].subclasses...)
		}
	}
	return slices.Sorted(maps.Keys(seen))
}

func (ix *index) findMethod(c int, name string) (int, bool) {
	for _, k := range ix.mro(c) {
		if m, ok := ix.classes[k].methods[name]; ok {
			return m, true
		}
	}
	return none, false
}

// hasExtBase reports whether a class inherits from something outside the repo.
func (ix *index) hasExtBase(c int, pred func(string) bool) bool {
	for _, k := range ix.mro(c) {
		if slices.ContainsFunc(ix.classes[k].extBases, pred) {
			return true
		}
	}
	return false
}

func isStub(body *node) bool {
	var rest []*node
	for _, n := range body.Named() {
		docstring := n.Kind == "expression_statement" && n.NamedChild(0).Is("string")
		if !docstring {
			rest = append(rest, n)
		}
	}
	if len(rest) != 1 {
		return false
	}
	switch n := rest[0]; n.Kind {
	case "pass_statement":
		return true
	case "expression_statement":
		return n.NamedChild(0).Is("ellipsis")
	case "raise_statement":
		return strings.Contains(n.Text(), "NotImplementedError")
	}
	return false
}

func yields(n *node) bool {
	if n.Kind == "yield" {
		return true
	}
	if n.Is("function_definition", "class_definition", "lambda") {
		return false
	}
	return slices.ContainsFunc(n.Named(), yields)
}

func params(n *node) []param {
	var out []param
	for _, p := range n.Field("parameters").Named() {
		name := p
		switch p.Kind {
		case "identifier", "list_splat_pattern", "dictionary_splat_pattern":
		case "default_parameter", "typed_default_parameter":
			name = p.Field("name")
		case "typed_parameter":
			name = p.NamedChild(0)
		default:
			continue
		}
		if t := name.Text(); t != "" {
			out = append(out, param{name: t, ann: p.Field("type"), deflt: p.Field("value")})
		}
	}
	return out
}
