package python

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
	execs = facts.Words(`execute executemany executescript exec_driver_sql fetch fetchrow fetchval fetch_all
		fetch_one fetch_val iterate exec scalar scalars read_sql read_sql_query cursor stream`)
	ormReads = facts.Words(`select query get get_one exists join outerjoin select_from scalar scalars
		aliased`)
	ormWrites = facts.Words(`insert update delete add add_all merge bulk_save_objects bulk_insert_mappings
		bulk_update_mappings`)
	mongoReads = facts.Words(`find find_one aggregate count_documents estimated_document_count distinct
		watch`)
	mongoWrites = facts.Words(`insert_one insert_many update_one update_many delete_one delete_many
		replace_one find_one_and_update find_one_and_delete find_one_and_replace bulk_write
		create_index drop`)
	// mongoDistinctive: operations whose names nothing else uses.
	mongoDistinctive = facts.Words(`find_one count_documents insert_one insert_many update_one update_many
		delete_one delete_many replace_one find_one_and_update find_one_and_delete
		find_one_and_replace`)
	redisReads = facts.Words(`get mget exists ttl hget hgetall hmget hkeys hvals hexists lrange llen lindex
		smembers sismember scard zrange zrevrange zscore zrank zcard keys scan scan_iter xread xrange
		type strlen getbit`)
	redisWrites = facts.Words(`set setex psetex setnx mset delete unlink expire expireat incr incrby decr
		decrby getset getdel append hset hmset hdel hincrby lpush rpush lpop rpop lrem ltrim sadd srem
		spop zadd zrem zincrby xadd xack publish persist rename setbit blpop brpop`)
	httpCalls = facts.Words(`get post put patch delete head options request stream urlopen ws_connect
		urlretrieve`)
)

// driverEngine is the database a driver is for.
func driverEngine(s string) ir.Engine {
	if i := strings.IndexAny(s, ".("); i >= 0 {
		s = s[:i]
	}
	switch s {
	case "asyncpg", "psycopg", "psycopg2", "aiopg", "psycopg_pool":
		return ir.Postgresql
	case "sqlite3", "aiosqlite":
		return ir.Sqlite
	case "pymysql", "aiomysql", "MySQLdb", "mysql", "asyncmy":
		return ir.Mysql
	}
	return ""
}

// owner is what a method is called on: `b()` in `a.b().c`.
func owner(s string) string {
	i := strings.LastIndexByte(s, '.')
	if i < 0 {
		return ""
	}
	return lastSeg(s[:i])
}

// isClient: is `a.b.get` a request, rather than something done to a response?
// `httpx.get` and `httpx.Client().get` are; `httpx.get().headers.get` is not.
func isClient(s string) bool {
	return oneOf(owner(s),
		"Session()", "session()", "Client()", "AsyncClient()", "ClientSession()", "PoolManager()",
		"requests", "httpx", "aiohttp", "request", "urllib3", "api")
}

// isResult: something that came back from a query, not the connection itself.
func isResult(s string) bool {
	for x := range strings.SplitSeq(s, ".") {
		m, called := strings.CutSuffix(x, "()")
		if called && (execs[m] && m != "cursor" || oneOf(m, "query", "first", "all", "mappings")) {
			return true
		}
	}
	return false
}

func isSQLLib(s string) bool {
	return driverEngine(s) != "" || isSQLAlchemy(s) || strings.HasPrefix(s, "databases.")
}

// dataAccess records what a call does to databases and other services. ft is
// what is called, and recv what it is called on.
func (a *analyzer) dataAccess(n, f *node, method string, ft, recv *ty, e *env, out *facts.Facts) {
	// A repo's own function is never itself the database call.
	if ft.is(tFunc) || ft.is(tClass) {
		return
	}
	outside, name := "", method
	if ft.is(tExt) {
		outside = ft.text
		name = lastSeg(ft.text)
	} else if f.Kind == "identifier" {
		name = f.Text()
	}
	a.orm(n, f, name, outside, recv, e, out)
	a.rawSQL(n, name, outside, e, out)
	a.mongo(n, f, name, outside, recv, e, out)
	if outside != "" {
		a.redis(n, name, outside, e, out)
		a.request(n, name, outside, e, out)
	}
}

// tableRef is a table an expression names.
type tableRef struct {
	name    string
	certain bool
}

func btoi(b bool) int {
	if b {
		return 1
	}
	return 0
}

func (a *analyzer) enclosingClass(e *env) int {
	for f := e.fn; f != none; f = a.ix.funcs[f].parent {
		if c := a.ix.funcs[f].class; c != none {
			return c
		}
	}
	return none
}

// genericRefs lists the tables the generic repository around here may be bound to.
func (a *analyzer) genericRefs(e *env) []tableRef {
	c := a.enclosingClass(e)
	if c == none {
		return nil
	}
	tables := a.tablesOfGeneric(c)
	return each(tables, func(t string) tableRef { return tableRef{t, len(tables) == 1} })
}

// tablesIn lists the tables named anywhere in an expression: `User`,
// `User.id`, `func.count(Item.id)`.
func (a *analyzer) tablesIn(n *node, e *env) []tableRef {
	var out []tableRef
	switch n.Kind {
	case "identifier", "attribute":
		if c, ok := a.ormClass(n, e); ok {
			return []tableRef{{a.ix.classes[c].table, true}}
		}
		t := a.infer.infer(n, e)
		for _, v := range t.variants() {
			switch {
			case v.is(tTable):
				out = append(out, tableRef{v.text, true})
			case v.is(tTypeVar):
				out = append(out, a.genericRefs(e)...)
			}
		}
		// `self.model.id` in a generic repository
		if o := n.Field("object"); t == nil && n.Kind == "attribute" && o.Is("attribute", "identifier") {
			if o.Text() == "self" {
				out = append(out, a.genericRefs(e)...)
			} else {
				out = append(out, a.tablesIn(o, e)...)
			}
		}
	case "string", "lambda":
	default:
		for _, c := range n.Named() {
			out = append(out, a.tablesIn(c, e)...)
		}
	}
	return out
}

// tablesOf lists the tables of mapped objects.
func (a *analyzer) tablesOf(t *ty, e *env) []tableRef {
	if t == nil {
		return nil
	}
	var out []tableRef
	switch t.kind {
	case tInst:
		if table := a.ix.classes[t.id].table; table != "" {
			out = append(out, tableRef{table, true})
		}
	case tList, tUnion, tTuple:
		for _, p := range t.parts {
			out = append(out, a.tablesOf(p, e)...)
		}
	case tTypeVar:
		out = a.genericRefs(e)
	}
	return out
}

func (a *analyzer) orm(n, f *node, name, outside string, recv *ty, e *env, out *facts.Facts) {
	// notes.insert() / select / update / delete on a Core table
	if recv.is(tTable) {
		switch name {
		case "select", "join", "count":
			out.Access("", recv.text, ir.Read, true, n)
		case "insert", "update", "delete":
			out.Access("", recv.text, ir.Write, true, n)
		}
		return
	}
	// db.query(User).delete()
	if recv.is(tQuery) && recv.id != none && oneOf(name, "delete", "update") {
		out.Access("", a.ix.classes[recv.id].table, ir.Write, true, n)
		return
	}
	op, ok := facts.Op(name, ormReads, ormWrites)
	if !ok {
		return
	}
	lib := isSQLAlchemy(outside)
	if !lib && !recv.is(tQuery) {
		on := lastSeg(strings.ToLower(f.Field("object").Text()))
		sessionLike := slices.ContainsFunc([]string{"session", "db", "conn", "tx", "uow"},
			func(k string) bool { return strings.Contains(on, k) })
		if outside != "" || recv != nil || f.Kind != "attribute" || !sessionLike {
			return
		}
	}
	saves := oneOf(name, "add", "add_all", "merge", "delete", "bulk_save_objects")
	var found []tableRef
	for _, v := range args(n) {
		if v.Kind == "keyword_argument" {
			if v = v.Field("value"); v == nil {
				continue
			}
		}
		if saves {
			found = append(found, a.tablesOf(a.infer.infer(v, e), e)...)
		}
		found = append(found, a.tablesIn(v, e)...)
	}
	slices.SortFunc(found, func(x, y tableRef) int {
		// guesses first
		return cmp.Or(strings.Compare(x.name, y.name), cmp.Compare(btoi(x.certain), btoi(y.certain)))
	})
	for _, t := range slices.Compact(found) {
		out.Access("", t.name, op, t.certain, n)
	}
	// A session call whose model we could not work out still hits the database.
	if len(found) == 0 && lib && strings.Contains(outside, "ession") && !isResult(outside) &&
		oneOf(name, "add", "add_all", "merge", "delete", "query", "get") {
		refs := a.genericRefs(e)
		for _, t := range refs {
			out.Access("", t.name, op, t.certain, n)
		}
		if len(refs) == 0 {
			out.Access("", "", op, true, n)
		}
	}
}

// fileDriver is the database whose driver a file imports.
func (a *analyzer) fileDriver(file int) ir.Engine {
	for _, name := range a.ix.symNames[file] {
		s := a.ix.syms[file][name]
		if (s.kind == symImportModule || s.kind == symImportName) && s.path.level == 0 && len(s.path.parts) > 0 {
			if e := driverEngine(s.path.parts[0]); e != "" {
				return e
			}
		}
	}
	return ""
}

func (a *analyzer) rawSQL(n *node, name, outside string, e *env, out *facts.Facts) {
	if !execs[name] {
		return
	}
	arg := firstArg(n)
	for _, k := range []string{"query", "sql", "statement", "stmt"} {
		if arg == nil {
			arg = keywordArg(n, k)
		}
	}
	if arg == nil {
		return
	}
	// SQLAlchemy sits on the service's database, whatever else is imported.
	var engine ir.Engine
	if isSQLLib(outside) {
		engine = driverEngine(outside)
	} else {
		engine = a.fileDriver(e.file)
	}
	t := a.infer.infer(arg, e)
	switch {
	case t.is(tStr) && sqltext.LooksLike(t.text):
		out.SQL(engine, t.text, n)
	case t.is(tQuery), t.is(tTable):
		// Already recorded where the statement was built.
	default:
		runs := oneOf(name, "execute", "executemany", "fetch", "fetchrow", "fetchval", "fetch_all",
			"fetch_one", "fetch_val")
		// Skip when the statement was built by a SQLAlchemy helper here.
		built := slices.ContainsFunc(out.DB, func(x ir.DBAccess) bool { return x.Engine == "" })
		if runs && isSQLLib(outside) && !isResult(outside) && !built {
			out.Access(engine, "", ir.UnknownOp, true, n)
		}
	}
}

func (a *analyzer) mongo(n, f *node, name, outside string, recv *ty, e *env, out *facts.Facts) {
	op, ok := facts.Op(name, mongoReads, mongoWrites)
	if !ok {
		return
	}
	lib := strings.HasPrefix(outside, "pymongo") || strings.HasPrefix(outside, "motor")
	segs := strings.Split(outside, ".")
	for i, x := range segs {
		// How much is left to name after the client / database / collection.
		depth := 0
		switch x {
		case "MongoClient()", "AsyncIOMotorClient()", "AsyncMongoClient()":
			depth = 2
		case "AsyncIOMotorDatabase()", "Database()", "AsyncDatabase()":
			depth = 1
		case "AsyncIOMotorCollection()", "Collection()", "AsyncCollection()":
		default:
			continue
		}
		if depth < 2 && !lib {
			continue
		}
		rest := segs[i+1:]
		// an intermediate call means this is a cursor, not a collection
		if slices.ContainsFunc(rest, func(x string) bool { return strings.HasSuffix(x, "()") }) {
			return
		}
		collection := ""
		if depth > 0 {
			if len(rest) <= depth {
				return
			}
			collection = strings.ReplaceAll(strings.Join(rest[depth-1:len(rest)-1], "."), "·", ".")
		}
		out.Access(ir.Mongodb, collection, op, true, n)
		return
	}
	if !a.mongoUsed || !mongoDistinctive[name] || f.Kind != "attribute" || recv != nil && !recv.is(tExt) {
		return
	}
	o := f.Field("object")
	collection := o.Text()
	switch {
	case o.Is("subscript"):
		collection = a.constStr(o.Field("subscript"), e)
	case o.Is("attribute"):
		collection = o.Field("attribute").Text()
	}
	out.Access(ir.Mongodb, collection, op, true, n)
}

func (a *analyzer) redis(n *node, name, outside string, e *env, out *facts.Facts) {
	if !strings.HasPrefix(outside, "redis.") && !strings.HasPrefix(outside, "aioredis.") {
		return
	}
	// Only on a connection: `cache.hgetall(k).keys()` reads a result.
	on := owner(outside)
	if !strings.HasSuffix(on, "Redis()") && !oneOf(on, "from_url()", "pipeline()", "RedisCluster()") {
		return
	}
	op, ok := facts.Op(name, redisReads, redisWrites)
	if !ok {
		return
	}
	key := firstArg(n)
	if key == nil {
		key = keywordArg(n, "name")
	}
	out.Access(ir.Redis, a.constStr(key, e), op, true, n)
}

func (a *analyzer) request(n *node, name, outside string, e *env, out *facts.Facts) {
	lib := slices.ContainsFunc([]string{"requests.", "httpx.", "aiohttp.", "urllib.request.", "urllib3."},
		func(p string) bool { return strings.HasPrefix(outside, p) })
	if !lib || !httpCalls[name] || !isClient(outside) {
		return
	}
	var pos []*node
	for _, x := range args(n) {
		if x.Kind != "keyword_argument" && !strings.HasSuffix(x.Kind, "_splat") {
			pos = append(pos, x)
		}
	}
	arg := func(i int, name, fallback string) string {
		x := keywordArg(n, name)
		if i < len(pos) {
			x = pos[i]
		}
		if x == nil {
			return fallback
		}
		return a.constStr(x, e)
	}
	method, at := strings.ToUpper(name), 0
	switch {
	case oneOf(name, "request", "stream"):
		method, at = strings.ToUpper(arg(0, "method", "ANY")), 1
	case strings.HasPrefix(name, "url"), name == "ws_connect":
		method = "GET"
	}
	out.Request(method, arg(at, "url", "unknown URL"), n)
}
