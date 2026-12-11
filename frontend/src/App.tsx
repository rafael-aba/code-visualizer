import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ReactFlowProvider } from "@xyflow/react";
import { BlockTab, tabTitle, type TabBlock } from "./BlockTab";
import { Chart } from "./Chart";
import { Panel, type Focus } from "./Panel";
import { Shape } from "./Shapes";
import { Sidebar } from "./Sidebar";
import { BIG, folded, index, visible } from "./visible";
import type { Block, EndpointBlock, Report } from "./types";

type State =
  | { at: "start" }
  | { at: "working"; stage: string }
  | { at: "failed"; why: string }
  | { at: "done"; report: Report; url: string };

const STAGES: Record<string, string> = {
  "": "Starting…",
  download: "Downloading the code from GitHub…",
  analyze: "Reading the code and tracing calls…",
};

export function App() {
  const [state, setState] = useState<State>({ at: "start" });
  const [url, setUrl] = useState("");
  const source = useRef<EventSource>(null);

  const run = useCallback((link: string) => {
    source.current?.close();
    setState({ at: "working", stage: "" });
    const es = new EventSource(`/api/analyze?url=${encodeURIComponent(link)}`);
    source.current = es;
    es.addEventListener("stage", (e) => setState({ at: "working", stage: e.data }));
    es.addEventListener("done", (e) => {
      es.close();
      const { repo, graph } = JSON.parse(e.data);
      setState({ at: "done", report: { repo, ...graph }, url: link });
    });
    es.addEventListener("failed", (e) => {
      es.close();
      setState({ at: "failed", why: e.data });
    });
    es.onerror = () => {
      es.close();
      setState({ at: "failed", why: "Lost the connection to the server. Try again." });
    };
  }, []);

  // The link lives in the address bar, so a refresh or a bookmark re-runs it.
  useEffect(() => {
    const load = () => {
      const link = new URLSearchParams(location.search).get("repo") ?? "";
      setUrl(link);
      if (link) run(link);
      else {
        source.current?.close();
        setState({ at: "start" });
      }
    };
    load();
    addEventListener("popstate", load);
    return () => {
      removeEventListener("popstate", load);
      source.current?.close();
    };
  }, [run]);

  const submit = (e: React.FormEvent) => {
    e.preventDefault();
    const link = url.trim();
    if (!link) return;
    const next = `?repo=${encodeURIComponent(link)}`;
    if (next !== location.search) history.pushState(null, "", next);
    run(link);
  };

  const form = (
    <form className="link" onSubmit={submit}>
      <input
        type="text"
        inputMode="url"
        spellCheck={false}
        autoComplete="off"
        placeholder="https://github.com/owner/repo"
        aria-label="GitHub link"
        value={url}
        onChange={(e) => setUrl(e.target.value)}
      />
      <button type="submit" disabled={!url.trim() || state.at === "working"}>Draw chart</button>
    </form>
  );

  if (state.at === "done") {
    return <Workspace key={state.report.repo.commit + state.url} report={state.report} form={form} />;
  }
  return (
    <main className="start">
      <Sample />
      <h1>Code Visualizer</h1>
      <p>Paste a link to a public GitHub repository to see its APIs and everything they call, or a pull request to see what it changes.</p>
      {form}
      <div className="status" role="status">
        {state.at === "working" && <span className="busy">{STAGES[state.stage] ?? STAGES[""]}</span>}
        {state.at === "failed" && <span className="failed">{state.why}</span>}
      </div>
    </main>
  );
}

/** The chart's own vocabulary, as a picture. */
function Sample() {
  const loc = { service: "", file: "users.py", line: 1, endLine: 1 };
  const b: [Block, number, number, number, number][] = [
    [{ ...loc, id: "a", kind: "endpoint", label: "create_user", method: "POST", path: "/users", request: [], response: [] }, 210, 0, 180, 58],
    [{ ...loc, id: "b", kind: "function", label: "check_token" }, 20, 112, 140, 50],
    [{ ...loc, id: "c", kind: "function", label: "UserService.create" }, 213, 112, 174, 50],
    [{ id: "d", service: "", kind: "http", label: "api.mail.com", requests: [] }, 430, 110, 170, 54],
    [{ id: "e", service: "", kind: "database", label: "PostgreSQL", engine: "postgresql", tables: [] }, 236, 212, 128, 132],
  ];
  return (
    <div className="sample" aria-hidden="true">
      <svg width="620" height="344">
        <g className="wires">
          <path d="M300,58V112M300,162V214M270,58V85H90V112M330,58V85H515V110" />
        </g>
      </svg>
      {b.map(([block, x, y, w, h]) => (
        <span key={block.id} style={{ left: x, top: y }}>
          <Shape block={block} w={w} h={h} />
        </span>
      ))}
    </div>
  );
}

function PullSummary({ report }: { report: Report }) {
  const count = (c: string) => report.nodes.filter((n) => n.change === c).length;
  const parts = (["added", "changed", "removed"] as const)
    .map((c) => [c, count(c)] as const)
    .filter(([, n]) => n > 0)
    .map(([c, n]) => `${n} ${c}`);
  const arrows = report.edges.filter((e) => e.change).length;
  return (
    <p className="pull">
      <b>{report.repo.pull?.title}</b>
      {parts.length || arrows ? (
        <span className="red">
          {parts.length > 0 && `Blocks: ${parts.join(", ")}. `}
          {arrows > 0 && `Arrows: ${arrows}.`}
        </span>
      ) : (
        <span>This pull request changes nothing on the chart.</span>
      )}
    </p>
  );
}

function Workspace({ report, form }: { report: Report; form: React.ReactNode }) {
  const ix = useMemo(() => index(report), [report]);
  const endpoints = useMemo(
    () => report.nodes.filter((n): n is EndpointBlock => n.kind === "endpoint"),
    [report],
  );
  const big = report.nodes.length > BIG;
  const [chosen, setChosen] = useState<ReadonlySet<string>>(new Set());
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(
    () => folded(report),
  );
  const [focus, setFocus] = useState<Focus | null>(null);
  const [tabs, setTabs] = useState<TabBlock[]>([]);
  const [tab, setTab] = useState<string | null>(null);

  const shown = useMemo(() => visible(report, ix, chosen, collapsed), [report, ix, chosen, collapsed]);
  const outDegree = useCallback((id: string) => ix.out.get(id)?.length ?? 0, [ix]);

  const choose = (next: Set<string>) => {
    // Picking an API is asking to see what it calls.
    const added = [...next].filter((i) => !chosen.has(i) && collapsed.has(i));
    if (added.length) {
      const c = new Set(collapsed);
      added.forEach((i) => c.delete(i));
      setCollapsed(c);
    }
    setChosen(next);
    setTab(null);
  };

  const toggle = useCallback((id: string) => {
    setCollapsed((c) => {
      const next = new Set(c);
      if (!next.delete(id)) next.add(id);
      return next;
    });
  }, []);

  const openBlock = (b: Block) => {
    if (b.kind === "database") return setFocus({ kind: "database", block: b });
    if (b.kind === "http") return setFocus({ kind: "http", block: b });
    setTabs((t) => (t.some((x) => x.id === b.id) ? t : [...t, b]));
    setTab(b.id);
  };

  const closeTab = (id: string) => {
    setTabs((t) => t.filter((x) => x.id !== id));
    if (tab === id) setTab(null);
  };

  // Details cover what is on the chart now, so the API filter applies to them too.
  const scoped = useMemo<Focus | null>(() => {
    if (!focus || focus.kind === "link") return focus;
    const on = new Set(shown.blocks.map((b) => b.id));
    if (focus.kind === "http") {
      const requests = focus.block.requests.filter((r) => on.has(r.node));
      return { kind: "http", block: { ...focus.block, requests } };
    }
    const tables = focus.block.tables
      .map((t) => ({ ...t, uses: t.uses.filter((u) => on.has(u.node)) }))
      .filter((t) => t.uses.length > 0);
    return { kind: "database", block: { ...focus.block, tables } };
  }, [focus, shown]);

  const { owner, repo, ref, commit, pull } = report.repo;
  const current = tabs.find((t) => t.id === tab);
  return (
    <div className="app">
      <header className="top">
        <a className="home" href="/" aria-label="Start over">Code Visualizer</a>
        <a
          className="repo"
          href={`https://github.com/${owner}/${repo}/${pull ? `pull/${pull.number}` : `tree/${commit}`}`}
          target="_blank"
          rel="noreferrer"
        >
          {owner}/{repo} <span>{pull ? `#${pull.number}` : ref || commit.slice(0, 7)}</span>
        </a>
        {form}
      </header>
      {endpoints.length === 0 ? (
        <div className="empty">
          <h1>No APIs found in {owner}/{repo}</h1>
          <p>Services in Python (FastAPI), Go (net/http, Gin), C# (ASP.NET controllers) and Rust (Axum, Actix, Rocket) can be charted.</p>
        </div>
      ) : (
        <div className="work">
          <Sidebar endpoints={endpoints} chosen={chosen} onChoose={choose} />
          <div className="main">
            <div className="tabs" role="tablist">
              <button type="button" role="tab" aria-selected={!current} onClick={() => setTab(null)}>Chart</button>
              {tabs.map((t) => (
                <span key={t.id} className="tab">
                  <button type="button" role="tab" aria-selected={tab === t.id} title={tabTitle(t)} onClick={() => setTab(t.id)}>
                    {tabTitle(t)}
                  </button>
                  <button type="button" className="icon" aria-label={`Close ${tabTitle(t)}`} onClick={() => closeTab(t.id)}>×</button>
                </span>
              ))}
            </div>
            {pull && !current && <PullSummary report={report} />}
            {/* Kept mounted, so coming back to the chart keeps its place. */}
            <div className="stage" hidden={!!current}>
              <ReactFlowProvider>
                <Chart
                  blocks={shown.blocks}
                  links={shown.links}
                  outDegree={outDegree}
                  collapsed={collapsed}
                  selected={focus?.kind === "link" ? focus.link.id : null}
                  frame={[...chosen].sort().join("|") || "all"}
                  onToggle={toggle}
                  onBlock={openBlock}
                  onLink={(link) => setFocus({ kind: "link", link })}
                  onClear={() => setFocus(null)}
                />
              </ReactFlowProvider>
              {big && chosen.size === 0 && (
                <p className="note hint">
                  {pull
                    ? "This is a large repository, so only what leads to a change starts expanded."
                    : "This is a large repository, so the APIs start collapsed. Pick some on the left, or use + to expand one."}
                </p>
              )}
              {scoped && <Panel report={report} ix={ix} focus={scoped} onClose={() => setFocus(null)} />}
            </div>
            {current && <BlockTab block={current} report={report} />}
          </div>
        </div>
      )}
    </div>
  );
}
