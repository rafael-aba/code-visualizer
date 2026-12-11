package rust

import (
	"bytes"
	"slices"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/syntax"
)

// Code inside macros. The grammar sees `join!(a(), b())` as loose tokens, so
// its contents are parsed again as ordinary code.

// skipped macros have contents that are not expressions, or not worth reading.
var skipped = strings.Fields(`
	matches assert_matches info debug warn error trace event span info_span debug_span table
	joinable allow_tables_to_appear_in_same_query cfg cfg_if macro_rules lazy_static thread_local
	concat include_str env stringify select bitflags quote html println eprintln assert assert_eq
	assert_ne debug_assert todo unimplemented unreachable`)

func macroName(n *node) string { return lastSeg(n.Field("macro").Text()) }

// tokensOf is what is between a macro's parentheses, themselves included.
func tokensOf(n *node) *node { return n.Child("token_tree") }

// parseMacros parses the contents of every macro in a tree, by where its
// tokens start.
func parseMacros(p *syntax.Parser, src string, root *node) map[int][]*node {
	out := map[int][]*node{}
	if len(src) > 400_000 {
		return out
	}
	m := macroParser{p, src, out}
	m.visit(root, 0)
	return out
}

type macroParser struct {
	p   *syntax.Parser
	src string
	out map[int][]*node
}

func (m *macroParser) visit(n *node, depth int) {
	if n.Kind != "macro_invocation" {
		for _, c := range n.Named() {
			m.visit(c, depth)
		}
		return
	}
	name, tt := macroName(n), tokensOf(n)
	if tt == nil || depth >= 4 || slices.Contains(skipped, name) {
		return
	}
	for _, root := range m.contents(tt, name == "json") {
		m.visit(root, depth+1)
		m.out[tt.Start()] = append(m.out[tt.Start()], root)
	}
}

func (m *macroParser) contents(tt *node, json bool) []*node {
	if root := m.attempt(tt, json); root != nil {
		return []*node{root}
	}
	// `db_run! { conn: mysql { ... } postgres { ... } }`: blocks with labels
	var out []*node
	for _, c := range tt.Named() {
		if c.Kind == "token_tree" && m.src[c.Start()] == '{' {
			if root := m.attempt(c, false); root != nil {
				out = append(out, root)
			}
		}
	}
	return out
}

func (m *macroParser) attempt(tt *node, json bool) *node {
	code := []byte(m.src[tt.Start():tt.End()])
	if len(code) < 2 {
		return nil
	}
	head, tail := "fn m(){x", "}"
	switch code[0] {
	case '{':
		head, tail = "fn m()", ""
	case '[':
		code[0], code[len(code)-1] = '(', ')'
	}
	if json {
		jsonToTuples(code[1 : len(code)-1])
	}
	return m.p.ParseWithin(tt, head+string(code)+tail, tt.Start()-len(head))
}

// jsonToTuples turns `{ "a": f(x) }` into `( "a", f(x) )`.
func jsonToTuples(b []byte) {
	inStr, afterStr := false, false
	for i := 0; i < len(b); i++ {
		switch c := b[i]; {
		case c == '\\' && inStr:
			i++
		case c == '"':
			inStr = !inStr
			afterStr = !inStr
		case inStr:
		case c == '{':
			b[i] = '('
		case c == '}':
			b[i] = ')'
		case c == ':' && afterStr && !bytes.HasPrefix(b[i+1:], []byte(":")):
			b[i] = ','
			afterStr = false
		case bytes.IndexByte([]byte(" \t\n\f\r"), c) >= 0:
		default:
			afterStr = false
		}
	}
}

// macroBody is the block a macro's contents were parsed as.
func macroBody(root *node) *node { return root.NamedChild(0).Field("body") }

// macroArgs lists the expressions between a macro's parentheses.
func macroArgs(root *node) []*node {
	call := macroBody(root).NamedChild(0)
	if call.Is("expression_statement") {
		call = call.NamedChild(0)
	}
	if !call.Is("call_expression") {
		return nil
	}
	return args(call)
}
