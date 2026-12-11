package golang

import (
	"slices"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/facts"
	"github.com/rafael-aba/code-visualizer/server/internal/sqltext"
)

// Recognizes calls that leave the process: databases and other HTTP services.

var (
	execs = facts.Words(`Query QueryRow QueryContext QueryRowContext Exec ExecContext Prepare
		PrepareContext Get GetContext Select SelectContext NamedExec NamedExecContext NamedQuery
		NamedQueryContext Queryx QueryxContext QueryRowx QueryRowxContext MustExec MustExecContext
		Preparex PrepareNamed Queue Raw`)
	gormReads = facts.Words(`First Find Take Last Count Scan Pluck Rows Row FirstOrInit
		FindInBatches ScanRows`)
	gormWrites = facts.Words(`Create Save Delete Update Updates UpdateColumn UpdateColumns
		FirstOrCreate CreateInBatches`)
	mongoReads = facts.Words(`Find FindOne Aggregate CountDocuments EstimatedDocumentCount Distinct
		Watch`)
	mongoWrites = facts.Words(`InsertOne InsertMany UpdateOne UpdateMany UpdateByID DeleteOne
		DeleteMany ReplaceOne FindOneAndUpdate FindOneAndDelete FindOneAndReplace BulkWrite Drop`)
)

// dataAccess records what a call does to databases and other services. ft is
// what is called.
func (a *analyzer) dataAccess(n *node, name string, ft *ty, e *env, out *deeds) {
	var x *ext
	if ft.is(tExt) {
		x = ft.ext
	}
	switch {
	case x != nil && x.isGorm():
		a.gorm(n, name, x, e, out)
	case x != nil && x.isMongo():
		a.mongo(n, name, x, e, out)
	case x != nil && (x.pkg == httpPkg || strings.Contains(x.pkg, "go-resty/resty")):
		a.request(n, name, x, e, out)
	default:
		a.rawSQL(n, name, x, e, out)
		a.wrappedMongo(n, name, ft, e, out)
	}
}

func (a *analyzer) rawSQL(n *node, name string, x *ext, e *env, out *deeds) {
	if !execs[name] {
		return
	}
	var engine ir.Engine
	if x != nil && (strings.Contains(x.pkg, "jackc/pgx") || strings.Contains(x.pkg, "lib/pq")) {
		engine = ir.Postgresql
	}
	for _, arg := range args(n) {
		if v := a.infer.infer(arg, e); v.is(tStr) && sqltext.LooksLike(v.text) {
			out.SQL(engine, v.text, n)
			return
		}
	}
	// A statement prepared from SQL we have already seen.
	if x == nil || !x.isSQL() || strings.Contains(x.path, "Prepare") || strings.HasPrefix(x.owner(), "Stmt") {
		return
	}
	// Statements passed in by the caller are recorded there.
	if e.fn != none && slices.ContainsFunc(args(n), func(arg *node) bool {
		return arg.Kind == "identifier" && slices.ContainsFunc(a.ix.funcs[e.fn].params, func(p binding) bool {
			return p.name == arg.Text() && p.typ.Text() == "string"
		})
	}) {
		return
	}
	if !oneOf(name, "Get", "Select") || strings.Contains(x.pkg, "sqlx") {
		out.Access(engine, "", ir.UnknownOp, true, n)
	}
}

func (a *analyzer) gorm(n *node, name string, x *ext, e *env, out *deeds) {
	all := args(n)
	first := a.infer.infer(arg(all, 0), e)
	if oneOf(name, "Exec", "Raw") {
		if first.is(tStr) && sqltext.LooksLike(first.text) {
			out.SQL("", first.text, n)
		} else {
			out.Access("", "", ir.UnknownOp, true, n)
		}
		return
	}
	// Raw(...).Scan(&x): the SQL said which table
	if strings.Contains(x.path, "Raw()") || strings.Contains(x.path, "Association()") {
		return
	}
	if oneOf(name, "Preload", "Joins") {
		if first.is(tStr) {
			a.relation(n, first.text, x, e, out)
		}
		return
	}
	op, ok := facts.Op(name, gormReads, gormWrites)
	if !ok {
		return
	}
	table := x.table
	if model := x.model; table == "" {
		for _, arg := range all {
			if model == none {
				model = a.modelOf(a.infer.infer(arg, e))
			}
		}
		if model != none {
			table = a.gormTable(model)
		}
	}
	// `rows.Scan` and friends on something that is not a query
	if table == "" && name == "Scan" {
		return
	}
	out.Access("", table, op, true, n)
}

// relation records the table a Preload or Joins reaches.
func (a *analyzer) relation(n *node, s string, x *ext, e *env, out *deeds) {
	if strings.Contains(s, " ") {
		for _, u := range sqltext.Tables("SELECT 1 " + s) {
			out.Access("", u.Table, ir.Read, true, n)
		}
		return
	}
	// a relation: the model it belongs to comes at the end of the chain
	model := a.chainModel(n, e)
	if model == none {
		model = x.model
	}
	if model == none {
		return
	}
	name, _, _ := strings.Cut(s, ".")
	if file, typ := a.ix.findField(model, name, 0); typ != nil {
		if r := a.modelOf(a.typ(file, typ)); r != none {
			out.Access("", a.gormTable(r), ir.Read, true, n)
		}
	}
}

func (a *analyzer) gormTable(model int) string {
	name := a.tableName(model)
	a.models[model] = name
	return name
}

// chainModel is the model at the end of `db.Preload("X").Find(&user)`.
func (a *analyzer) chainModel(n *node, e *env) int {
	for n.Parent.Is("selector_expression") && n.Parent.Parent.Is("call_expression") {
		n = n.Parent.Parent
		for _, x := range args(n) {
			if m := a.modelOf(a.infer.infer(x, e)); m != none {
				return m
			}
		}
	}
	return none
}

func (a *analyzer) mongo(n *node, name string, x *ext, e *env, out *deeds) {
	op, ok := facts.Op(name, mongoReads, mongoWrites)
	// only on a collection: not options.Find(), not cursor methods
	if !ok || !strings.HasSuffix(x.pkg, "/mongo") || !oneOf(x.owner(), "Collection", "Collection()") {
		return
	}
	table := x.table
	if strings.HasPrefix(table, "{") {
		names := a.collectionNames(n, e)
		for _, t := range names {
			out.Access(ir.Mongodb, t, op, len(names) == 1, n)
		}
		if len(names) > 0 {
			return
		}
		table = ""
	}
	out.Access(ir.Mongodb, table, op, true, n)
}

// collectionNames holds what the name in `x.Collection(name)` can be, for the
// object a method is called on.
func (a *analyzer) collectionNames(n *node, e *env) []string {
	o := bare(n.Field("function").Field("operand"))
	if o.Is("identifier") && e.fn != none {
		if set := assigned(a.ix.funcs[e.fn].node, o.Text()); len(set) == 1 {
			o = bare(set[0])
		}
	}
	name := arg(args(o), 0)
	if name == nil || !o.Is("call_expression") || o.Field("function").Field("field").Text() != "Collection" {
		return nil
	}
	return a.strings(name, e, 0)
}

// wrappedMongo handles Mongo behind the repo's own interfaces, as is common
// for testing.
func (a *analyzer) wrappedMongo(n *node, name string, ft *ty, e *env, out *deeds) {
	telling := strings.HasSuffix(name, "One") || strings.HasSuffix(name, "Many") || oneOf(name, "Find", "Aggregate")
	if !a.usesMongo || !telling || ft != nil && !ft.is(tFunc) {
		return
	}
	op, ok := facts.Op(name, mongoReads, mongoWrites)
	if !ok {
		return
	}
	if names := a.collectionNames(n, e); len(names) <= 4 {
		for _, t := range names {
			out.Access(ir.Mongodb, t, op, len(names) == 1, n)
		}
	}
}

func (a *analyzer) request(n *node, name string, x *ext, e *env, out *deeds) {
	all := args(n)
	method, url := (*node)(nil), arg(all, 0)
	owner := x.owner()
	switch {
	case x.pkg != httpPkg:
		if !oneOf(name, "Get", "Post", "Put", "Patch", "Delete", "Head") || !strings.Contains(x.path, "R()") {
			return
		}
	case x.path == "NewRequest":
		method, url = arg(all, 0), arg(all, 1)
	case x.path == "NewRequestWithContext":
		method, url = arg(all, 1), arg(all, 2)
	case !oneOf(name, "Get", "Head", "Post", "PostForm"):
		return
	case owner != "" && !strings.Contains(owner, "Client"):
		// such as `http.Header.Get`
		return
	}
	if url == nil {
		return
	}
	verb := strings.ToUpper(name)
	if method != nil {
		if i := strings.LastIndex(method.Text(), "http.Method"); i >= 0 {
			verb = strings.ToUpper(method.Text()[i+len("http.Method"):])
		} else {
			verb = strings.ToUpper(a.string(method, e))
		}
	} else if name == "PostForm" {
		verb = "POST"
	}
	out.Request(verb, a.string(url, e), n)
}
