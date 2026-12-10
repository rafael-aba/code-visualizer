import { useMemo, useState } from "react";
import type { EndpointBlock } from "./types";

type Props = {
  endpoints: EndpointBlock[];
  chosen: ReadonlySet<string>;
  onChoose: (next: Set<string>) => void;
};

export function Sidebar({ endpoints, chosen, onChoose }: Props) {
  const [q, setQ] = useState("");
  const services = useMemo(() => {
    const needle = q.trim().toLowerCase();
    const out = new Map<string, Map<string, EndpointBlock[]>>();
    for (const e of endpoints) {
      const text = `${e.method} ${e.path} ${e.label} ${e.file}`.toLowerCase();
      if (needle && !needle.split(/\s+/).every((w) => text.includes(w))) continue;
      const files = out.get(e.service) ?? new Map<string, EndpointBlock[]>();
      files.set(e.file, [...(files.get(e.file) ?? []), e]);
      out.set(e.service, files);
    }
    return [...out];
  }, [endpoints, q]);

  const toggle = (ids: string[]) => {
    const next = new Set(chosen);
    const all = ids.every((i) => next.has(i));
    ids.forEach((i) => (all ? next.delete(i) : next.add(i)));
    onChoose(next);
  };

  return (
    <nav className="sidebar" aria-label="APIs">
      <div className="search">
        <input
          type="search"
          placeholder={`Search ${endpoints.length} APIs`}
          aria-label="Search APIs"
          value={q}
          onChange={(e) => setQ(e.target.value)}
        />
        <div className="state">
          {chosen.size === 0 ? (
            <span>All shown. Click to show only some.</span>
          ) : (
            <>
              <span>{chosen.size} of {endpoints.length} shown</span>
              <button type="button" onClick={() => onChoose(new Set())}>Show all</button>
            </>
          )}
        </div>
      </div>
      <div className="list">
        {services.length === 0 && <p className="none">No API matches “{q}”.</p>}
        {services.map(([service, files]) => (
          <div key={service}>
            {services.length > 1 && <h2>{service}</h2>}
            {[...files].map(([file, eps]) => (
              <div key={file} className="group">
                <button type="button" className="file" title={file} onClick={() => toggle(eps.map((e) => e.id))}>
                  {file.split("/").slice(-2).join("/")}
                </button>
                {eps.map((e) => (
                  <button
                    key={e.id}
                    type="button"
                    className={`api${e.change ? ` red ${e.change}` : ""}`}
                    aria-pressed={chosen.has(e.id)}
                    title={`${e.method} ${e.path}\n${e.label}`}
                    onClick={() => toggle([e.id])}
                  >
                    <b>{e.method}</b>
                    <span>{e.path}</span>
                  </button>
                ))}
              </div>
            ))}
          </div>
        ))}
      </div>
    </nav>
  );
}
