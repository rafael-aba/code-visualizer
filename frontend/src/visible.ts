import type { Block, Link, Report } from "./types";

/** Past this many blocks the chart opens with every API collapsed. */
export const BIG = 250;

export type Index = {
  blocks: Map<string, Block>;
  out: Map<string, Link[]>;
};

export function index(r: Report): Index {
  const blocks = new Map(r.nodes.map((n) => [n.id, n]));
  const out = new Map<string, Link[]>();
  for (const e of r.edges) {
    const list = out.get(e.source);
    if (list) list.push(e);
    else out.set(e.source, [e]);
  }
  return { blocks, out };
}

/** For a large chart: the blocks to start collapsed. All APIs, or for a pull
 *  request everything that does not lead to a change. */
export function folded(r: Report): Set<string> {
  if (r.nodes.length <= BIG) return new Set();
  if (!r.repo.pull) return new Set(r.nodes.filter((n) => n.kind === "endpoint").map((n) => n.id));
  // A database is red if any API anywhere touches it differently, which says
  // nothing about the path that led to it.
  const red = new Set(
    r.nodes.filter((n) => n.change && n.kind !== "database" && n.kind !== "http").map((n) => n.id),
  );
  const callers = new Map<string, string[]>();
  const leads = new Set<string>();
  for (const e of r.edges) {
    callers.set(e.target, [...(callers.get(e.target) ?? []), e.source]);
    if (e.change || red.has(e.target)) leads.add(e.source);
  }
  const queue = [...leads];
  for (let i = 0; i < queue.length; i++) {
    for (const c of callers.get(queue[i]) ?? []) {
      if (!leads.has(c)) {
        leads.add(c);
        queue.push(c);
      }
    }
  }
  return new Set(r.nodes.filter((n) => !leads.has(n.id)).map((n) => n.id));
}

/** What is on the chart: everything reachable from the chosen APIs without
 *  going through a collapsed block. No choice means all of them. */
export function visible(
  r: Report,
  ix: Index,
  chosen: ReadonlySet<string>,
  collapsed: ReadonlySet<string>,
): { blocks: Block[]; links: Link[] } {
  const queue = r.nodes
    .filter((n) => n.kind === "endpoint" && (chosen.size === 0 || chosen.has(n.id)))
    .map((n) => n.id);
  const seen = new Set(queue);
  const links: Link[] = [];
  for (let i = 0; i < queue.length; i++) {
    if (collapsed.has(queue[i])) continue;
    for (const e of ix.out.get(queue[i]) ?? []) {
      links.push(e);
      if (!seen.has(e.target)) {
        seen.add(e.target);
        queue.push(e.target);
      }
    }
  }
  return { blocks: r.nodes.filter((n) => seen.has(n.id)), links };
}
