package python_test

import (
	"testing"

	. "github.com/rafael-aba/code-visualizer/server/internal/testkit"
)

func TestRouterPrefixesCompose(t *testing.T) {
	g := Chart(t, Files{
		"app/main.py": `
from fastapi import FastAPI
from app.api import api
from app.config import settings
def create():
    app = FastAPI()
    app.include_router(api, prefix=settings.PREFIX)
    return app
app = create()
@app.get('/ping')
def ping(): pass
`,
		"app/config.py": `
class Settings:
    PREFIX: str = '/v1'
settings = Settings()
`,
		"app/api.py": `
from fastapi import APIRouter
from . import users
api = APIRouter()
api.include_router(users.router, prefix='/users')
`,
		"app/users.py": `
import fastapi
router = fastapi.APIRouter(prefix='/all')
@router.get('')
def listing(): pass
@router.api_route('/{id}', methods=['GET', 'DELETE'])
def one(id: int): pass
`,
		// not part of the service
		"tests/test_x.py": "from fastapi import FastAPI\napp = FastAPI()\n@app.get('/no')\ndef no(): pass\n",
	})
	Same(t, Endpoints(g),
		"DELETE /v1/users/all/{id}", "GET /ping", "GET /v1/users/all", "GET /v1/users/all/{id}")
}

func TestFollowsDependenciesAndServices(t *testing.T) {
	g := Chart(t, Files{
		"main.py": `
from fastapi import FastAPI, Depends
from typing import Annotated
from service import Service, get_service
app = FastAPI()
Dep = Annotated[Service, Depends(get_service)]
@app.post('/a')
def a(s: Dep): s.work()
@app.post('/b')
def b(s: Service = Depends()): s.work()
`,
		"service.py": `
class Service:
    def __init__(self): self.helper = Helper()
    def work(self): self.helper.run_it()
class Helper:
    def run_it(self): leaf()
def leaf(): pass
def get_service() -> 'Service': return Service()
`,
	})
	Same(t, Arrows(g, "a"), "-> Service.work", "-> get_service")
	Has(t, Arrows(g, "b"), "-> Service.work")
	Same(t, Arrows(g, "Service.work"), "-> Helper.run_it")
	Same(t, Arrows(g, "Helper.run_it"), "-> leaf")
}

func TestSeveralImplementationsAreGuesses(t *testing.T) {
	iface := `
from abc import ABC, abstractmethod
class Repo(ABC):
    @abstractmethod
    def load_all(self): ...
class Sql(Repo):
    def load_all(self): return 1
`
	main := `
from fastapi import FastAPI
from repo import Repo
app = FastAPI()
@app.get('/')
def home(r: Repo): r.load_all()
`
	one := Chart(t, Files{"repo.py": iface, "main.py": main})
	Has(t, Arrows(one, "home"), "-> Sql.load_all")

	two := Chart(t, Files{
		"repo.py": iface + "class Mem(Repo):\n    def load_all(self): return 2\n",
		"main.py": main,
	})
	Has(t, Arrows(two, "home"), "~> Sql.load_all", "~> Mem.load_all")
}

func TestFindsEveryKindOfDatabase(t *testing.T) {
	g := Chart(t, Files{
		"requirements.txt": "psycopg2\n",
		"models.py": `
from sqlalchemy.orm import DeclarativeBase, mapped_column
class Base(DeclarativeBase): pass
class User(Base):
    __tablename__ = 'users'
    id = mapped_column()
`,
		"main.py": `
from fastapi import FastAPI, Depends
from sqlalchemy.orm import Session
from sqlalchemy import select, text
from motor.motor_asyncio import AsyncIOMotorClient
import redis, sqlite3, httpx
from models import User
app = FastAPI()
cache = redis.Redis()
mongo = AsyncIOMotorClient('x')['shop']
@app.get('/orm')
def orm(db: Session):
    db.scalars(select(User)).all()
    db.add(User())
@app.get('/sql')
def sql(db: Session):
    q = 'SELECT * FROM orders'
    q += ' JOIN items ON 1=1'
    db.execute(text(q))
@app.get('/raw')
def raw():
    sqlite3.connect('x').execute('DELETE FROM logs')
@app.get('/mongo')
async def docs():
    await mongo['carts'].find_one({})
@app.get('/redis')
def kv(id: int):
    cache.get(f'user:{id}')
@app.get('/http')
async def out():
    async with httpx.AsyncClient() as c:
        await c.post('https://api.example.com/x')
`,
	})
	Same(t, Databases(g),
		"MongoDB: carts", "PostgreSQL: items, orders, users", "Redis: user:{id}", "SQLite: logs")
	Same(t, Arrows(g, "out"), "-> api.example.com")
}

func TestReadingAResponseIsNotARequest(t *testing.T) {
	g := Chart(t, Files{"main.py": `
from fastapi import FastAPI
import aiohttp, requests, redis
app = FastAPI()
cache = redis.Redis()
@app.get('/')
async def home():
    async with aiohttp.ClientSession() as s:
        async with s.get('https://one.com/a') as r:
            d = await r.json()
            r.headers.get('ETag'); d.get('data')
    requests.post('https://two.com').json().get('x')
    cache.hgetall('h').get('field')
`})
	n := 0
	for _, e := range g.Edges {
		n += len(e.Requests)
	}
	if n != 2 {
		t.Errorf("%d requests, not 2", n)
	}
	Same(t, Databases(g), "Redis: h")
}

func TestGenericRepositories(t *testing.T) {
	g := Chart(t, Files{"main.py": `
from fastapi import FastAPI
from typing import Generic, TypeVar, Type
from sqlmodel import SQLModel, Session, select
T = TypeVar('T')
class Item(SQLModel, table=True):
    id: int
class Base(Generic[T]):
    def __init__(self, model: Type[T], db: Session):
        self.model = model
        self.db = db
    def fetch_all(self): return self.db.exec(select(self.model)).all()
class Items(Base[Item]): pass
app = FastAPI()
@app.get('/')
def home(r: Items): r.fetch_all()
`})
	Same(t, Databases(g), "Unknown: item")
}

func TestContractsCarryModels(t *testing.T) {
	g := Chart(t, Files{"main.py": `
from fastapi import FastAPI, BackgroundTasks, Depends
from pydantic import BaseModel
from enum import Enum
class Color(Enum):
    RED = 1
class In(BaseModel):
    name: str
    color: Color
class Out(BaseModel):
    ok: bool
app = FastAPI()
@app.post('/', response_model=Out)
def home(x: In, bg: BackgroundTasks, q: Out = Depends(), z: int = Depends(later)):
    bg.add_task(later, x)
    return make(x)
def make(x: In, n: int = 3) -> list[Out]: return [Out(ok=True)]
def later(x): pass
`})
	Same(t, Arrows(g, "home"), "-> later", "-> make")
	// types are not blocks; an API's own are on its block, minus what FastAPI injects
	for _, n := range g.Nodes {
		if n.Endpoint == nil {
			continue
		}
		var names []string
		for _, p := range n.Request {
			names = append(names, p.Name)
		}
		Same(t, names, "x", "q")
		Same(t, n.Response[0].Models, "class:main.py::Out")
	}
	for _, e := range g.Edges {
		if Label(g, e.Target) != "make" {
			continue
		}
		Same(t, []string{e.Params[0].Name, e.Params[1].Default, e.Returns.Text}, "x", "3", "list[Out]")
		Same(t, e.Params[0].Type.Models, "class:main.py::In")
	}
	// In's fields pull Color in as well
	if g.Models["class:main.py::Color"] == nil {
		t.Error("no Color")
	}
}

func TestAddressesPassedIn(t *testing.T) {
	g := Chart(t, Files{"main.py": `
from fastapi import FastAPI
import requests
app = FastAPI()
class Api:
    def load(self, path, *, base): requests.get(f'{base}/{path}')
@app.get('/')
def home(anything):
    fetch('https://one.com/a')
    fetch(url='https://two.com/b')
    fetch(anything)
    Api().load('c', base='https://three.com')
def fetch(url): requests.post(url)
`})
	Same(t, Requests(g),
		"GET https://three.com/{path}", "POST https://one.com/a", "POST https://two.com/b", "POST {url}")
}

func TestSurvivesHostileCode(t *testing.T) {
	// self-import, inheritance cycle, recursion, syntax errors, empty file
	g := Chart(t, Files{
		"a.py": "from a import x\nfrom b import B\nclass A(B):\n    def go(self): return self.go()\nx = x\n",
		"b.py": "from a import A\nclass B(A): pass\n",
		"main.py": `
from fastapi import FastAPI
from a import A
app = FastAPI()
app.include_router(app)
@app.get('/')
def home(): A().go().go(); home()
def broken(:
  )(
`,
		"empty.py": "",
	})
	Same(t, Endpoints(g), "GET /")
}
