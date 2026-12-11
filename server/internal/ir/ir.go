// Package ir holds language-neutral facts. Every language front end produces a
// Program; the chart builder only ever sees this.
package ir

import (
	"encoding/json"
	"hash/fnv"
	"slices"
	"strings"
	"unicode"
	"unicode/utf8"
)

// List is a slice that is [] rather than null in JSON when empty.
type List[T any] []T

func (l List[T]) MarshalJSON() ([]byte, error) {
	if l == nil {
		return []byte("[]"), nil
	}
	return json.Marshal([]T(l))
}

type Program struct {
	Functions []*Function
	Classes   []*Class
	Endpoints []*Endpoint
	Warnings  []string
	// Engines is the SQL engine of each service; empty where the repo does
	// not say.
	Engines map[string]Engine
}

func NewProgram() *Program {
	return &Program{Engines: map[string]Engine{}}
}

type Function struct {
	ID string
	// Label is what the block says, e.g. `UserService.create`.
	Label   string
	File    string
	Line    int
	EndLine int
	// Hash fingerprints the source text, to tell whether a pull request
	// changed it.
	Hash    uint64
	Service string
	Params  []Param
	Returns TypeRef
	Calls   []Call
	DB      []DBAccess
	HTTP    []HTTPCall
}

// TypeRef is a type as written in the source, plus the repo classes it mentions.
type TypeRef struct {
	Text   string       `json:"text"`
	Models List[string] `json:"models"`
}

// Same reports whether two types are written the same and mean the same.
func (t TypeRef) Same(o TypeRef) bool {
	return t.Text == o.Text && slices.Equal(t.Models, o.Models)
}

type Param struct {
	Name    string  `json:"name"`
	Type    TypeRef `json:"type"`
	Default string  `json:"default,omitempty"`
}

type Call struct {
	Target  string
	Certain bool
	Line    int
	Text    string
}

type Op string

const (
	Read      Op = "read"
	Write     Op = "write"
	UnknownOp Op = "unknown"
)

// Engine is a brand of database. Empty means "whatever SQL database this
// service uses".
type Engine string

const (
	Postgresql    Engine = "postgresql"
	Mysql         Engine = "mysql"
	Mariadb       Engine = "mariadb"
	Sqlite        Engine = "sqlite"
	Sqlserver     Engine = "sqlserver"
	Oracle        Engine = "oracle"
	Mongodb       Engine = "mongodb"
	Redis         Engine = "redis"
	UnknownEngine Engine = "unknown"
)

func (e Engine) Label() string {
	switch e {
	case Postgresql:
		return "PostgreSQL"
	case Mysql:
		return "MySQL"
	case Mariadb:
		return "MariaDB"
	case Sqlite:
		return "SQLite"
	case Sqlserver:
		return "SQL Server"
	case Oracle:
		return "Oracle"
	case Mongodb:
		return "MongoDB"
	case Redis:
		return "Redis"
	}
	return "Unknown"
}

type DBAccess struct {
	Engine Engine
	// Table is empty when the call hits the database but the table could not
	// be read.
	Table   string
	Op      Op
	Certain bool
	Line    int
	Text    string
}

type HTTPCall struct {
	Method string
	URL    string
	Line   int
	Text   string
}

// Host is the service a request goes to, or "" if the code does not say.
// `https://api.stripe.com/v1/x` goes to `api.stripe.com`, and
// `{settings.URL}/x` to `settings.URL`.
func (h HTTPCall) Host() string {
	_, rest, scheme := strings.Cut(h.URL, "://")
	if !scheme {
		rest = h.URL
	}
	if r, ok := strings.CutPrefix(rest, "{"); ok {
		// A setting name says which service it is; a local called `url` does not.
		v, _, _ := strings.Cut(r, "}")
		isPath := strings.IndexFunc(v, func(c rune) bool {
			return !unicode.IsLetter(c) && !unicode.IsNumber(c) && !strings.ContainsRune("_.:", c)
		}) < 0
		first, _ := utf8.DecodeRuneInString(v)
		if isPath && (strings.Contains(v, ".") || unicode.IsUpper(first)) {
			return v
		}
		return ""
	}
	if !scheme {
		return ""
	}
	if i := strings.IndexAny(rest, "/?"); i >= 0 {
		rest = rest[:i]
	}
	return rest[strings.LastIndexByte(rest, '@')+1:]
}

type ClassKind string

const (
	PlainClass ClassKind = "class"
	Model      ClassKind = "model"
	Enum       ClassKind = "enum"
	Interface  ClassKind = "interface"
)

type Class struct {
	ID      string
	Name    string
	Kind    ClassKind
	File    string
	Line    int
	Service string
	Fields  []Field
	// Table is the database table it maps to, if any.
	Table string
}

type Field struct {
	Name string  `json:"name"`
	Type TypeRef `json:"type"`
}

type Endpoint struct {
	Method  string
	Path    string
	Handler string
	Service string
	// What a caller sends, and what it gets back.
	Request  []Param
	Response []TypeRef
	// ExtraCalls are made on behalf of the route but not written in the handler
	// body (router-level dependencies, middleware).
	ExtraCalls []Call
}

// Fingerprint of a piece of source. Ignores trailing whitespace and line
// endings, which editors change on their own.
func Fingerprint(src string) uint64 {
	h := fnv.New64a()
	for l := range strings.Lines(src) {
		h.Write([]byte(strings.TrimRightFunc(l, unicode.IsSpace)))
		h.Write([]byte{'\n'})
	}
	return h.Sum64()
}

// MoveFiles rewrites every id for files that moved, so that the old and new
// versions of a moved function have the same id. Locations keep the old path.
// service names the service a (new) path belongs to.
func (p *Program) MoveFiles(renames map[string]string, service func(string) string) {
	id := func(s *string) {
		kind, rest, ok := strings.Cut(*s, ":")
		if !ok {
			return
		}
		file, name, ok := strings.Cut(rest, "::")
		if !ok {
			return
		}
		if to, moved := renames[file]; moved {
			*s = kind + ":" + to + "::" + name
		}
	}
	// Models lists may be shared, so they are copied rather than changed.
	ty := func(t *TypeRef) {
		models := make(List[string], len(t.Models))
		copy(models, t.Models)
		for i := range models {
			id(&models[i])
		}
		t.Models = models
	}
	params := func(ps []Param) []Param {
		out := append([]Param(nil), ps...)
		for i := range out {
			ty(&out[i].Type)
		}
		return out
	}
	engines := map[string]Engine{}
	serve := func(file string, s *string) {
		if to, moved := renames[file]; moved {
			file = to
		}
		now := service(file)
		if e, ok := p.Engines[*s]; ok {
			engines[now] = e
		}
		*s = now
	}
	calls := func(cs []Call) []Call {
		out := append([]Call(nil), cs...)
		for i := range out {
			id(&out[i].Target)
		}
		return out
	}
	homes := map[string]string{}
	for _, f := range p.Functions {
		serve(f.File, &f.Service)
		homes[f.ID] = f.Service
		id(&f.ID)
		f.Params = params(f.Params)
		ty(&f.Returns)
		f.Calls = calls(f.Calls)
	}
	for _, c := range p.Classes {
		serve(c.File, &c.Service)
		id(&c.ID)
		for i := range c.Fields {
			ty(&c.Fields[i].Type)
		}
	}
	for _, e := range p.Endpoints {
		if s, ok := homes[e.Handler]; ok {
			e.Service = s
		}
		id(&e.Handler)
		e.Request = params(e.Request)
		e.Response = append([]TypeRef(nil), e.Response...)
		for i := range e.Response {
			ty(&e.Response[i])
		}
		e.ExtraCalls = calls(e.ExtraCalls)
	}
	p.Engines = engines
}
