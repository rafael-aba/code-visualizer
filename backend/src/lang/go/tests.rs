use crate::graph::{self, EdgeKind, Graph, Kind};

const MOD: (&str, &str) = ("go.mod", "module example.com/app\n\nrequire github.com/lib/pq v1.0.0\n");

fn chart(files: &[(&str, &str)]) -> Graph {
    let mut all = vec![MOD];
    all.extend(files);
    graph::build(&crate::testing::read(&all).1)
}

fn endpoints(g: &Graph) -> Vec<String> {
    let mut v: Vec<String> = g
        .nodes
        .iter()
        .filter_map(|n| match &n.kind {
            Kind::Endpoint { method, path, .. } => Some(format!("{method} {path}")),
            _ => None,
        })
        .collect();
    v.sort();
    v
}

fn name(g: &Graph, id: &str) -> String {
    let n = g.nodes.iter().find(|n| n.id == id).unwrap();
    match &n.kind {
        Kind::Endpoint { method, path, .. } => format!("{method} {path}"),
        _ => n.label.clone(),
    }
}

/// What a block calls, guesses marked `~`.
fn calls(g: &Graph, from: &str) -> Vec<String> {
    let mut v: Vec<String> = g
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Call && name(g, &e.source) == from)
        .map(|e| format!("{}{}", if e.certain { "" } else { "~" }, name(g, &e.target)))
        .collect();
    v.sort();
    v
}

/// What an API receives, then what it returns.
fn contract(g: &Graph, from: &str) -> (Vec<String>, Vec<String>) {
    g.nodes
        .iter()
        .filter(|n| name(g, &n.id) == from)
        .find_map(|n| match &n.kind {
            Kind::Endpoint { contract: c, .. } => Some((
                c.request.iter().map(|p| format!("{} {}", p.name, p.ty.text)).collect(),
                c.response.iter().map(|t| t.text.clone()).collect(),
            )),
            _ => None,
        })
        .unwrap()
}

fn databases(g: &Graph) -> Vec<String> {
    let mut v: Vec<String> = g
        .nodes
        .iter()
        .filter_map(|n| match &n.kind {
            Kind::Database { engine, tables } => {
                let t: Vec<&str> =
                    tables.iter().map(|t| t.name.as_deref().unwrap_or("?")).collect();
                Some(format!("{}: {}", engine.label(), t.join(", ")))
            }
            _ => None,
        })
        .collect();
    v.sort();
    v
}

#[test]
fn gin_groups_across_functions() {
    let g = chart(&[
        (
            "main.go",
            r#"package main
import ("github.com/gin-gonic/gin"; "example.com/app/users"; "example.com/app/auth")
func main() {
    r := gin.Default()
    api := r.Group("/api")
    users.Register(api.Group("/users"))
    api.Use(auth.Check())
    { api.GET("/me", users.Me) }
    r.Group("admin", auth.Admin).Use(auth.Check()).POST("stats", users.Me)
    r.Match([]string{"GET", "HEAD"}, "/health", func(c *gin.Context) {})
    r.Any("/any", users.Me)
}
"#,
        ),
        (
            "users/routes.go",
            r#"package users
import "github.com/gin-gonic/gin"
func Register(g *gin.RouterGroup) {
    g.GET("", List)
    g.GET("/:id", List)
}
func List(c *gin.Context) {}
func Me(c *gin.Context) {}
"#,
        ),
        (
            "auth/auth.go",
            r#"package auth
import "github.com/gin-gonic/gin"
func Check() gin.HandlerFunc { return func(c *gin.Context) { verify() } }
func Admin(c *gin.Context) {}
func verify() {}
"#,
        ),
        // not part of the service
        (
            "main_test.go",
            "package main\nimport \"github.com/gin-gonic/gin\"\nfunc t() { gin.New().GET(\"/no\", nil) }\n",
        ),
    ]);
    assert_eq!(
        endpoints(&g),
        [
            "ANY /any", "GET /api/me", "GET /api/users", "GET /api/users/:id", "GET /health",
            "HEAD /health", "POST /admin/stats",
        ]
    );
    // middleware only applies to what is registered after it
    assert_eq!(calls(&g, "GET /api/users"), Vec::<String>::new());
    assert_eq!(calls(&g, "GET /api/me"), ["Check"]);
    assert_eq!(calls(&g, "POST /admin/stats"), ["Admin", "Check"]);
    assert_eq!(calls(&g, "Check"), ["verify"]);
}

#[test]
fn gin_router_in_a_struct() {
    let g = chart(&[(
        "main.go",
        r#"package main
import "github.com/gin-gonic/gin"
type Server struct { router *gin.Engine; store *Store }
type Store struct{}
func (s *Store) Load() {}
func (s *Server) routes() {
    s.router.GET("/a", s.a)
}
func NewServer() *Server {
    s := &Server{router: gin.New()}
    s.routes()
    return s
}
func (s *Server) a(c *gin.Context) { s.store.Load() }
"#,
    )]);
    assert_eq!(endpoints(&g), ["GET /a"]);
    assert_eq!(calls(&g, "GET /a"), ["Store.Load"]);
}

#[test]
fn net_http() {
    let g = chart(&[(
        "main.go",
        r#"package main
import "net/http"
func main() {
    mux := http.NewServeMux()
    mux.HandleFunc("GET /users/{id}", getUser)
    mux.HandleFunc("/split", split)
    mux.HandleFunc("/any", any_)
    mux.Handle("POST /guarded", guard(http.HandlerFunc(getUser)))
    mux.Handle("/obj", &Obj{})
    sub := http.NewServeMux()
    sub.HandleFunc("GET /x", getUser)
    mux.Handle("/v2/", http.StripPrefix("/v2", sub))
    http.HandleFunc("/default", any_)
    http.ListenAndServe(":80", logging(mux))
}
type Obj struct{}
func (o *Obj) ServeHTTP(w http.ResponseWriter, r *http.Request) { helper() }
func helper() {}
func getUser(w http.ResponseWriter, r *http.Request) { helper() }
func any_(w http.ResponseWriter, r *http.Request) {}
func split(w http.ResponseWriter, r *http.Request) {
    switch r.Method {
    case http.MethodGet: helper()
    case "POST":
    default: http.Error(w, "no", 405)
    }
}
func guard(next http.Handler) http.Handler { return next }
func logging(next http.Handler) http.Handler { return next }
"#,
    )]);
    assert_eq!(
        endpoints(&g),
        [
            "ANY /any", "ANY /default", "ANY /obj", "GET /split", "GET /users/{id}", "GET /v2/x",
            "POST /guarded", "POST /split",
        ]
    );
    assert_eq!(calls(&g, "POST /guarded"), ["guard", "helper", "logging"]);
    assert_eq!(calls(&g, "GET /v2/x"), ["helper", "logging"]);
    assert_eq!(calls(&g, "ANY /default"), Vec::<String>::new());
}

const SERVICE: &str = r#"package main
import "github.com/gin-gonic/gin"
type Repo interface { Load(id int) (User, error) }
type User struct { Name string `json:"name"` }
type sqlRepo struct{}
func (r *sqlRepo) Load(id int) (User, error) { return User{}, nil }
type memRepo struct{}
func (r memRepo) Load(id int) (User, error) { return User{}, nil }
type other struct{}
func (o other) Load(name string) error { return nil }
func NewRepo() Repo { return &sqlRepo{} }
type API struct { repo Repo }
func (a *API) get(c *gin.Context) {
    u, _ := a.repo.Load(1)
    c.JSON(200, gin.H{"user": u})
}
"#;

#[test]
fn interfaces_reach_what_is_passed_in() {
    let wired = format!(
        "{SERVICE}func main() {{ r := gin.New(); repo := NewRepo(); a := &API{{repo: repo}}; r.GET(\"/\", a.get) }}\n"
    );
    let g = chart(&[("main.go", &wired)]);
    assert_eq!(calls(&g, "GET /"), ["sqlRepo.Load"]);

    // who knows
    let open =
        format!("{SERVICE}func Setup(r *gin.Engine, repo Repo) {{ a := &API{{repo: repo}}; r.GET(\"/\", a.get) }}\n");
    let g = chart(&[("main.go", &open)]);
    assert_eq!(calls(&g, "GET /"), ["~memRepo.Load", "~sqlRepo.Load"]);
}

#[test]
fn handlers_show_what_they_read_and_write() {
    let g = chart(&[(
        "main.go",
        r#"package main
import ("encoding/json"; "net/http"; "github.com/gin-gonic/gin")
type Req struct { A int }
type Out struct { B string }
type Err struct { Msg string }
func main() {
    r := gin.New()
    r.POST("/gin", func(c *gin.Context) {
        var req Req
        if err := c.ShouldBindJSON(&req); err != nil { c.AbortWithStatusJSON(400, Err{Msg: "x"}); return }
        c.JSON(200, gin.H{"out": []Out{}})
    })
    http.HandleFunc("POST /std", std)
    http.HandleFunc("POST /help", help)
}
func std(w http.ResponseWriter, r *http.Request) {
    var req Req
    json.NewDecoder(r.Body).Decode(&req)
    json.NewEncoder(w).Encode(find())
}
func find() *Out { return nil }
func help(w http.ResponseWriter, r *http.Request) {
    req := new(Req)
    readJSON(w, r, req)
    respondWithJSON(w, 200, find())
}
func readJSON(w http.ResponseWriter, r *http.Request, v any) {}
func respondWithJSON(w http.ResponseWriter, code int, v any) {}
"#,
    )]);
    let want = |a: &[&str], b: &[&str]| {
        let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        (own(a), own(b))
    };
    assert_eq!(contract(&g, "POST /std"), want(&["body Req"], &["Out"]));
    assert_eq!(contract(&g, "POST /help"), want(&["body Req"], &["Out"]));
    assert_eq!(contract(&g, "POST /gin"), want(&["body Req"], &["Err", "Out"]));
}

#[test]
fn sql_databases() {
    let g = chart(&[(
        "main.go",
        r#"package main
import ("context"; "database/sql"; "net/http"; "fmt"; "github.com/jmoiron/sqlx")
const listSQL = `SELECT * FROM orders`
type Q struct { db DBTX }
type DBTX interface { QueryRow(string, ...any) *sql.Row }
func (q *Q) one() { q.db.QueryRow("SELECT 1 FROM sqlc_table WHERE id = $1") }
func main() {
    db, _ := sql.Open("postgres", "")
    x := sqlx.MustConnect("postgres", "")
    http.HandleFunc("GET /", func(w http.ResponseWriter, r *http.Request) {
        db.QueryContext(context.Background(), listSQL)
        query := "INSERT INTO items (a)"
        query += " VALUES ($1)"
        db.Exec(query)
        var out []int
        x.Select(&out, fmt.Sprintf("SELECT * FROM %s_log", "audit"))
        (&Q{db: db}).one()
        run(db, "DELETE FROM old")
        stmt, _ := db.Prepare("UPDATE prepared SET a = 1")
        stmt.Exec()
    })
}
func run(db *sql.DB, q string) { db.Exec(q) }
"#,
    )]);
    assert_eq!(databases(&g), ["PostgreSQL: audit_log, items, orders, prepared, sqlc_table"]);
}

#[test]
fn gorm_tables() {
    let g = chart(&[(
        "main.go",
        r#"package main
import ("gorm.io/gorm"; "github.com/gin-gonic/gin")
type UserAccount struct { gorm.Model; Posts []BlogPost }
type BlogPost struct { ID int }
type Odd struct { ID int }
func (Odd) TableName() string { return "strange" }
type Store struct { *gorm.DB }
func main() {
    var s Store
    r := gin.New()
    r.GET("/", func(c *gin.Context) {
        var u UserAccount
        s.Preload("Posts").First(&u, 1)
        odd := []Odd{}
        s.DB.Where("a = ?", 1).Find(&odd)
        s.Table("raw_name").Where("x").Update("a", 1)
        s.Raw("SELECT * FROM by_sql").Scan(&u)
        s.Transaction(func(tx *gorm.DB) error { return tx.Model(&BlogPost{}).Update("a", 1).Error })
    })
}
"#,
    )]);
    assert_eq!(databases(&g), ["PostgreSQL: blog_posts, by_sql, raw_name, strange, user_accounts"]);
    let fields = g.nodes.iter().find_map(|n| match &n.kind {
        Kind::Database { tables, .. } => {
            tables.iter().find(|t| t.name.as_deref() == Some("user_accounts")).map(|t| t.fields.len())
        }
        _ => None,
    });
    assert_eq!(fields, Some(2));
}

#[test]
fn mongo_collections() {
    let g = chart(&[(
        "main.go",
        r#"package main
import ("context"; "go.mongodb.org/mongo-driver/v2/mongo"; "net/http")
const users = "users"
type Repo struct { coll *mongo.Collection; db *mongo.Database; name string }
func NewRepo(db *mongo.Database, name string) *Repo { return &Repo{coll: db.Collection(users), db: db, name: name} }
func (r *Repo) a(w http.ResponseWriter, q *http.Request) {
    r.coll.FindOne(context.Background(), nil)
    r.db.Collection(r.name).InsertOne(context.Background(), nil)
}
func main() {
    var client *mongo.Client
    r := NewRepo(client.Database("x"), "tasks")
    http.HandleFunc("GET /", r.a)
}
"#,
    )]);
    assert_eq!(databases(&g), ["MongoDB: tasks, users"]);
}

#[test]
fn outbound_http() {
    let g = chart(&[(
        "main.go",
        r#"package main
import ("net/http"; "fmt")
func main() { http.HandleFunc("GET /", h) }
func h(w http.ResponseWriter, r *http.Request) {
    r.Header.Get("X"); r.URL.Query().Get("y")
    resp, _ := http.Get("https://one.com/a")
    resp.Header.Get("Z")
    req, _ := http.NewRequestWithContext(r.Context(), http.MethodPut, fmt.Sprintf("https://two.com/%d", 1), nil)
    http.DefaultClient.Do(req)
    c := &http.Client{}
    c.Post("https://three.com", "", nil)
}
"#,
    )]);
    let mut v: Vec<String> = g
        .edges
        .iter()
        .flat_map(|e| &e.requests)
        .map(|r| format!("{} {}", r.method, r.url))
        .collect();
    v.sort();
    assert_eq!(v, ["GET https://one.com/a", "POST https://three.com", "PUT https://two.com/1"]);
}

#[test]
fn survives_hostile_code() {
    let g = chart(&[
        (
            "main.go",
            r#"package main
import ("github.com/gin-gonic/gin"; "example.com/app/main")
type A struct { B }
type B struct { A }
type L []L
type I interface { J }
type J interface { I }
var x = x
func (a A) loop() A { return a.loop() }
func setup(r *gin.Engine) { setup(r); r.GET("/ok", h) }
func h(c *gin.Context) { var a A; a.loop().loop(); h(c); var i I; i.Nope() }
func main() { r := gin.New(); r.Use(r.Use); setup(r); r.GET() ; r.Group() }
func broken( {
"#,
        ),
        ("empty.go", ""),
    ]);
    assert_eq!(endpoints(&g), ["GET /ok"]);
}
