package rust_test

import (
	"strings"
	"testing"

	"github.com/rafael-aba/code-visualizer/server/internal/graph"
	. "github.com/rafael-aba/code-visualizer/server/internal/testkit"
)

func chart(t *testing.T, files Files) *graph.Graph {
	t.Helper()
	files["Cargo.toml"] = "[package]\nname = \"app\"\n[dependencies]\nsqlx = { features = [\"postgres\"] }\n"
	return Chart(t, files)
}

func one(t *testing.T, src string) *graph.Graph {
	t.Helper()
	return chart(t, Files{"src/main.rs": src})
}

func TestRocketRoutes(t *testing.T) {
	g := chart(t, Files{
		"src/main.rs": "fn main() {}\n",
		"src/lib.rs": `
mod routes;
#[launch]
pub fn rocket() -> _ {
    dotenv().ok();
    rocket::custom(config::from_env())
        .mount(
            "/api",
            routes![
                routes::users::list,
                routes::users::one,
            ],
        )
        .attach(X::fairing())
}
`,
		"src/routes/mod.rs": "pub mod users;\n",
		"src/routes/users.rs": `
#[get("/users?<page>")]
pub fn list(page: i32) {}
#[rocket::post("/users/<id>", data = "<x>")]
pub fn one(id: i32) {}
`,
	})
	Same(t, Endpoints(g), "GET /api/users", "POST /api/users/<id>")
}

func TestAxumRoutes(t *testing.T) {
	g := chart(t, Files{
		"src/main.rs": `
mod users;
mod auth;
use axum::{Router, routing::{get, post}, middleware};
#[tokio::main]
async fn main() {
    let open = Router::new().route("/health", get(health));
    let mut app = Router::new()
        .nest("/api", users::router().layer(middleware::from_fn_with_state(1, auth::check)))
        .merge(open);
    if DEV { app = app.route("/dev", axum::routing::any(health)); }
    let app = app.fallback(health);
    axum::serve(l, app).await;
}
async fn health() {}
#[cfg(test)]
mod tests { use super::*; fn x() { Router::new().route("/no", get(health)); } }
`,
		"src/users.rs": `
use axum::{Router, routing::{get, post}};
pub fn router() -> Router {
    Router::new().route("/users", get(list).post(self::create)).route("/users/{id}", axum::routing::delete(gone))
}
async fn list() {} async fn create() {} async fn gone() {}
`,
		"src/auth.rs": "pub async fn check() { verify(); }\nfn verify() {}\n",
	})
	Same(t, Endpoints(g),
		"ANY /dev", "DELETE /api/users/{id}", "GET /api/users", "GET /health", "POST /api/users")
	Same(t, Calls(g, "GET /api/users"), "auth::check")
	Same(t, Calls(g, "GET /health"))
}

func TestActixRoutes(t *testing.T) {
	g := one(t, `
use actix_web::{get, web, App, HttpServer};
async fn main() {
    HttpServer::new(move || {
        App::new()
            .wrap(from_fn(guard))
            .service(hello)
            .service(web::scope("/api").configure(config).route("/x", web::post().to(x)))
            .service(web::resource("/r/{id}").route(web::get().to(x)).route(web::put().to(x)))
    }).bind("x").run().await
}
fn config(cfg: &mut web::ServiceConfig) { cfg.service(named).route("/y", web::delete().to(x)); }
#[get("/hello")] async fn hello() {}
#[actix_web::route("/named", method = "GET", method = "POST")] async fn named() {}
async fn x() {}
async fn guard() {}
`)
	Same(t, Endpoints(g),
		"DELETE /api/y", "GET /api/named", "GET /hello", "GET /r/{id}", "POST /api/named",
		"POST /api/x", "PUT /r/{id}")
	Same(t, Calls(g, "DELETE /api/y"), "guard")
}

func TestRocketRouteLists(t *testing.T) {
	g := one(t, `
mod a { pub fn routes() -> Vec<rocket::Route> { let mut r = routes![one]; r.append(&mut super::b::routes()); r }
  #[get("/one")] pub fn one() {} }
mod b { pub fn routes() -> Vec<rocket::Route> { routes![two] } #[get("/two")] pub fn two() {} }
#[launch] fn rocket() -> _ { let i = rocket::build().mount([base(), "/v1"].concat(), a::routes()); i.mount("/w", b::routes()) }
`)
	Same(t, Endpoints(g), "GET /v1/one", "GET /v1/two", "GET /w/two")
}

func TestExtractorsAndTraits(t *testing.T) {
	g := one(t, `
use axum::{Router, routing::get, Json, extract::{State, Path}};
fn app() -> Router { Router::new().route("/", get(home).post(make)) }
pub struct Auth { id: i32 }
impl<S> FromRequestParts<S> for Auth { async fn from_request_parts(p: &mut Parts, s: &S) -> Result<Self, E> { load() } }
fn load() {}
#[async_trait] pub trait Repo { async fn get(&self, id: i32) -> Option<Item>; }
pub struct Pg; impl Repo for Pg { async fn get(&self, id: i32) -> Option<Item> { None } }
pub struct Mem; impl Repo for Mem { async fn get(&self, id: i32) -> Option<Item> { None } }
#[derive(Clone)] pub struct App { one: Arc<Pg>, any: Arc<dyn Repo> }
pub struct Item { n: i32 }
impl Item { fn touch(&self) {} }
pub struct In { n: i32 }
async fn home(user: Option<Auth>, State(app): State<App>, Path(id): Path<i32>) -> Result<Json<Vec<Item>>, E> {
    app.any.get(1).await;
    let items: Vec<Item> = vec![];
    items.iter().map(|i| i.touch());
    Ok(Json(items))
}
async fn make(State(app): State<App>, Json(body): Json<In>) -> (StatusCode, Json<Item>) {
    if let Some(i) = app.one.get(body.n).await { i.touch(); }
    todo!()
}
`)
	Same(t, Calls(g, "GET /"), "Auth::from_request_parts", "Item::touch", "~Mem::get", "~Pg::get")
	Same(t, Calls(g, "POST /"), "Item::touch", "Pg::get")
	Same(t, Contract(g, "GET /"), "id i32", "->", "Vec<Item>")
	Same(t, Contract(g, "POST /"), "body In", "->", "Item")
}

func TestCodeInsideMacros(t *testing.T) {
	g := one(t, `
use axum::{Router, routing::get};
fn app() -> Router { Router::new().route("/", get(home)) }
async fn home() {
    let (a, b) = tokio::join!(one(), two(1));
    json!({ "x": three(), "nested": { "y": [four()] } });
    run! { conn:
        pg { five() }
        my, lite { six(); }
    }
    let v = vec![format!("{}", seven())];
}
fn one() {} fn two(x: i32) {} fn three() {} fn four() {} fn five() {} fn six() {} fn seven() {}
`)
	Same(t, Calls(g, "GET /"), "five", "four", "one", "seven", "six", "three", "two")
	// positions still point at the real file
	for _, e := range g.Edges {
		if strings.HasSuffix(e.Target, "::six") && (e.Sites[0].Line != 9 || e.Sites[0].Text != "six()") {
			t.Errorf("six() is at %v", e.Sites)
		}
	}
}

func TestSQLxDieselAndRedis(t *testing.T) {
	g := chart(t, Files{
		"queries/all.sql": "SELECT * FROM from_file",
		"src/schema.rs": `
diesel::table! { posts (id) { id -> Int4, } }
diesel::table! { use x::*; tags (id) { id -> Int4, } }
`,
		"src/main.rs": `
mod schema;
use axum::{Router, routing::get};
use schema::{posts, tags};
fn app() -> Router { Router::new().route("/", get(home)) }
const Q: &str = "SELECT * FROM by_const";
#[derive(AsChangeset)] #[diesel(table_name = tags)] struct Tag { id: i32 }
async fn home(pool: PgPool, mut con: redis::aio::MultiplexedConnection, id: i32) {
    sqlx::query!("INSERT INTO by_macro (a) VALUES ($1)", 1).execute(&pool).await;
    sqlx::query_as::<_, Tag>(Q).fetch_all(&pool).await;
    sqlx::query_file!("queries/all.sql").fetch_all(&pool).await;
    posts::table.filter(posts::id.eq(1)).inner_join(tags::table).load(conn);
    diesel::insert_into(posts::table).values(1).execute(conn);
    let t = Tag { id: 1 };
    diesel::update(&t).set(1).execute(conn);
    con.set(format!("user:{id}"), 1).await;
    redis::cmd("GET").arg("key").query_async(&mut con).await;
}
`,
	})
	Same(t, Databases(g), "PostgreSQL: by_const, by_macro, from_file, posts, tags", "Redis: key, user:{id}")
	Same(t, Written(g), "by_macro", "posts", "tags", "user:{id}")
}

func TestSeaORMMongoAndHTTP(t *testing.T) {
	g := chart(t, Files{
		"src/cake.rs": `
use sea_orm::entity::prelude::*;
#[derive(DeriveEntityModel)]
#[sea_orm(table_name = "cakes")]
pub struct Model { pub id: i32 }
pub enum Relation {}
impl Entity { pub fn recent() -> Select<Self> { todo!() } }
`,
		"src/prelude.rs": "pub use super::fruit::Entity as Fruit;\n",
		"src/fruit.rs":   "#[sea_orm(table_name = \"fruits\")]\npub struct Model { pub id: i32 }\n",
		"src/main.rs": `
mod cake; mod fruit; mod prelude;
use axum::{Router, routing::get};
use prelude::*;
fn app() -> Router { Router::new().route("/", get(home)) }
struct Book { t: String }
struct Books { coll: mongodb::Collection<Book> }
impl Books { fn new(db: mongodb::Database) -> Self { Self { coll: db.collection("books") } } }
async fn home(db: DatabaseConnection, books: Books) {
    cake::Entity::find().find_also_related(Fruit).all(&db).await;
    cake::Entity::recent();
    let am = cake::ActiveModel { id: Set(1) };
    am.insert(&db).await;
    books.coll.find_one(doc! {}).await;
    let client = reqwest::Client::new();
    let r = client.post(format!("https://x.com/{}", 1)).send().await?;
    r.headers().get("etag");
    reqwest::get("https://y.com").await;
}
`,
	})
	Same(t, Databases(g), "MongoDB: books", "PostgreSQL: cakes, fruits")
	Same(t, Written(g), "cakes")
	Same(t, Calls(g, "GET /"), "Entity::recent")
	Same(t, Requests(g), "GET https://y.com", "POST https://x.com/1")
}

func TestHandlersWrittenInPlace(t *testing.T) {
	g := one(t, `
use axum::{Router, routing::get, Json};
struct Store; impl Store { fn load(&self) -> User { todo!() } }
struct User { n: i32 }
struct In { n: i32 }
fn app(store: Store) -> Router {
    Router::new()
        .route("/health", get(|| async { Json("ok") }))
        .route("/users", get(move || async move { Json(store.load()) }).post(|Json(body): Json<In>| async { save(body) }))
}
fn save(x: In) {}
`)
	Same(t, Endpoints(g), "GET /health", "GET /users", "POST /users")
	Same(t, Calls(g, "GET /health"))
	Same(t, Calls(g, "GET /users"), "Store::load")
	Same(t, Calls(g, "POST /users"), "save")
	Same(t, Contract(g, "GET /users"), "->", "User")
	Same(t, Contract(g, "POST /users"), "body In", "->")

	g = one(t, `
async fn main() { App::new().service(web::resource("/r").route(web::put().to(|| async { save() })).to(|| async {})) }
fn save() {}
`)
	Same(t, Endpoints(g), "ANY /r", "PUT /r")
	Same(t, Calls(g, "PUT /r"), "save")
}

func TestAChangedInlineHandlerIsAChangedAPI(t *testing.T) {
	src := `fn app() -> Router { Router::new().route("/a", get(|| async { one() })).route("/b", get(|| async { 2 })) } fn one() {}`
	_, before := Read(t, Files{"src/main.rs": src})
	_, after := Read(t, Files{"src/main.rs": "\n" + strings.ReplaceAll(src, "{ 2 }", "{ 3 }")})
	var changed []string
	for _, n := range graph.Diff(before, after).Nodes {
		if n.Change != "" {
			changed = append(changed, string(n.Change)+" "+n.Path)
		}
	}
	Same(t, changed, "changed /b")
}

func TestAddressesPassedIn(t *testing.T) {
	g := one(t, `
use axum::{Router, routing::get};
fn app() -> Router { Router::new().route("/", get(home)) }
async fn home(c: Api) {
    let base = format!("https://one.com/{}", 1);
    fetch(&format!("{base}/a")).await;
    middle("https://two.com").await;
    c.load("https://three.com/c");
    Api::load(&c, "https://four.com/d");
}
async fn middle(to: &str) { fetch(&format!("{to}/b")).await; middle(to).await }
async fn fetch(url: &str) { reqwest::Client::new().get(url).send().await; }
struct Api;
impl Api { fn load(&self, url: &str) { reqwest::get(format!("{url}/x")); } }
`)
	Same(t, Requests(g), "GET https://four.com/d/x", "GET https://one.com/1/a", "GET https://three.com/c/x", "GET https://two.com/b")
}

func TestSurvivesHostileCode(t *testing.T) {
	g := one(t, `
use crate::a::b; use self::b; use super::super::x; pub use y::*; mod y { pub use super::*; }
type A = B; type B = A;
struct D<T>(T); impl<T> Deref for D<T> { type Target = D<D<T>>; }
struct E; impl Deref for E { type Target = F; } struct F; impl Deref for F { type Target = E; }
trait M<T> {} fn z<T: M<T>>(t: T) where T: M<T> { t.go().go(); }
const K: &str = K;
fn app() -> Router { let r = app(); Router::new().route("/", get(home)).merge(app()).nest("/x", r) }
async fn home(e: E, d: D<i32>) { e.nope().nope(); d.nope(); z(e); home(e, d); let A { b } = x; loop_macro!(loop_macro!(a)); json!(); vec![]; format!(); }
impl Nope for Missing { fn x(&self) {} } use a::{}; impl X<
fn broken( {
`)
	Same(t, Endpoints(g), "GET /")
}
