package rust

import (
	"slices"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/facts"
	"github.com/rafael-aba/code-visualizer/server/internal/sqltext"
)

// Recognizes calls that leave the process: databases and other HTTP services.

var (
	// sqlCalls are functions and methods that are given SQL.
	sqlCalls = facts.Words(`query query_as query_scalar query_with query_as_with raw_sql sql_query
		from_string from_sql_and_values new execute execute_unprepared batch_execute prepare
		prepare_cached query_one query_opt query_raw query_row query_map push simple_query fetch_one
		fetch_all fetch_optional`)
	mongoReads = facts.Words(`find find_one aggregate count_documents estimated_document_count
		distinct watch`)
	mongoWrites = facts.Words(`insert_one insert_many update_one update_many delete_one delete_many
		replace_one find_one_and_update find_one_and_delete find_one_and_replace bulk_write drop`)
	redisReads = facts.Words(`get mget exists ttl hget hgetall hmget hkeys hvals hexists lrange llen
		lindex smembers sismember scard zrange zrevrange zscore zrank zcard keys scan scan_match xread
		xrange strlen`)
	redisWrites = facts.Words(`set set_ex pset_ex set_nx mset del unlink expire expire_at incr decr
		getset get_del append hset hset_multiple hdel hincr lpush rpush lpop rpop lrem ltrim sadd srem
		spop zadd zrem zincr xadd xack publish persist rename blpop brpop set_options`)
)

// sqlMacro records `sqlx::query!("SELECT ...")` and its relatives.
func (a *analyzer) sqlMacro(n *node, e *env, out *facts.Facts) {
	name := macroName(n)
	if !strings.HasPrefix(name, "query") {
		return
	}
	// the SQL may be a constant, or pieces joined with `+`
	text := ""
	for _, c := range tokensOf(n).Named() {
		isLiteral := c.Is("string_literal", "raw_string_literal")
		if !isLiteral && !(c.Kind == "identifier" && text == "") {
			continue
		}
		if v := a.infer.infer(c, e); v.is(tStr) {
			if text += v.path; isLiteral {
				text += " "
			}
		}
	}
	if strings.HasPrefix(name, "query_file") {
		want := strings.TrimSpace(text)
		for _, p := range a.project.Paths {
			if strings.HasSuffix(p, ".sql") && (p == want || strings.HasSuffix(p, "/"+want)) {
				out.SQL("", a.project.Source(p), n)
				return
			}
		}
	} else if sqltext.LooksLike(text) {
		out.SQL("", text, n)
	}
}

// calledName is the last part of what a call calls.
func calledName(f *node) string {
	if f.Is("generic_function") {
		f = f.Field("function")
	}
	if f.Is("field_expression") {
		return f.Field("field").Text()
	}
	return last(pathOf(f))
}

// dataAccess records what a call does to databases and other services. v is
// what is called.
func (a *analyzer) dataAccess(n, f *node, v *ty, e *env, out *facts.Facts) {
	name, all := calledName(f), args(n)
	if sqlCalls[name] {
		for _, x := range all {
			if s := a.infer.infer(x, e); s.is(tStr) && sqltext.LooksLike(s.path) {
				out.SQL("", s.path, n)
				return
			}
		}
	}
	// use records that the table of a mapped type is used.
	use := func(x *ty, op ir.Op) {
		if x.is(tNamed) && a.tables[x.id] != "" {
			out.Access("", a.tables[x.id], op, true, n)
		}
	}
	// diesel::update(&user), diesel::insert_into(...).values(&new_user)
	if !v.is(tFunc) && oneOf(name, "update", "delete", "save_changes") {
		for _, x := range all {
			use(a.infer.infer(x, e), ir.Write)
		}
	}
	if name == "belonging_to" {
		if p := pathOf(f); len(p) > 0 {
			use(a.pathType(p[:len(p)-1], e), ir.Read)
		}
	}
	// active_model.insert(db)
	if f.Kind == "field_expression" && oneOf(name, "insert", "update", "save", "delete", "upsert") {
		on := a.infer.infer(f.Field("value"), e)
		if on.is(tSea) && on.path == "ActiveModel" {
			out.Access("", on.table, ir.Write, true, n)
		}
		if on.is(tNamed) && a.ix.types[on.id].name == "Model" && !v.is(tFunc) {
			use(on, ir.Write)
		}
	}
	if v.is(tExtMethod) {
		a.mongo(n, v.on, v.path, out)
		a.redis(n, v.on, v.path, e, out)
		a.http(n, v.on, v.path, e, out)
	}
	if v.is(tExt) {
		if v.path == "reqwest::get" && len(all) > 0 {
			out.Request("GET", a.string(all[0], e), n)
		}
		if strings.HasSuffix(v.path, "redis::cmd") || v.path == "cmd" {
			a.redisCommand(n, e, out)
		}
	}
}

// tablePath: a mention of a Diesel table or a SeaORM entity is a use of it.
func (a *analyzer) tablePath(n *node, e *env, out *facts.Facts) {
	if n.Kind == "identifier" {
		// a field or method called like the table is not it
		p := n.Parent
		if p == nil || p.Is("scoped_identifier", "field_initializer") ||
			p.Kind == "field_expression" && p.Field("value") != n {
			return
		}
		name := n.Text()
		_, local := e.vars[name]
		if a.ix.tables[name] && !local {
			if v := a.pathType([]string{name}, e); v.is(tTable) {
				out.Access("", v.table, written(n), true, n)
			}
		}
		// SeaORM entity under another name: find_also_related(Fruit)
		if startsUpper(name) {
			if v := a.pathType([]string{name}, e); v.is(tSea) && v.path == "Entity" {
				out.Access("", v.table, ir.Read, true, n)
			}
		}
		return
	}
	path := pathOf(n)
	switch v := a.pathType(path, e); {
	case v.is(tTable) && last(path) == "table":
		out.Access("", v.table, written(n), true, n)
	case v.is(tSea) && v.path == "Entity":
		op := ir.Read
		for _, w := range []string{"insert", "update", "delete", "upsert"} {
			if strings.HasPrefix(last(path), w) {
				op = ir.Write
			}
		}
		out.Access("", v.table, op, true, n)
	}
}

// written: is a table the target of `insert_into(...)`, `update(...)` or
// `delete(...)`?
func written(n *node) ir.Op {
	for p := n.Parent; p != nil; n, p = p, p.Parent {
		switch {
		case p.Kind == "field_expression" && p.Field("value") == n:
			// users::table.filter(...): still about the same table
		case p.Kind == "call_expression" && p.Field("function") == n:
		case p.Kind == "reference_expression":
		case p.Kind == "arguments":
			// only the first argument is the target
			if p.NamedChild(0) == n && oneOf(last(pathOf(p.Parent.Field("function"))),
				"insert_into", "insert_or_ignore_into", "replace_into", "update", "delete", "copy_from") {
				return ir.Write
			}
			return ir.Read
		default:
			return ir.Read
		}
	}
	return ir.Read
}

func (a *analyzer) mongo(n *node, on *ty, name string, out *facts.Facts) {
	if on.name() != "Collection" || !strings.Contains(on.path, "mongodb") {
		return
	}
	op, ok := facts.Op(name, mongoReads, mongoWrites)
	if !ok {
		return
	}
	table := on.table
	if table == "" || strings.HasPrefix(table, "{") {
		// an unnamed collection of Book is at least known to hold books
		table = ""
		if len(on.args) > 0 && on.args[0].is(tNamed) {
			table = a.ix.types[on.args[0].id].name
		}
	}
	out.Access(ir.Mongodb, table, op, true, n)
}

func (a *analyzer) redis(n *node, on *ty, name string, e *env, out *facts.Facts) {
	// a connection, not the reply to a command
	if !oneOf(on.crate(), "redis", "deadpool_redis", "bb8_redis", "fred") ||
		strings.Contains(on.path, "cmd()") || strings.Contains(on.path, "pipe()") {
		return
	}
	op, ok := facts.Op(name, redisReads, redisWrites)
	all := args(n)
	// pool.get() hands out a connection
	if !ok || name == "get" && (on.name() == "Pool" || len(all) == 0) {
		return
	}
	key := ""
	if len(all) > 0 {
		key = a.string(all[0], e)
	}
	out.Access(ir.Redis, key, op, true, n)
}

// redisCommand records `redis::cmd("SET").arg(key).arg(value)`.
func (a *analyzer) redisCommand(n *node, e *env, out *facts.Facts) {
	v := a.infer.infer(arg(args(n), 0), e)
	if !v.is(tStr) {
		return
	}
	cmd := strings.ToLower(v.path)
	op, ok := facts.Op(cmd, redisReads, redisWrites)
	if !ok && !oneOf(cmd, "eval", "setex") {
		return
	}
	key := ""
	if n.Parent.Is("field_expression") {
		if x := arg(args(n.Parent.Parent), 0); x != nil {
			key = a.string(x, e)
		}
	}
	out.Access(ir.Redis, key, op, true, n)
}

func (a *analyzer) http(n *node, on *ty, name string, e *env, out *facts.Facts) {
	sent := []string{"get()", "post()", "put()", "patch()", "delete()", "head()", "request()", "send()"}
	if !oneOf(on.crate(), "reqwest", "reqwest_middleware") ||
		slices.ContainsFunc(sent, func(s string) bool { return strings.Contains(on.path, s) }) {
		return
	}
	all := args(n)
	switch {
	case oneOf(name, "get", "post", "put", "patch", "delete", "head") && len(all) > 0:
		out.Request(strings.ToUpper(name), a.string(all[0], e), n)
	case name == "request" && len(all) == 2:
		method := "ANY"
		if i := strings.LastIndex(all[0].Text(), "Method::"); i >= 0 {
			method = all[0].Text()[i+len("Method::"):]
		}
		out.Request(method, a.string(all[1], e), n)
	}
}
