package csharp_test

import (
	"slices"
	"testing"

	"github.com/rafael-aba/code-visualizer/server/internal/graph"
	. "github.com/rafael-aba/code-visualizer/server/internal/testkit"
)

func chart(t *testing.T, files Files) *graph.Graph {
	t.Helper()
	files["Api/Api.csproj"] = `<Project Sdk="Microsoft.NET.Sdk.Web"></Project>`
	return Chart(t, files)
}

func one(t *testing.T, src string) *graph.Graph {
	t.Helper()
	return chart(t, Files{"Api/All.cs": src})
}

func TestRoutes(t *testing.T) {
	g := one(t, `
namespace A;
public static class Paths { public const string Users = "api/users"; }
[ApiController, Route(Paths.Users)]
public class UsersController : ControllerBase {
    [HttpGet] public int All() => 1;
    [HttpGet("{id:int}")] [HttpHead("{id:int}")] public int One(int id) => 1;
    [HttpPost("/absolute")] public int Abs() => 1;
    [Route("[action]/x"), HttpPut] public int DoItAsync() => 1;
    [Route("any")] public int Any() => 1;
    [AcceptVerbs("get", "POST", Route = "ignored"), Route("verbs")] public int Verbs() => 1;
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
`)
	Same(t, Endpoints(g),
		"ANY /api/users/any",
		"DELETE /api/v1/Order",
		"GET /api/users",
		"GET /api/users/verbs",
		"GET /api/users/{id}",
		"GET /api/v1/Order/shared",
		"HEAD /api/users/{id}",
		"POST /absolute",
		"POST /api/users/verbs",
		"PUT /api/users/DoIt/x")
}

const service = `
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
`

func TestDependencyInjectionSaysWhichImplementation(t *testing.T) {
	Same(t, Calls(one(t, service), "GET /x"), "~MemRepo.Load", "~SqlRepo.Load")
	g := one(t, service+`
public static class S { public static void A(IServiceCollection s) { s.AddScoped<IRepo, SqlRepo>(); } }`)
	Same(t, Calls(g, "GET /x"), "SqlRepo.Load")
	// the int overload, which is the one that calls on
	Same(t, Calls(g, "SqlRepo.Load"), "Leaf.Go")
}

func TestOverloadsInABaseClass(t *testing.T) {
	g := one(t, `
public abstract class Base<T> { public virtual Task<T> Get(int id) { Leaf.Go(); return null; } }
public static class Leaf { public static void Go() { } }
public class Item { }
public class Repo : Base<Item> { public async Task<Item> Get(int id, int user) { return await Get(id); } }
[Route("x")]
public class XController(Repo repo) : ControllerBase { [HttpGet] public void A() { repo.Get(1, 2); } }
`)
	Same(t, Calls(g, "GET /x"), "Repo.Get")
	Same(t, Calls(g, "Repo.Get"), "Base.Get")
}

func TestMediatorMessagesReachTheirHandlers(t *testing.T) {
	g := one(t, `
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
`)
	Same(t, Calls(g, "GET /u/{id}"), "GetUserHandler.Handle", "User.Touch")
	Same(t, Calls(g, "POST /u"), "MakeHandler.Handle", "Module.Run")
}

func TestFiltersMiddlewareAndTrivialMembers(t *testing.T) {
	g := one(t, `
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
`)
	Same(t, Calls(g, "GET /x"), "Audit.OnActionExecuting", "Dto.Loud", "Timing.InvokeAsync")
}

func TestEntityFramework(t *testing.T) {
	g := one(t, `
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
`)
	Same(t, Databases(g), "PostgreSQL: Orders, People, order_lines, products")
	Same(t, Written(g), "Orders")
	Same(t, Calls(g, "POST /x"), "Repo.Find")
}

func TestDapperADOAndProcedures(t *testing.T) {
	g := chart(t, Files{
		"Api/All.cs": `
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
`,
		"Sql/User_Touch.sql": "CREATE PROCEDURE [dbo].[User_Touch] AS BEGIN UPDATE U SET x = 1 FROM [dbo].[Touched] U END",
	})
	Same(t, Databases(g), "PostgreSQL: pg_side", "SQL Server: Ado, Logs, Touched, Users")
	Same(t, Written(g), "Ado", "Logs", "Touched")
}

func TestMongoAndHTTP(t *testing.T) {
	g := one(t, `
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
`)
	Same(t, Databases(g), "MongoDB: books")
	Same(t, Written(g), "books")
	Same(t, Requests(g), "DELETE https://del.com/y", "GET https://base.com/items/{id}", "POST https://abs.com/x")
}

func TestContracts(t *testing.T) {
	g := one(t, `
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
`)
	Same(t, Contract(g, "POST /x"), "model In", "->", "Out")
	Same(t, Contract(g, "GET /x"), "page int", "->", "List<Out>")
	Same(t, Contract(g, "PUT /x"), "->", "Out")
	if f := g.Models["class:Api/All.cs::Out"].Fields; len(f) != 1 || f[0].Name != "Name" {
		t.Errorf("Out has %v", f)
	}
	if f := g.Models["class:Api/All.cs::Color"].Fields; len(f) != 2 {
		t.Errorf("Color has %v", f)
	}
}

func TestProjectsBecomeServices(t *testing.T) {
	api := func(n string) string {
		return `[Route("` + n + `")] public class ` + n + `Controller(Repo` + n + ` r) : ControllerBase { [HttpGet] public void Get() { r.Go(); } }`
	}
	repo := func(n, connection string) string {
		return `public class Repo` + n + ` { public void Go() { new ` + connection + `("").Query<int>("SELECT * FROM T` + n + `"); } }`
	}
	g := Chart(t, Files{
		"A.Api/A.Api.csproj":   `<Project Sdk="Microsoft.NET.Sdk.Web"><ProjectReference Include="..\A.Data\A.Data.csproj" /></Project>`,
		"A.Api/A.cs":           api("A"),
		"A.Data/A.Data.csproj": `<Project Sdk="Microsoft.NET.Sdk"></Project>`,
		"A.Data/R.cs":          repo("A", "SqlConnection"),
		"B.Api/B.Api.csproj":   `<Project Sdk="Microsoft.NET.Sdk.Web"></Project>`,
		"B.Api/B.cs":           api("B") + "\n" + repo("B", "NpgsqlConnection"),
		"A.Tests/T.cs":         `[Route("t")] public class TController : ControllerBase { [HttpGet] public void G() {} }`,
	})
	Same(t, Endpoints(g), "GET /A", "GET /B")
	var found []string
	for _, n := range g.Nodes {
		if n.Database != nil {
			found = append(found, n.Service+": "+n.Label)
		}
	}
	slices.Sort(found)
	Same(t, found, "A.Api: SQL Server", "B.Api: PostgreSQL")
}

func TestAddressesPassedIn(t *testing.T) {
	g := one(t, `
public interface IApi { Task Load(int n, string url); }
public class Api : IApi {
    private readonly HttpClient _http; public Api(HttpClient http) { _http = http; }
    public Task Load(int n, string url) => _http.GetAsync(url);
}
public static class More { public static Task Go(this IApi api, string to) => api.Load(1, $"{to}/c"); }
[Route("x")]
public class XController(IApi api) : ControllerBase {
    [HttpGet] public void Get() {
        api.Load(1, "https://one.com/a");
        api.Load(url: "https://two.com/b", n: 2);
        api.Go("https://three.com");
    }
}
`)
	Same(t, Requests(g), "GET https://one.com/a", "GET https://three.com/c", "GET https://two.com/b")
}

func TestSurvivesHostileCode(t *testing.T) {
	g := chart(t, Files{
		"Api/Broken.cs": "public class Y { public void Z( { \n class",
		"Api/All.cs": "\ufeff" + `
using A = A.B; using B = B;
public class C : D { public C Loop() => Loop().Loop(); }
public class D : C { public int P => P; }
public interface I : J { } public interface J : I { void M(); }
public class G<T> : G<G<T>> { public T X; }
public static class E { public static T Ext<T>(this T x) => x; public static void Two(this int a, int b) {} public static void Two(this int a) {} }
[Route("x")] public class XController : ControllerBase {
    I i;
    [HttpGet] public void Get() { new C().Loop().Loop(); i.M(); var x = x; new G<int>().X.Y.Z(); Get(); 1.Ext().Ext(); 1.Two(); Ok(); }
}
`,
	})
	Same(t, Endpoints(g), "GET /x")
}
