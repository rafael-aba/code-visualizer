package csharp

import (
	"cmp"
	"slices"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/facts"
	"github.com/rafael-aba/code-visualizer/server/internal/sqltext"
)

// Recognizes calls that leave the process: databases and other HTTP services.

var (
	efWrites = facts.Words(`Add AddRange Update UpdateRange Remove RemoveRange Attach AttachRange
		ExecuteDelete ExecuteUpdate`)
	sqlCalls = facts.Words(`Query QueryFirst QueryFirstOrDefault QuerySingle QuerySingleOrDefault
		QueryMultiple QueryUnbuffered Execute ExecuteScalar ExecuteReader ExecuteSqlRaw
		ExecuteSqlInterpolated ExecuteSql FromSqlRaw FromSqlInterpolated FromSql SqlQuery
		SqlQueryRaw`)
	mongoReads = facts.Words(`Find FindSync Aggregate CountDocuments EstimatedDocumentCount
		Distinct Watch AsQueryable`)
	mongoWrites = facts.Words(`InsertOne InsertMany UpdateOne UpdateMany DeleteOne DeleteMany
		ReplaceOne FindOneAndUpdate FindOneAndDelete FindOneAndReplace BulkWrite`)
	httpCalls = map[string]string{
		"Get": "GET", "GetString": "GET", "GetStream": "GET", "GetByteArray": "GET", "GetFromJson": "GET",
		"GetFromJsonAsAsyncEnumerable": "GET", "Post": "POST", "PostAsJson": "POST", "Put": "PUT",
		"PutAsJson": "PUT", "Patch": "PATCH", "PatchAsJson": "PATCH", "Delete": "DELETE",
		"DeleteFromJson": "DELETE",
	}
	dbContexts = []string{"DbContext", "IdentityDbContext", "IdentityUserContext", "ApiAuthorizationDbContext"}
)

// connectionEngine is the database a connection or command is for.
func connectionEngine(name string) ir.Engine {
	switch name {
	case "SqlConnection", "SqlCommand":
		return ir.Sqlserver
	case "NpgsqlConnection", "NpgsqlCommand", "NpgsqlDataSource":
		return ir.Postgresql
	case "MySqlConnection", "MySqlCommand":
		return ir.Mysql
	case "SqliteConnection", "SqliteCommand", "SQLiteConnection", "SQLiteCommand":
		return ir.Sqlite
	case "OracleConnection", "OracleCommand":
		return ir.Oracle
	}
	return ""
}

func (a *analyzer) tableName(id int) string { return cmp.Or(a.tables[id], a.ix.types[id].name) }

// entity records a use of an entity type's table; of several when it is a type
// parameter.
func (a *analyzer) entity(v *ty, op ir.Op, n *node, e *env, out *facts.Facts) {
	var tables []string
	switch {
	case v.is(tNamed):
		tables = append(tables, a.tableName(v.id))
	case v.is(tParam) && e.class != none:
		for _, id := range a.argumentsFor(e.class, v.name) {
			tables = append(tables, a.tableName(id))
		}
		slices.Sort(tables)
		tables = slices.Compact(tables)
	}
	if len(tables) == 0 {
		out.Access("", "", op, true, n)
	}
	for _, table := range tables {
		out.Access("", table, op, len(tables) == 1, n)
	}
}

// dbSet records `context.Users` and `_context.Set<T>()`: touching a DbSet is
// using its table.
func (a *analyzer) dbSet(n *node, e *env, out *facts.Facts) {
	name := ""
	switch n.Kind {
	case "identifier":
		name = n.Text()
	case "member_access_expression":
		name = simpleName(n.Field("name"))
	case "invocation_expression":
		if name = simpleName(n.Field("function").Field("name")); name != "Set" {
			return
		}
	}
	// the function part of a call is not itself a value, and
	// `_set = context.Set<T>()` in a constructor only keeps it for later
	if n.Parent.Field("function") == n || n.Parent.Is("assignment_expression") {
		return
	}
	// a DbSet handed in as a parameter counts as well
	local := e.vars[name]
	if name != "Set" && !a.dbSets[name] && !(local.is(tExt) && local.name == "DbSet") {
		return
	}
	v := a.infer.infer(n, e)
	if !v.is(tExt) || v.name != "DbSet" || len(v.args) == 0 {
		return
	}
	a.entity(v.args[0], chainOp(n), n, e, out)
	a.includes(n, v.args[0], e, out)
}

// chainOp: does the chain of calls on a DbSet end up writing?
func chainOp(n *node) ir.Op {
	for p := n.Parent; p != nil; n, p = p, p.Parent {
		switch {
		case p.Kind == "member_access_expression" && p.Field("expression") == n:
			if efWrites[strings.TrimSuffix(simpleName(p.Field("name")), "Async")] {
				return ir.Write
			}
		case p.Kind == "invocation_expression" && p.Field("function") == n:
		default:
			return ir.Read
		}
	}
	return ir.Read
}

// includes records `.Include(x => x.Author).ThenInclude(a => a.Posts)`, which
// reads more tables.
func (a *analyzer) includes(n *node, of *ty, e *env, out *facts.Facts) {
	last := of
	for n.Parent.Is("member_access_expression") && n.Parent.Field("expression") == n &&
		n.Parent.Parent.Is("invocation_expression") {
		n = n.Parent.Parent
		name := simpleName(n.Field("function").Field("name"))
		v := firstValue(n)
		if !oneOf(name, "Include", "ThenInclude") || v == nil {
			continue
		}
		t := last
		if name == "Include" {
			t = of
		}
		if v.Kind == "lambda_expression" {
			inner := e.clone()
			a.lambdaParams(v, []*ty{t}, inner)
			// x => x.Posts.Where(...): the property is what matters
			t = a.infer.infer(firstMember(v.Field("body")), inner)
		} else {
			for part := range strings.SplitSeq(a.string(v, e), ".") {
				if t = a.member(t, part, nil); t.isCollection() {
					t = t.elem()
				}
			}
		}
		if t.isCollection() {
			t = t.elem()
		}
		if t.is(tNamed) {
			a.entity(t, ir.Read, n, e, out)
			last = t
		}
	}
}

// firstMember is the `x.A` in `x.A.B.C()`.
func firstMember(n *node) *node {
	switch {
	case n.Is("member_access_expression"):
		if x := n.Field("expression"); !x.Is("identifier") {
			return firstMember(x)
		}
		return n
	case n.Is("invocation_expression"):
		return firstMember(n.Field("function"))
	case n.Is("parenthesized_expression", "postfix_unary_expression"):
		return firstMember(n.NamedChild(0))
	}
	return nil
}

// dataAccess records what a call does to databases and other services. f is
// what is called.
func (a *analyzer) dataAccess(n *node, f *ty, name string, e *env, out *facts.Facts) {
	base := strings.TrimSuffix(name, "Async")
	var on *ty
	if f.is(tExtMethod) {
		on = f.on
	}
	switch {
	case on == nil:
	case slices.Contains(dbContexts, on.name):
		// context.Add(user), context.Remove(user), context.Find<User>(id)
		if efWrites[base] || base == "Entry" {
			for _, x := range arguments(n) {
				v := a.infer.infer(valueOf(x), e)
				if v.isCollection() {
					v = v.elem()
				}
				if v.is(tNamed, tParam) {
					a.entity(v, ir.Write, n, e, out)
				}
			}
		} else if base == "Find" && len(f.targs) > 0 {
			a.entity(f.targs[0], ir.Read, n, e, out)
		}
	case on.name == "IMongoCollection":
		a.mongo(n, on, base, e, out)
		return
	case strings.HasSuffix(on.name, "HttpClient"):
		if verb, url := httpCalls[base], firstValue(n); verb != "" && url != nil {
			a.request(n, verb, url, e, out)
		}
		return
	}
	if sqlCalls[base] {
		var engine ir.Engine
		if on != nil {
			engine = connectionEngine(on.name)
		}
		a.rawSQL(n, engine, on != nil, e, out)
	}
}

func (a *analyzer) mongo(n *node, on *ty, base string, e *env, out *facts.Facts) {
	op, ok := facts.Op(base, mongoReads, mongoWrites)
	if !ok {
		return
	}
	var names []string
	if of := on.elem(); on.table != "" {
		names = append(names, on.table)
	} else if of.is(tNamed) {
		names = append(names, a.ix.types[of.id].name)
	} else if of.is(tParam) && e.class != none {
		for _, id := range a.argumentsFor(e.class, of.name) {
			names = append(names, a.ix.types[id].name)
		}
		slices.Sort(names)
	}
	if len(names) == 0 {
		out.Access(ir.Mongodb, "", op, true, n)
	}
	for _, name := range names {
		out.Access(ir.Mongodb, name, op, len(names) == 1, n)
	}
}

// record records uses of tables. `[dbo].[User]` and `dbo.User` are `User`;
// other schemas keep their name.
func record(out *facts.Facts, engine ir.Engine, uses []sqltext.Use, n *node) {
	for _, u := range uses {
		out.Access(engine, strings.TrimPrefix(u.Table, "dbo."), u.Op, true, n)
	}
}

func (a *analyzer) rawSQL(n *node, engine ir.Engine, library bool, e *env, out *facts.Facts) {
	for _, x := range arguments(n) {
		// FormattableString and CommandDefinition are still strings in the source
		v := a.infer.infer(valueOf(x), e)
		if !v.is(tStr) {
			continue
		}
		if sqltext.LooksLike(v.name) {
			uses := sqltext.Tables(v.name)
			record(out, engine, uses, n)
			if len(uses) == 0 {
				out.Access(engine, "", ir.Read, true, n)
			}
			return
		}
		// a stored procedure the repo defines
		if uses, ok := a.procedures[procName(v.name)]; ok {
			record(out, engine, uses, n)
			return
		}
	}
	if !library || engine == "" && !strings.Contains(n.Text(), "StoredProcedure") {
		return
	}
	// Statements passed in by the caller are recorded there.
	if v := firstValue(n); v.Is("identifier") && e.fn != none {
		if slices.ContainsFunc(a.ix.funcs[e.fn].params, func(p param) bool { return p.name == v.Text() }) {
			return
		}
	}
	out.Access(engine, "", ir.UnknownOp, true, n)
}

// creation records `new SqlCommand("SELECT ...", connection)` and
// `new HttpRequestMessage(...)`.
func (a *analyzer) creation(n *node, v *ty, e *env, out *facts.Facts) {
	if !v.is(tExt) {
		return
	}
	engine := connectionEngine(v.name)
	if v.name == "CommandDefinition" || strings.HasSuffix(v.name, "Command") && engine != "" {
		if a.infer.infer(firstValue(n), e).is(tStr) {
			a.rawSQL(n, engine, false, e, out)
		}
	}
	if args := arguments(n); v.name == "HttpRequestMessage" && len(args) >= 2 {
		m, url := valueOf(args[0]), valueOf(args[1])
		if m == nil || url == nil {
			return
		}
		method := "ANY"
		if verb, ok := strings.CutPrefix(m.Text(), "HttpMethod."); ok && !strings.Contains(verb, ".") {
			method = strings.ToUpper(verb)
		}
		a.request(n, method, url, e, out)
	}
}

// commandText records `command.CommandText = "SELECT ..."`.
func (a *analyzer) commandText(n *node, e *env, out *facts.Facts) {
	if !strings.HasSuffix(n.Field("left").Text(), "CommandText") {
		return
	}
	if v := a.infer.infer(n.Field("right"), e); v.is(tStr) && sqltext.LooksLike(v.name) {
		record(out, "", sqltext.Tables(v.name), n)
	}
}

func (a *analyzer) request(n *node, method string, url *node, e *env, out *facts.Facts) {
	// new Uri("...")
	if v := firstValue(url); url.Kind == "object_creation_expression" && v != nil {
		url = v
	}
	s := a.string(url, e)
	relative := !strings.Contains(s, "://") && !strings.HasPrefix(s, "{")
	if base, ok := a.baseURLs[e.class]; ok && relative {
		s = strings.TrimRight(base, "/") + "/" + strings.TrimLeft(s, "/")
	}
	out.Request(method, s, n)
}

// procName turns `[dbo].[User_Read]` into `user_read`.
func procName(s string) string {
	s = strings.TrimSpace(s)
	return strings.ToLower(strings.Trim(s[strings.LastIndexByte(s, '.')+1:], `[]"`))
}
