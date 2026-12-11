use crate::graph::{self, EdgeKind, Graph, Kind};

const WEB: (&str, &str) = ("Api/Api.csproj", "<Project Sdk=\"Microsoft.NET.Sdk.Web\"></Project>");

fn chart(files: &[(&str, &str)]) -> Graph {
    let mut all = vec![WEB];
    all.extend(files);
    graph::build(&crate::testing::read(&all).1)
}

fn one(src: &str) -> Graph {
    chart(&[("Api/All.cs", src)])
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
fn routes() {
    let g = one(r#"
namespace A;
public static class Paths { public const string Users = "api/users"; }
[ApiController, Route(Paths.Users)]
public class UsersController : ControllerBase {
    [HttpGet] public int All() => 1;
    [HttpGet("{id:int}")] [HttpHead("{id:int}")] public int One(int id) => 1;
    [HttpPost("/absolute")] public int Abs() => 1;
    [Route("[action]/x"), HttpPut] public int DoItAsync() => 1;
    [Route("any")] public int Any() => 1;
    [NonAction] [HttpGet("no")] public int No() => 1;
    [HttpGet("private")] private int Hidden() => 1;
    public int Helper() => 1;
}
[Route("api/v1/[controller]")]
public abstract class Base : ControllerBase {
    [HttpGet("shared")] public int Shared() => 1;
}
public class OrderController : Base { [HttpDelete] public int Del() => 1; }
public class NotAController { [HttpGet("nope")] public int X() => 1; }
"#);
    assert_eq!(
        endpoints(&g),
        [
            "ANY /api/users/any",
            "DELETE /api/v1/Order",
            "GET /api/users",
            "GET /api/users/{id}",
            "GET /api/v1/Order/shared",
            "HEAD /api/users/{id}",
            "POST /absolute",
            "PUT /api/users/DoIt/x",
        ]
    );
}

const SERVICE: &str = r#"
public interface IRepo { void Load(int id); void Load(string name); }
public class SqlRepo : IRepo { public void Load(int id) { Leaf.Go(); } public void Load(string name) { } }
public class MemRepo : IRepo { public void Load(int id) { } public void Load(string name) { } }
public static class Leaf { public static void Go() { } }
[Route("x")]
public class XController : ControllerBase {
    private readonly IRepo _repo;
    public XController(IRepo repo) { _repo = repo; }
    [HttpGet] public void Get(int id) { _repo?.Load(id); }
}
"#;

#[test]
fn dependency_injection_says_which_implementation() {
    assert_eq!(calls(&one(SERVICE), "GET /x"), ["~MemRepo.Load", "~SqlRepo.Load"]);
    let wired = format!("{SERVICE}\npublic static class S {{ public static void A(IServiceCollection s) {{ s.AddScoped<IRepo, SqlRepo>(); }} }}");
    let g = one(&wired);
    assert_eq!(calls(&g, "GET /x"), ["SqlRepo.Load"]);
    // the int overload, which is the one that calls on
    assert_eq!(calls(&g, "SqlRepo.Load"), ["Leaf.Go"]);
}

#[test]
fn overloads_in_a_base_class() {
    let g = one(r#"
public abstract class Base<T> { public virtual Task<T> Get(int id) { Leaf.Go(); return null; } }
public static class Leaf { public static void Go() { } }
public class Item { }
public class Repo : Base<Item> { public async Task<Item> Get(int id, int user) { return await Get(id); } }
[Route("x")]
public class XController(Repo repo) : ControllerBase { [HttpGet] public void A() { repo.Get(1, 2); } }
"#);
    assert_eq!(calls(&g, "GET /x"), ["Repo.Get"]);
    assert_eq!(calls(&g, "Repo.Get"), ["Base.Get"]);
}

#[test]
fn mediator_messages_reach_their_handlers() {
    let g = one(r#"
public record GetUser(int Id) : IRequest<User>;
public class User { public string Name { get; set; } public void Touch() { } }
public class GetUserHandler : IRequestHandler<GetUser, User> {
    public Task<User> Handle(GetUser request, CancellationToken ct) { return null; }
}
public interface ICommand<T> { }
public interface ICommandHandler<C, T> where C : ICommand<T> { Task<T> Handle(C c); }
public class Make : ICommand<int> { }
public class MakeHandler : ICommandHandler<Make, int> { public async Task<int> Handle(Make c) { return 1; } }
public interface IModule { Task<T> Run<T>(ICommand<T> c); }
public class Module : IModule { public Task<T> Run<T>(ICommand<T> c) { return null; } }
[Route("u")]
public class UController(IMediator mediator, IModule module) : ControllerBase {
    [HttpGet("{id}")] public async Task<IActionResult> Get(int id) {
        var u = await mediator.Send(new GetUser(id));
        u.Touch();
        return Ok(u);
    }
    [HttpPost] public Task Post([FromBody] Make make) => module.Run(make);
}
"#);
    assert_eq!(calls(&g, "GET /u/{id}"), ["GetUserHandler.Handle", "User.Touch"]);
    assert_eq!(calls(&g, "POST /u"), ["MakeHandler.Handle", "Module.Run"]);
}

#[test]
fn filters_middleware_and_trivial_members() {
    let g = one(r#"
public class Audit : ActionFilterAttribute { public override void OnActionExecuting(ActionExecutingContext c) { Log.Write(); } public override void OnActionExecuted(ActionExecutedContext c) { } }
public class Timing { public async Task InvokeAsync(HttpContext c) { Log.Write(); } }
public static class Log { public static void Write() { } }
public class Start { public void C(IApplicationBuilder app) { app.UseMiddleware<Timing>(); } }
public class Dto {
    public Dto(string a) { A = a; }
    public string A { get; set; }
    public string Upper => A + "!";
    public string Loud { get { return Log2(); } }
    private string Log2() { Log.Write(); return A; }
}
[Audit] [Route("x")]
public class XController : ControllerBase {
    [HttpGet] public string Get() { var d = new Dto("a"); return d.Upper + d.Loud; }
}
"#);
    assert_eq!(calls(&g, "GET /x"), ["Audit.OnActionExecuting", "Dto.Loud", "Timing.InvokeAsync"]);
}

#[test]
fn entity_framework() {
    let g = one(r#"
public class Shop : DbContext {
    public DbSet<Order> Orders { get; set; }
    public DbSet<Person> People => Set<Person>();
    protected override void OnModelCreating(ModelBuilder b) { b.Entity<Line>(e => { e.ToTable("order_lines"); }); }
}
public class Order { public int Id { get; set; } public List<Line> Lines { get; set; } public Person Buyer { get; set; } }
public class Line { public Product Product { get; set; } }
[Table("products")] public class Product { }
public class Person { }
public interface IRepo<T> { Task<T> Find(int id); }
public class Repo<T> : IRepo<T> where T : class {
    protected readonly Shop _db;
    public Repo(Shop db) { _db = db; }
    public async Task<T> Find(int id) => await _db.Set<T>().FindAsync(id);
}
[Route("x")]
public class XController(Shop db, IRepo<Person> people) : ControllerBase {
    [HttpGet] public async Task<Order> Get() {
        var q = from o in db.Orders where o.Id == 1 select o;
        return await db.Orders.Include(o => o.Lines).ThenInclude(l => l.Product).FirstAsync();
    }
    [HttpPost] public void Post(Order o) { db.Add(o); people.Find(1); db.SaveChanges(); }
    [HttpDelete] public void Del() { db.Orders.Where(o => o.Id > 1).ExecuteDeleteAsync(); }
}
public static class S { static void A(DbContextOptionsBuilder o) { o.UseNpgsql("x"); } }
"#);
    assert_eq!(databases(&g), ["PostgreSQL: Orders:w, People, order_lines, products"]);
    assert_eq!(calls(&g, "POST /x"), ["Repo.Find"]);
}

#[test]
fn dapper_ado_and_procedures() {
    let g = chart(&[
        (
            "Api/All.cs",
            r#"
[Route("x")]
public class XController : ControllerBase {
    private const string Sql = "SELECT * FROM [dbo].[Users]";
    [HttpGet] public async Task Get() {
        using var c = new SqlConnection("x");
        await c.QueryAsync<int>(Sql);
        await c.ExecuteAsync($"DELETE FROM Logs WHERE id = {1}");
        await c.QueryAsync<int>("[dbo].[User_Touch]", new { }, commandType: CommandType.StoredProcedure);
        var cmd = new SqlCommand("UPDATE Ado SET a = 1", c);
        Run(c, "SELECT * FROM Passed");
        using var pg = new NpgsqlConnection("x");
        pg.Query<int>("""SELECT * FROM pg_side""");
    }
    private void Run(IDbConnection c, string sql) { c.Query<int>(sql); }
}
"#,
        ),
        ("Sql/User_Touch.sql", "CREATE PROCEDURE [dbo].[User_Touch] AS BEGIN UPDATE U SET x = 1 FROM [dbo].[Touched] U END"),
    ]);
    assert_eq!(
        databases(&g),
        ["PostgreSQL: pg_side", "SQL Server: Ado:w, Logs:w, Touched:w, Users"]
    );
}

#[test]
fn mongo_and_http() {
    let g = one(r#"
public class Book { }
public class Ctx {
    private readonly IMongoCollection<Book> _books;
    public Ctx(IMongoDatabase db) { _books = db.GetCollection<Book>("books"); }
    public Task All() => _books.Find(b => true).ToListAsync();
    public Task Put(Book b) => _books.InsertOneAsync(b);
}
public class Client { private readonly HttpClient _http; public Client(HttpClient http) { _http = http; }
    public async Task Go(int id) {
        await _http.GetAsync($"items/{id}");
        await _http.PostAsJsonAsync("https://abs.com/x", 1);
        var m = new HttpRequestMessage(HttpMethod.Delete, "https://del.com/y");
        Request.Headers.Get("x");
    } }
public static class S { static void A(IServiceCollection s) { s.AddHttpClient<Client>(c => { c.BaseAddress = new Uri("https://base.com/"); }); } }
[Route("x")]
public class XController(Ctx ctx, Client client) : ControllerBase {
    [HttpGet] public void Get() { ctx.All(); ctx.Put(null); client.Go(1); }
}
"#);
    assert_eq!(databases(&g), ["MongoDB: books:w"]);
    let mut v: Vec<String> = g
        .edges
        .iter()
        .flat_map(|e| &e.requests)
        .map(|r| format!("{} {}", r.method, r.url))
        .collect();
    v.sort();
    assert_eq!(
        v,
        ["DELETE https://del.com/y", "GET https://base.com/items/{id}", "POST https://abs.com/x"]
    );
}

#[test]
fn contracts() {
    let g = one(r#"
public enum Color { Red = 1, Blue }
public class In { public Color C { get; set; } }
public record Out(string Name);
public class Svc { public List<Out> All() => null; }
[Route("x")]
public class XController(Svc svc) : ControllerBase {
    [HttpPost] public async Task<ActionResult<Out>> Post([FromBody] In model, CancellationToken ct, [FromServices] Svc s) => null;
    [HttpGet] public IActionResult Get(int page = 1) { var all = svc.All(); return Ok(all); }
    [HttpPut] [ProducesResponseType(typeof(Out), 200)] public IActionResult Put() => NoContent();
}
"#);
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
    assert_eq!(contract("POST /x"), (vec!["model In".into()], vec!["Out".into()]));
    assert_eq!(contract("GET /x"), (vec!["page int".into()], vec!["List<Out>".into()]));
    assert_eq!(contract("PUT /x"), (vec![], vec!["Out".into()]));
    assert_eq!(g.models["class:Api/All.cs::Out"].fields[0].name, "Name");
    assert_eq!(g.models["class:Api/All.cs::Color"].fields.len(), 2);
}

#[test]
fn projects_become_services() {
    let web = |refs: &str| {
        format!("<Project Sdk=\"Microsoft.NET.Sdk.Web\"><ItemGroup>{refs}</ItemGroup></Project>")
    };
    let data = web(r#"<ProjectReference Include="..\A.Data\A.Data.csproj" />"#);
    let other = web("");
    let api = |n: &str| {
        format!("[Route(\"{n}\")] public class {n}Controller(Repo{n} r) : ControllerBase {{ [HttpGet] public void Get() {{ r.Go(); }} }}")
    };
    let repo = |n: &str, c: &str| {
        format!("public class Repo{n} {{ public void Go() {{ new {c}(\"\").Query<int>(\"SELECT * FROM T{n}\"); }} }}")
    };
    let files = [
        ("A.Api/A.Api.csproj", data.as_str()),
        ("A.Api/A.cs", &api("A")),
        ("A.Data/A.Data.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\"></Project>"),
        ("A.Data/R.cs", &repo("A", "SqlConnection")),
        ("B.Api/B.Api.csproj", other.as_str()),
        ("B.Api/B.cs", &format!("{}\n{}", api("B"), repo("B", "NpgsqlConnection"))),
        ("A.Tests/T.cs", "[Route(\"t\")] public class TController : ControllerBase { [HttpGet] public void G() {} }"),
    ];
    let g = graph::build(&crate::testing::read(&files).1);
    assert_eq!(endpoints(&g), ["GET /A", "GET /B"]);
    let mut dbs: Vec<(String, String)> = g
        .nodes
        .iter()
        .filter(|n| matches!(n.kind, Kind::Database { .. }))
        .map(|n| (n.service.clone(), n.label.clone()))
        .collect();
    dbs.sort();
    assert_eq!(
        dbs,
        [("A.Api".into(), "SQL Server".into()), ("B.Api".into(), "PostgreSQL".to_string())]
    );
}

#[test]
fn survives_hostile_code() {
    let g = chart(&[("Api/Broken.cs", "public class Y { public void Z( { \n class"), ("Api/All.cs", r#"
using A = A.B; using B = B;
public class C : D { public C Loop() => Loop().Loop(); }
public class D : C { public int P => P; }
public interface I : J { } public interface J : I { void M(); }
public class G<T> : G<G<T>> { public T X; }
[Route("x")] public class XController : ControllerBase {
    I i;
    [HttpGet] public void Get() { new C().Loop().Loop(); i.M(); var x = x; new G<int>().X.Y.Z(); Get(); }
}
"#)]);
    assert_eq!(endpoints(&g), ["GET /x"]);
}
