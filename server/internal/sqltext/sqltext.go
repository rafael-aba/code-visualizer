// Package sqltext pulls table names out of SQL text. Deliberately a tolerant
// tokenizer rather than a real parser: the strings come out of application code
// and are full of placeholders, interpolation and dialect quirks.
package sqltext

import (
	"slices"
	"strings"
	"unicode"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
)

type kind uint8

const (
	none kind = iota
	word
	// quoted identifier: never a keyword
	quoted
	sym
)

type tok struct {
	kind kind
	text string
}

func isWord(c rune) bool {
	return unicode.IsLetter(c) || unicode.IsNumber(c) || strings.ContainsRune("_$#@", c)
}

func tokenize(sql string) []tok {
	c := []rune(sql)
	at := func(i int) rune {
		if i < len(c) {
			return c[i]
		}
		return 0
	}
	var out []tok
	for i := 0; i < len(c); {
		switch ch := c[i]; {
		case ch == '-' && at(i+1) == '-':
			for i < len(c) && c[i] != '\n' {
				i++
			}
		case ch == '/' && at(i+1) == '*':
			i += 2
			for i+1 < len(c) && !(c[i] == '*' && c[i+1] == '/') {
				i++
			}
			i += 2
		case ch == '\'':
			i++
			for i < len(c) && c[i] != '\'' {
				i++
			}
			i++
			out = append(out, tok{sym, "'"})
		case ch == '"' || ch == '`' || ch == '[':
			end := ch
			if ch == '[' {
				end = ']'
			}
			i++
			start := i
			for i < len(c) && c[i] != end {
				i++
			}
			out = append(out, tok{quoted, string(c[start:i])})
			i++
		case ch == '{':
			// An interpolated value; may stand where an identifier would.
			start, depth := i, 0
			for i < len(c) {
				switch c[i] {
				case '{':
					depth++
				case '}':
					depth--
				}
				i++
				if depth == 0 {
					break
				}
			}
			out = append(out, tok{quoted, string(c[start:i])})
		case isWord(ch):
			start := i
			for i < len(c) && isWord(c[i]) {
				i++
			}
			out = append(out, tok{word, string(c[start:i])})
		case unicode.IsSpace(ch):
			i++
		default:
			out = append(out, tok{sym, string(ch)})
			i++
		}
	}
	return out
}

type tokens []tok

func (t tokens) at(i int) tok {
	if i < 0 || i >= len(t) {
		return tok{}
	}
	return t[i]
}

func (t tokens) sym(i int, s string) bool { return t.at(i) == tok{sym, s} }

// kw is the word at i in capitals, or "" when it is not a word.
func (t tokens) kw(i int) string {
	if x := t.at(i); x.kind == word {
		return strings.ToUpper(x.text)
	}
	return ""
}

func (t tokens) has(k string) bool {
	return slices.ContainsFunc(t, func(x tok) bool {
		return x.kind == word && strings.EqualFold(x.text, k)
	})
}

// LooksLike reports whether a string is an SQL statement.
func LooksLike(s string) bool {
	t := tokens(tokenize(s))
	first := t.kw(0)
	if t.sym(0, "(") {
		first = t.kw(1)
	}
	switch first {
	case "SELECT", "TRUNCATE":
		return len(t) > 1
	case "WITH":
		return t.has("AS") && (t.has("SELECT") || t.has("INSERT") || t.has("UPDATE") || t.has("DELETE"))
	case "INSERT", "REPLACE", "MERGE":
		return t.has("INTO")
	case "UPDATE":
		return t.has("SET")
	case "DELETE":
		return t.has("FROM")
	}
	return false
}

var stop = strings.Fields(`
	SELECT WHERE SET VALUES ON USING LATERAL ONLY UNNEST DUAL AS JOIN LEFT RIGHT
	INNER OUTER CROSS FULL NATURAL GROUP ORDER LIMIT RETURNING HAVING UNION EXCEPT
	INTERSECT DISTINCT SKIP NOWAIT OF FOR WINDOW OFFSET FETCH DEFAULT CASCADE CURRENT`)

// name reads a possibly schema-qualified name at i. It returns it and the next
// index.
func (t tokens) name(i int) (string, int, bool) {
	var parts []string
	for {
		x := t.at(i)
		switch x.kind {
		case quoted:
		case word:
			if len(parts) == 0 && slices.Contains(stop, strings.ToUpper(x.text)) {
				return "", 0, false
			}
		default:
			return "", 0, false
		}
		parts = append(parts, x.text)
		i++
		if !t.sym(i, ".") {
			return strings.Join(parts, "."), i, true
		}
		i++
	}
}

// alias reads a table's alias at i, and the index after it.
func (t tokens) alias(i int) (string, int, bool) {
	x := t.at(i)
	switch {
	case x.kind == word && !slices.Contains(stop, strings.ToUpper(x.text)):
	case x.kind == quoted && !strings.HasPrefix(x.text, "{"):
	default:
		return "", 0, false
	}
	return x.text, i + 1, true
}

// ctes are the names a WITH clause introduces: `name AS (` or
// `name (cols) AS (`. They are not tables.
func (t tokens) ctes() map[string]bool {
	out := map[string]bool{}
	if !t.has("WITH") {
		return out
	}
	for i := 1; i < len(t); i++ {
		if t.kw(i) != "AS" {
			continue
		}
		opens := t.sym(i+1, "(") || strings.HasSuffix(t.kw(i+1), "MATERIALIZED") ||
			(t.kw(i+1) == "NOT" && t.kw(i+2) == "MATERIALIZED")
		if !opens {
			continue
		}
		j := i - 1
		if t.sym(j, ")") {
			for j > 0 && !t.sym(j, "(") {
				j--
			}
			j = max(j-1, 0)
		}
		if x := t[j]; x.kind != sym {
			out[strings.ToLower(x.text)] = true
		}
	}
	return out
}

// Use is a table and what is done to it.
type Use struct {
	Table string
	Op    ir.Op
}

func local(name string) bool {
	return strings.HasPrefix(name, "#") || strings.HasPrefix(name, "@")
}

func oneOf(s string, of ...string) bool { return slices.Contains(of, s) }

// Tables lists the tables a statement touches.
func Tables(sql string) []Use {
	t := tokens(tokenize(sql))
	ctes := t.ctes()

	var out []Use
	add := func(name string, op ir.Op) {
		lower := strings.ToLower(name)
		// temporary tables and table variables live only inside the statement
		if local(lower) || strings.HasPrefix(lower, "information_schema.") ||
			strings.HasPrefix(lower, "pg_catalog.") || strings.HasPrefix(lower, "sys.") ||
			oneOf(lower, "sqlite_master", "sqlite_schema") || ctes[lower] ||
			strings.Trim(name, "0123456789") == "" {
			return
		}
		if u := (Use{name, op}); !slices.Contains(out, u) {
			out = append(out, u)
		}
	}
	// T-SQL writes through an alias: UPDATE u SET ... FROM Users u
	type alias struct{ name, table string }
	var aliases []alias

	// Whether each open parenthesis belongs to a function such as EXTRACT( or
	// TRIM(, where FROM is an argument separator.
	var inFunc []bool
	for i := 0; i < len(t); i++ {
		if t.sym(i, "(") {
			inFunc = append(inFunc, oneOf(t.kw(i-1), "EXTRACT", "TRIM", "SUBSTRING", "OVERLAY", "POSITION"))
			continue
		}
		if t.sym(i, ")") {
			inFunc = inFunc[:max(len(inFunc)-1, 0)]
			continue
		}
		prev := t.kw(i - 1)
		switch t.kw(i) {
		case "FROM":
			if len(inFunc) > 0 && inFunc[len(inFunc)-1] {
				continue
			}
			// IS DISTINCT FROM x
			if prev == "DISTINCT" && oneOf(t.kw(i-2), "IS", "NOT") {
				continue
			}
			op := ir.Read
			if prev == "DELETE" {
				op = ir.Write
			}
			for j := i + 1; ; {
				for oneOf(t.kw(j), "ONLY", "LATERAL") {
					j++
				}
				name, next, ok := t.name(j)
				if !ok {
					break
				}
				// a set-returning function, not a table
				if !t.sym(next, "(") {
					add(name, op)
				}
				// skip alias, look for a comma
				j = next
				if t.kw(j) == "AS" {
					j++
				}
				if a, after, ok := t.alias(j); ok {
					aliases = append(aliases, alias{a, name})
					j = after
				}
				if !t.sym(j, ",") {
					break
				}
				j++
			}
		case "JOIN":
			j := i + 1
			for t.kw(j) == "LATERAL" {
				j++
			}
			if name, next, ok := t.name(j); ok && !t.sym(next, "(") {
				add(name, ir.Read)
				if t.kw(next) == "AS" {
					next++
				}
				if a, _, ok := t.alias(next); ok {
					aliases = append(aliases, alias{a, name})
				}
			}
		case "DELETE":
			// DELETE u FROM Users u
			if name, next, ok := t.name(i + 1); ok && t.kw(i+1) != "FROM" && t.kw(next) == "FROM" {
				add(name, ir.Write)
			}
		case "INTO":
			if oneOf(prev, "INSERT", "REPLACE", "MERGE", "IGNORE", "OVERWRITE") {
				if name, _, ok := t.name(i + 1); ok {
					add(name, ir.Write)
				}
			}
		case "UPDATE":
			// FOR UPDATE, ON CONFLICT DO UPDATE, ON UPDATE
			if oneOf(prev, "FOR", "DO", "ON", "KEY", "THEN") {
				continue
			}
			j := i + 1
			for t.kw(j) == "ONLY" {
				j++
			}
			if name, _, ok := t.name(j); ok {
				add(name, ir.Write)
			}
		case "TRUNCATE":
			j := i + 1
			if t.kw(j) == "TABLE" {
				j++
			}
			if name, _, ok := t.name(j); ok {
				add(name, ir.Write)
			}
		}
	}

	var seen []Use
	for _, u := range out {
		if u.Op == ir.Write {
			for _, a := range aliases {
				if strings.EqualFold(a.name, u.Table) {
					u.Table = a.table
					break
				}
			}
		}
		if !local(u.Table) && !slices.Contains(seen, u) {
			seen = append(seen, u)
		}
	}
	return seen
}
