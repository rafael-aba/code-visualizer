// Package syntax parses source code into plain Go trees.
//
// Tree-sitter's own nodes live in C, and every question asked of one is a call
// into C. The analyzers ask millions, so each tree is copied out once instead.
package syntax

import (
	"runtime"
	"slices"
	"sort"
	"strings"
	"sync"
	"unicode/utf8"
	"unsafe"

	ts "github.com/tree-sitter/go-tree-sitter"
)

// Node is a piece of source code. All methods are safe on nil, which stands
// for "there is no such node".
type Node struct {
	Kind   string
	Parent *Node
	// Children holds every child, punctuation included.
	Children   []*Node
	file       *file
	field      string
	start, end uint32
	IsNamed    bool
}

type file struct {
	src string
	// lines holds the offset of every line break.
	lines []uint32
}

func (f *file) line(at uint32) int {
	return sort.Search(len(f.lines), func(i int) bool { return f.lines[i] >= at }) + 1
}

// Is reports whether the node is of one of these kinds.
func (n *Node) Is(kinds ...string) bool {
	return n != nil && slices.Contains(kinds, n.Kind)
}

// Field returns the first child with a field name.
func (n *Node) Field(name string) *Node {
	if n == nil {
		return nil
	}
	for _, c := range n.Children {
		if c.field == name {
			return c
		}
	}
	return nil
}

// Child returns the first child of a kind.
func (n *Node) Child(kind string) *Node {
	for _, c := range n.Named() {
		if c.Kind == kind {
			return c
		}
	}
	return nil
}

// FindFunc returns the first node that passes a test, the node itself
// included.
func (n *Node) FindFunc(pass func(*Node) bool) *Node {
	if n == nil || pass(n) {
		return n
	}
	for _, c := range n.Named() {
		if x := c.FindFunc(pass); x != nil {
			return x
		}
	}
	return nil
}

// Fields returns every named child with a field name.
func (n *Node) Fields(name string) []*Node {
	if n == nil {
		return nil
	}
	var out []*Node
	for _, c := range n.Children {
		if c.field == name && c.IsNamed {
			out = append(out, c)
		}
	}
	return out
}

// Find returns the first node of a kind, the node itself included.
func (n *Node) Find(kind string) *Node {
	return n.FindFunc(func(x *Node) bool { return x.Kind == kind })
}

// FieldName is what the node is to its parent.
func (n *Node) FieldName() string {
	if n == nil {
		return ""
	}
	return n.field
}

// Named returns the named children, without comments.
func (n *Node) Named() []*Node {
	if n == nil {
		return nil
	}
	var out []*Node
	for _, c := range n.Children {
		if c.IsNamed && c.Kind != "comment" {
			out = append(out, c)
		}
	}
	return out
}

// NamedChild returns the i-th named child, counting comments.
func (n *Node) NamedChild(i int) *Node {
	if n == nil {
		return nil
	}
	for _, c := range n.Children {
		if c.IsNamed {
			if i == 0 {
				return c
			}
			i--
		}
	}
	return nil
}

func (n *Node) Text() string {
	if n == nil {
		return ""
	}
	// Code parsed out of its place can end past the end of the file.
	if src := n.file.src; int(n.end) <= len(src) {
		return src[n.start:n.end]
	}
	return ""
}

func (n *Node) Start() int { return int(n.start) }
func (n *Node) End() int   { return int(n.end) }

// Line is the line the node starts on, counting from 1.
func (n *Node) Line() int { return n.file.line(n.start) }

// EndLine is the line the node ends on, counting from 1.
func (n *Node) EndLine() int { return n.file.line(n.end) }

// Snippet is the source on one line, cut to a readable length.
func (n *Node) Snippet() string { return OneLine(n.Text()) }

// OneLine puts source on one line, cut to a readable length.
func OneLine(src string) string {
	t := strings.Join(strings.Fields(src), " ")
	if utf8.RuneCountInString(t) > 180 {
		return string([]rune(t)[:179]) + "…"
	}
	return t
}

// Language is a grammar.
type Language struct {
	lang   *ts.Language
	kinds  []string
	fields []string
}

func NewLanguage(grammar unsafe.Pointer) *Language {
	l := &Language{lang: ts.NewLanguage(grammar)}
	for i := range l.lang.NodeKindCount() {
		l.kinds = append(l.kinds, l.lang.NodeKindForId(uint16(i)))
	}
	for i := range l.lang.FieldCount() + 1 {
		l.fields = append(l.fields, l.lang.FieldNameForId(uint16(i)))
	}
	return l
}

// Parser turns source code into trees. Not safe for concurrent use.
type Parser struct {
	l *Language
	p *ts.Parser
}

// Parse returns the root of each source text's tree.
func (l *Language) Parse(srcs []string) []*Node {
	out := make([]*Node, len(srcs))
	l.Each(len(srcs), func(p *Parser, i int) { out[i] = p.Parse(srcs[i]) })
	return out
}

// Each calls a function with 0 to n-1, several at a time.
func (l *Language) Each(n int, do func(p *Parser, i int)) {
	next := make(chan int)
	var wg sync.WaitGroup
	for range min(runtime.GOMAXPROCS(0), n) {
		wg.Go(func() {
			p := &Parser{l, ts.NewParser()}
			defer p.p.Close()
			if err := p.p.SetLanguage(l.lang); err != nil {
				panic(err)
			}
			for i := range next {
				do(p, i)
			}
		})
	}
	for i := range n {
		next <- i
	}
	close(next)
	wg.Wait()
}

// Parse returns the root of a source text's tree.
func (p *Parser) Parse(src string) *Node {
	f := &file{src: src}
	for i := range len(src) {
		if src[i] == '\n' {
			f.lines = append(f.lines, uint32(i))
		}
	}
	root, _ := p.parse(src, f, 0)
	return root
}

// ParseWithin parses code that stands for a piece of the file that host is in.
// Its nodes take their text and lines from there, as if the code started at an
// offset of the file. It returns nil if the code has syntax errors.
func (p *Parser) ParseWithin(host *Node, code string, offset int) *Node {
	if root, ok := p.parse(code, host.file, offset); ok {
		return root
	}
	return nil
}

func (p *Parser) parse(src string, f *file, offset int) (root *Node, ok bool) {
	tree := p.p.Parse([]byte(src), nil)
	defer tree.Close()
	cur := tree.RootNode().Walk()
	defer cur.Close()
	c := copier{l: p.l, f: f, cur: cur, offset: offset}
	return c.copy(nil), !tree.RootNode().HasError()
}

type copier struct {
	l      *Language
	f      *file
	cur    *ts.TreeCursor
	offset int
	arena  []Node
	stack  []*Node
}

func (c *copier) copy(parent *Node) *Node {
	if len(c.arena) == 0 {
		c.arena = make([]Node, 256)
	}
	n := &c.arena[0]
	c.arena = c.arena[1:]

	t := c.cur.Node()
	n.Kind = "ERROR"
	if id := int(t.KindId()); id < len(c.l.kinds) {
		n.Kind = c.l.kinds[id]
	}
	n.IsNamed = t.IsNamed()
	n.Parent, n.file = parent, c.f
	n.start = uint32(max(int(t.StartByte())+c.offset, 0))
	n.end = uint32(max(int(t.EndByte())+c.offset, 0))
	if parent != nil {
		n.field = c.l.fields[c.cur.FieldId()]
	}
	if c.cur.GotoFirstChild() {
		base := len(c.stack)
		for {
			c.stack = append(c.stack, c.copy(n))
			if !c.cur.GotoNextSibling() {
				break
			}
		}
		c.cur.GotoParent()
		n.Children = slices.Clone(c.stack[base:])
		c.stack = c.stack[:base]
	}
	return n
}
