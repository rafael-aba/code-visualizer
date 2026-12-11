use crate::graph::{self, EdgeKind, Graph, Kind};

const TOML: (&str, &str) =
    ("Cargo.toml", "[package]\nname = \"app\"\n[dependencies]\nsqlx = { features = [\"postgres\"] }\n");

fn chart(files: &[(&str, &str)]) -> Graph {
    let mut all = vec![TOML];
    all.extend(files.iter().filter(|f| f.0 != "Cargo.toml"));
    graph::build(&crate::testing::read(&all).1)
}

fn one(src: &str) -> Graph {
    chart(&[("src/main.rs", src)])
}

fn name(g: &Graph, id: &str) -> String {
    let n = g.nodes.iter().find(|n| n.id == id).unwrap();
    match &n.kind {
        Kind::Endpoint { method, path, .. } => format!("{method} {path}"),
        _ => n.label.clone(),
    }
}

fn endpoints(g: &Graph) -> Vec<String> {
    let is = |n: &&graph::Node| matches!(n.kind, Kind::Endpoint { .. });
    let mut v: Vec<String> = g.nodes.iter().filter(is).map(|n| name(g, &n.id)).collect();
    v.sort();
    v
}

#[test]
fn rocket_routes() {
    let g = chart(&[
        ("Cargo.toml", "[package]\nname = \"app\"\n"),
        ("src/main.rs", "fn main() {}\n"),
        (
            "src/lib.rs",
            "mod routes;\n#[launch]\npub fn rocket() -> _ {\n    dotenv().ok();\n    rocket::custom(config::from_env())\n        .mount(\n            \"/api\",\n            routes![\n                routes::users::list,\n                routes::users::one,\n            ],\n        )\n        .attach(X::fairing())\n}\n",
        ),
        ("src/routes/mod.rs", "pub mod users;\n"),
        ("src/routes/users.rs", "#[get(\"/users?<page>\")]\npub fn list(page: i32) {}\n#[rocket::post(\"/users/<id>\", data = \"<x>\")]\npub fn one(id: i32) {}\n"),
    ]);
    assert_eq!(endpoints(&g), ["GET /api/users", "POST /api/users/<id>"]);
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

/// `Engine: table` with `:w` after tables that are written.
fn databases(g: &Graph) -> Vec<String> {
    let mut v: Vec<String> = g
        .nodes
        .iter()
        .filter_map(|n| match &n.kind {
            Kind::Database { engine, tables } => {
                let t: Vec<String> = tables
                    .iter()
                    .map(|t| {
                        let w = t.uses.iter().any(|u| u.op == crate::ir::Op::Write);
                        format!("{}{}", t.name.as_deref().unwrap_or("?"), if w { ":w" } else { "" })
                    })
                    .collect();
                Some(format!("{}: {}", engine.label(), t.join(", ")))
            }
            _ => None,
        })
        .collect();
    v.sort();
    v
}

#[test]
fn axum_routes() {
    let g = chart(&[
        (
            "src/main.rs",
            r#"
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
"#,
        ),
        (
            "src/users.rs",
            r#"
use axum::{Router, routing::{get, post}};
pub fn router() -> Router {
    Router::new().route("/users", get(list).post(self::create)).route("/users/{id}", axum::routing::delete(gone))
}
async fn list() {} async fn create() {} async fn gone() {}
"#,
        ),
        ("src/auth.rs", "pub async fn check() { verify(); }\nfn verify() {}\n"),
    ]);
    assert_eq!(
        endpoints(&g),
        ["ANY /dev", "DELETE /api/users/{id}", "GET /api/users", "GET /health", "POST /api/users"]
    );
    assert_eq!(calls(&g, "GET /api/users"), ["auth::check"]);
    assert_eq!(calls(&g, "GET /health"), Vec::<String>::new());
}

#[test]
fn actix_routes() {
    let g = one(r#"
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
"#);
    assert_eq!(
        endpoints(&g),
        [
            "DELETE /api/y", "GET /api/named", "GET /hello", "GET /r/{id}", "POST /api/named",
            "POST /api/x", "PUT /r/{id}",
        ]
    );
    assert_eq!(calls(&g, "DELETE /api/y"), ["guard"]);
}

#[test]
fn rocket_route_lists() {
    let g = one(r#"
mod a { pub fn routes() -> Vec<rocket::Route> { let mut r = routes![one]; r.append(&mut super::b::routes()); r }
  #[get("/one")] pub fn one() {} }
mod b { pub fn routes() -> Vec<rocket::Route> { routes![two] } #[get("/two")] pub fn two() {} }
#[launch] fn rocket() -> _ { let i = rocket::build().mount([base(), "/v1"].concat(), a::routes()); i.mount("/w", b::routes()) }
"#);
    assert_eq!(endpoints(&g), ["GET /v1/one", "GET /v1/two", "GET /w/two"]);
}

#[test]
fn extractors_and_traits() {
    let g = one(r#"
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
"#);
    assert_eq!(
        calls(&g, "GET /"),
        ["Auth::from_request_parts", "Item::touch", "~Mem::get", "~Pg::get"]
    );
    assert_eq!(calls(&g, "POST /"), ["Item::touch", "Pg::get"]);
    let contract = |from: &str| {
        g.nodes
            .iter()
            .filter(|n| name(&g, &n.id) == from)
            .find_map(|n| match &n.kind {
                Kind::Endpoint { contract: c, .. } => Some((
                    c.request.iter().map(|p| format!("{} {}", p.name, p.ty.text)).collect::<Vec<_>>(),
                    c.response.iter().map(|t| t.text.clone()).collect::<Vec<_>>(),
                )),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(contract("GET /"), (vec!["id i32".into()], vec!["Vec<Item>".into()]));
    assert_eq!(contract("POST /"), (vec!["body In".into()], vec!["Item".into()]));
}

#[test]
fn code_inside_macros() {
    let g = one(r#"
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
"#);
    assert_eq!(calls(&g, "GET /"), ["five", "four", "one", "seven", "six", "three", "two"]);
    // positions still point at the real file
    let e = g.edges.iter().find(|e| e.target.ends_with("::six")).unwrap();
    assert_eq!((e.sites[0].line, e.sites[0].text.as_str()), (9, "six()"));
}

#[test]
fn sqlx_diesel_and_redis() {
    let g = chart(&[
        ("queries/all.sql", "SELECT * FROM from_file"),
        ("src/schema.rs", "diesel::table! { posts (id) { id -> Int4, } }\ndiesel::table! { use x::*; tags (id) { id -> Int4, } }\n"),
        (
            "src/main.rs",
            r#"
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
"#,
        ),
    ]);
    assert_eq!(
        databases(&g),
        [
            "PostgreSQL: by_const, by_macro:w, from_file, posts:w, tags:w",
            "Redis: key, user:{id}:w",
        ]
    );
}

#[test]
fn sea_orm_mongo_and_http() {
    let g = chart(&[
        (
            "src/cake.rs",
            "use sea_orm::entity::prelude::*;\n#[derive(DeriveEntityModel)]\n#[sea_orm(table_name = \"cakes\")]\npub struct Model { pub id: i32 }\npub enum Relation {}\nimpl Entity { pub fn recent() -> Select<Self> { todo!() } }\n",
        ),
        ("src/prelude.rs", "pub use super::fruit::Entity as Fruit;\n"),
        ("src/fruit.rs", "#[sea_orm(table_name = \"fruits\")]\npub struct Model { pub id: i32 }\n"),
        (
            "src/main.rs",
            r#"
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
"#,
        ),
    ]);
    assert_eq!(databases(&g), ["MongoDB: books", "PostgreSQL: cakes:w, fruits"]);
    assert_eq!(calls(&g, "GET /"), ["Entity::recent"]);
    let mut v: Vec<String> = g
        .edges
        .iter()
        .flat_map(|e| &e.requests)
        .map(|r| format!("{} {}", r.method, r.url))
        .collect();
    v.sort();
    assert_eq!(v, ["GET https://y.com", "POST https://x.com/1"]);
}

#[test]
fn survives_hostile_code() {
    let g = one(r#"
use crate::a::b; use self::b; use super::super::x; pub use y::*; mod y { pub use super::*; }
type A = B; type B = A;
struct D<T>(T); impl<T> Deref for D<T> { type Target = D<D<T>>; }
struct E; impl Deref for E { type Target = F; } struct F; impl Deref for F { type Target = E; }
trait M<T> {} fn z<T: M<T>>(t: T) where T: M<T> { t.go().go(); }
const K: &str = K;
fn app() -> Router { let r = app(); Router::new().route("/", get(home)).merge(app()).nest("/x", r) }
async fn home(e: E, d: D<i32>) { e.nope().nope(); d.nope(); z(e); home(e, d); let A { b } = x; loop_macro!(loop_macro!(a)); }
fn broken( {
"#);
    assert_eq!(endpoints(&g), ["GET /"]);
}
