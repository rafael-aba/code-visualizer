use crate::graph::{self, Graph, Kind};

fn chart(files: &[(&str, &str)]) -> Graph {
    graph::build(&crate::testing::read(files).1)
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

/// Outgoing arrows of the block labelled `from`: `-> x`, or `~> x` for a guess.
fn arrows(g: &Graph, from: &str) -> Vec<String> {
    let label = |id: &str| g.nodes.iter().find(|n| n.id == id).unwrap().label.clone();
    let mut v: Vec<String> = g
        .edges
        .iter()
        .filter(|e| label(&e.source) == from)
        .map(|e| format!("{} {}", if e.certain { "->" } else { "~>" }, label(&e.target)))
        .collect();
    v.sort();
    v
}

/// `Engine: table, table` for every database on the chart.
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
fn router_prefixes_compose() {
    let g = chart(&[
        (
            "app/main.py",
            "from fastapi import FastAPI\nfrom app.api import api\nfrom app.config import settings\n\
             def create():\n    app = FastAPI()\n    app.include_router(api, prefix=settings.PREFIX)\n    return app\n\
             app = create()\n@app.get('/ping')\ndef ping(): pass\n",
        ),
        ("app/config.py", "class Settings:\n    PREFIX: str = '/v1'\nsettings = Settings()\n"),
        (
            "app/api.py",
            "from fastapi import APIRouter\nfrom . import users\napi = APIRouter()\n\
             api.include_router(users.router, prefix='/users')\n",
        ),
        (
            "app/users.py",
            "import fastapi\nrouter = fastapi.APIRouter(prefix='/all')\n\
             @router.get('')\ndef listing(): pass\n\
             @router.api_route('/{id}', methods=['GET', 'DELETE'])\ndef one(id: int): pass\n",
        ),
        // not part of the service
        ("tests/test_x.py", "from fastapi import FastAPI\napp = FastAPI()\n@app.get('/no')\ndef no(): pass\n"),
    ]);
    assert_eq!(
        endpoints(&g),
        [
            "DELETE /v1/users/all/{id}",
            "GET /ping",
            "GET /v1/users/all",
            "GET /v1/users/all/{id}"
        ]
    );
}

#[test]
fn follows_dependencies_and_services() {
    let g = chart(&[
        (
            "main.py",
            "from fastapi import FastAPI, Depends\nfrom typing import Annotated\nfrom service import Service, get_service\n\
             app = FastAPI()\nDep = Annotated[Service, Depends(get_service)]\n\
             @app.post('/a')\ndef a(s: Dep): s.work()\n\
             @app.post('/b')\ndef b(s: Service = Depends()): s.work()\n",
        ),
        (
            "service.py",
            "class Service:\n    def __init__(self): self.helper = Helper()\n    def work(self): self.helper.run_it()\n\
             class Helper:\n    def run_it(self): leaf()\n\
             def leaf(): pass\ndef get_service() -> 'Service': return Service()\n",
        ),
    ]);
    assert_eq!(arrows(&g, "a"), ["-> Service.work", "-> get_service"]);
    assert!(arrows(&g, "b").contains(&"-> Service.work".to_string()));
    assert_eq!(arrows(&g, "Service.work"), ["-> Helper.run_it"]);
    assert_eq!(arrows(&g, "Helper.run_it"), ["-> leaf"]);
}

#[test]
fn several_implementations_are_guesses() {
    let iface = "from abc import ABC, abstractmethod\nclass Repo(ABC):\n    @abstractmethod\n    def load_all(self): ...\n\
                 class Sql(Repo):\n    def load_all(self): return 1\n";
    let main = "from fastapi import FastAPI\nfrom repo import Repo\napp = FastAPI()\n\
                @app.get('/')\ndef home(r: Repo): r.load_all()\n";
    let one = chart(&[("repo.py", iface), ("main.py", main)]);
    assert!(arrows(&one, "home").contains(&"-> Sql.load_all".to_string()));

    let two = format!("{iface}class Mem(Repo):\n    def load_all(self): return 2\n");
    let two = chart(&[("repo.py", &two), ("main.py", main)]);
    let a = arrows(&two, "home");
    assert!(a.contains(&"~> Sql.load_all".to_string()) && a.contains(&"~> Mem.load_all".to_string()), "{a:?}");
}

#[test]
fn finds_every_kind_of_database() {
    let g = chart(&[
        ("requirements.txt", "psycopg2\n"),
        (
            "models.py",
            "from sqlalchemy.orm import DeclarativeBase, mapped_column\nclass Base(DeclarativeBase): pass\n\
             class User(Base):\n    __tablename__ = 'users'\n    id = mapped_column()\n",
        ),
        (
            "main.py",
            "from fastapi import FastAPI, Depends\nfrom sqlalchemy.orm import Session\nfrom sqlalchemy import select, text\n\
             from motor.motor_asyncio import AsyncIOMotorClient\nimport redis, sqlite3, httpx\nfrom models import User\n\
             app = FastAPI()\ncache = redis.Redis()\nmongo = AsyncIOMotorClient('x')['shop']\n\
             @app.get('/orm')\ndef orm(db: Session):\n    db.scalars(select(User)).all()\n    db.add(User())\n\
             @app.get('/sql')\ndef sql(db: Session):\n    q = 'SELECT * FROM orders'\n    q += ' JOIN items ON 1=1'\n    db.execute(text(q))\n\
             @app.get('/raw')\ndef raw():\n    sqlite3.connect('x').execute('DELETE FROM logs')\n\
             @app.get('/mongo')\nasync def docs():\n    await mongo['carts'].find_one({})\n\
             @app.get('/redis')\ndef kv(id: int):\n    cache.get(f'user:{id}')\n\
             @app.get('/http')\nasync def out():\n    async with httpx.AsyncClient() as c:\n        await c.post('https://api.example.com/x')\n",
        ),
    ]);
    assert_eq!(
        databases(&g),
        ["MongoDB: carts", "PostgreSQL: items, orders, users", "Redis: user:{id}", "SQLite: logs"]
    );
    assert_eq!(arrows(&g, "out"), ["-> api.example.com"]);
}

#[test]
fn reading_a_response_is_not_a_request() {
    let g = chart(&[(
        "main.py",
        "from fastapi import FastAPI\nimport aiohttp, requests, redis\napp = FastAPI()\ncache = redis.Redis()\n\
         @app.get('/')\nasync def home():\n    async with aiohttp.ClientSession() as s:\n        async with s.get('https://one.com/a') as r:\n            d = await r.json()\n            r.headers.get('ETag'); d.get('data')\n\
         \x20   requests.post('https://two.com').json().get('x')\n    cache.hgetall('h').get('field')\n",
    )]);
    let n: usize = g.edges.iter().map(|e| e.requests.len()).sum();
    assert_eq!(n, 2);
    assert_eq!(databases(&g), ["Redis: h"]);
}

#[test]
fn generic_repositories() {
    let g = chart(&[(
        "main.py",
        "from fastapi import FastAPI\nfrom typing import Generic, TypeVar, Type\nfrom sqlmodel import SQLModel, Session, select\n\
         T = TypeVar('T')\nclass Item(SQLModel, table=True):\n    id: int\n\
         class Base(Generic[T]):\n    def __init__(self, model: Type[T], db: Session):\n        self.model = model\n        self.db = db\n\
         \x20   def fetch_all(self): return self.db.exec(select(self.model)).all()\n\
         class Items(Base[Item]): pass\n\
         app = FastAPI()\n@app.get('/')\ndef home(r: Items): r.fetch_all()\n",
    )]);
    assert_eq!(databases(&g), ["Unknown: item"]);
}

#[test]
fn contracts_carry_models() {
    let g = chart(&[(
        "main.py",
        "from fastapi import FastAPI, BackgroundTasks, Depends\nfrom pydantic import BaseModel\nfrom enum import Enum\n\
         class Color(Enum):\n    RED = 1\nclass In(BaseModel):\n    name: str\n    color: Color\nclass Out(BaseModel):\n    ok: bool\n\
         app = FastAPI()\n@app.post('/', response_model=Out)\ndef home(x: In, bg: BackgroundTasks, q: Out = Depends(), z: int = Depends(later)):\n    bg.add_task(later, x)\n    return make(x)\n\
         def make(x: In, n: int = 3) -> list[Out]: return [Out(ok=True)]\ndef later(x): pass\n",
    )]);
    assert_eq!(arrows(&g, "home"), ["-> later", "-> make"]);
    // types are not blocks; an API's own are on its block, minus what FastAPI injects
    let contract = g.nodes.iter().find_map(|n| match &n.kind {
        Kind::Endpoint { contract, .. } => Some(contract.clone()),
        _ => None,
    });
    let contract = contract.unwrap();
    assert_eq!(contract.request.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["x", "q"]);
    assert_eq!(contract.response[0].models, ["class:main.py::Out"]);
    let e = g.edges.iter().find(|e| e.target.ends_with("::make")).unwrap();
    assert_eq!(e.params[0].name, "x");
    assert_eq!(e.params[0].ty.models, ["class:main.py::In"]);
    assert_eq!(e.params[1].default.as_deref(), Some("3"));
    assert_eq!(e.returns.as_ref().unwrap().text, "list[Out]");
    // In's fields pull Color in as well
    assert!(g.models.contains_key("class:main.py::Color"));
}

#[test]
fn survives_hostile_code() {
    // self-import, inheritance cycle, recursion, syntax errors, empty file
    let g = chart(&[
        ("a.py", "from a import x\nfrom b import B\nclass A(B):\n    def go(self): return self.go()\nx = x\n"),
        ("b.py", "from a import A\nclass B(A): pass\n"),
        (
            "main.py",
            "from fastapi import FastAPI\nfrom a import A\napp = FastAPI()\napp.include_router(app)\n\
             @app.get('/')\ndef home(): A().go().go(); home()\ndef broken(:\n  )(\n",
        ),
        ("empty.py", ""),
    ]);
    assert_eq!(endpoints(&g), ["GET /"]);
}
