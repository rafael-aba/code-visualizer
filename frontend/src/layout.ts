import ELK from "elkjs/lib/elk-api.js";
import workerUrl from "elkjs/lib/elk-worker.min.js?url";
import type { ElkNode } from "elkjs/lib/elk-api.js";
import type { Block, Link } from "./types";

const elk = new ELK({ workerFactory: () => new Worker(workerUrl) });

export type Point = { x: number; y: number };
export type Placed = {
  pos: Map<string, Point>;
  /** Route per link. Links into an API block have none: they point back up. */
  routes: Map<string, Point[]>;
  width: number;
  height: number;
};

const CHAR = 7.4;
const clamp = (n: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, n));

export function size(b: Block): { w: number; h: number } {
  switch (b.kind) {
    case "endpoint": {
      const len = Math.max(b.method.length + 1 + b.path.length, b.label.length);
      return { w: clamp(len * CHAR + 56, 170, 380), h: 58 };
    }
    case "function":
      return { w: clamp(b.label.length * CHAR + 40, 130, 340), h: 50 };
    case "class":
      return { w: clamp(b.label.length * CHAR + 40, 110, 320), h: 58 };
    case "http":
      return { w: clamp(b.label.length * CHAR + 84, 150, 340), h: 54 };
    case "database":
      return { w: 128, h: 132 };
  }
}

const LAYER = { endpoint: "0", function: "1", class: "1", http: "1", database: "2" };

export async function layout(blocks: Block[], links: Link[]): Promise<Placed> {
  const kind = new Map(blocks.map((b) => [b.id, b.kind]));
  const routed = links.filter((l) => kind.get(l.target) !== "endpoint" && l.source !== l.target);
  const callers = new Set(routed.map((l) => l.source));
  // All of a block's arrows leave from one point and branch, so each horizontal
  // run belongs to exactly one caller.
  const exit = (id: string) => `${id}#out`;
  const graph: ElkNode = {
    id: "root",
    layoutOptions: {
      "elk.algorithm": "layered",
      "elk.direction": "DOWN",
      "elk.edgeRouting": "ORTHOGONAL",
      // APIs on the first row, databases on the last.
      "elk.partitioning.activate": "true",
      "elk.separateConnectedComponents": "false",
      // Keep the APIs of one controller side by side.
      "elk.layered.crossingMinimization.semiInteractive": "true",
      // The compact placement is slow once there are many arrows.
      "elk.layered.nodePlacement.strategy": routed.length <= 220 ? "NETWORK_SIMPLEX" : "LINEAR_SEGMENTS",
      "elk.layered.thoroughness": blocks.length > 300 ? "2" : "7",
      "elk.spacing.nodeNode": "28",
      "elk.spacing.edgeNode": "10",
      "elk.spacing.edgeEdge": "6",
      "elk.layered.spacing.nodeNodeBetweenLayers": "48",
      "elk.layered.spacing.edgeNodeBetweenLayers": "16",
      "elk.layered.spacing.edgeEdgeBetweenLayers": "7",
    },
    children: blocks.map((b, i) => {
      const { w, h } = size(b);
      return {
        id: b.id,
        width: w,
        height: h,
        ports: callers.has(b.id)
          ? [{ id: exit(b.id), width: 0, height: 0, layoutOptions: { "elk.port.side": "SOUTH" } }]
          : [],
        layoutOptions: {
          "elk.portConstraints": "FIXED_SIDE",
          "elk.partitioning.partition": LAYER[b.kind],
          ...(b.kind === "endpoint" ? { "elk.position": `(${i * 100},0)` } : {}),
        },
      };
    }),
    edges: routed.map((l) => ({ id: l.id, sources: [exit(l.source)], targets: [l.target] })),
  };
  const out = await elk.layout(graph);
  const pos = new Map((out.children ?? []).map((c) => [c.id, { x: c.x ?? 0, y: c.y ?? 0 }]));
  const routes = new Map<string, Point[]>();
  const byId = new Map(blocks.map((b) => [b.id, b]));
  const ends = new Map(routed.map((l) => [l.id, l]));
  for (const e of out.edges ?? []) {
    const s = e.sections?.[0];
    const l = ends.get(e.id);
    const from = l && byId.get(l.source);
    const to = l && byId.get(l.target);
    if (!s || !from || !to) continue;
    const pts = [s.startPoint, ...(s.bendPoints ?? []), s.endPoint];
    routes.set(e.id, meet(pts, from, to, pos));
  }
  return { pos, routes, width: out.width ?? 0, height: out.height ?? 0 };
}

/** How far a block's outline sits inside its box at distance `dx` from the side. */
function inset(b: Block, dx: number, w: number, h: number): number {
  switch (b.kind) {
    case "endpoint": {
      const r = h / 2;
      return dx >= r ? 0 : r - Math.sqrt(r * r - (r - dx) ** 2);
    }
    case "http": {
      const c = h * 0.32;
      return dx >= c ? 0 : ((c - dx) / c) * (h / 2);
    }
    case "database": {
      // the lid of the cylinder: an ellipse 10px in from each side
      const rx = w / 2 - 11;
      const ry = (w - 20) * 0.15;
      const u = Math.min(1, Math.abs(w / 2 - dx) / rx);
      return ry - ry * Math.sqrt(1 - u * u);
    }
    default:
      return 0;
  }
}

/** Makes a route start and end on the blocks' outlines, not their boxes. */
function meet(pts: Point[], from: Block, to: Block, pos: Map<string, Point>): Point[] {
  const gap = (b: Block, p: Point) => {
    const { w, h } = size(b);
    const x = p.x - (pos.get(b.id)?.x ?? 0);
    return inset(b, Math.max(0, Math.min(x, w - x)), w, h);
  };
  const a = pts[0];
  const z = pts[pts.length - 1];
  return [
    { x: a.x, y: a.y - gap(from, a) },
    ...pts.slice(1, -1),
    { x: z.x, y: z.y + gap(to, z) },
  ];
}

/** Where a label sits on a route: right of the arrowhead, the one stretch that
 *  no other arrow from the same block shares. */
export function labelSpot(pts: Point[]): Point {
  const z = pts[pts.length - 1];
  const up = pts[pts.length - 2].y <= z.y ? -1 : 1;
  return { x: z.x + 8, y: z.y + up * 8 };
}

/** Polyline with rounded corners. */
export function path(pts: Point[], r = 7): string {
  let d = `M${pts[0].x},${pts[0].y}`;
  for (let i = 1; i < pts.length - 1; i++) {
    const [a, b, c] = [pts[i - 1], pts[i], pts[i + 1]];
    const la = Math.hypot(b.x - a.x, b.y - a.y);
    const lc = Math.hypot(c.x - b.x, c.y - b.y);
    const k = Math.min(r, la / 2, lc / 2);
    if (k < 0.5) {
      d += `L${b.x},${b.y}`;
      continue;
    }
    const p = { x: b.x - ((b.x - a.x) / la) * k, y: b.y - ((b.y - a.y) / la) * k };
    const q = { x: b.x + ((c.x - b.x) / lc) * k, y: b.y + ((c.y - b.y) / lc) * k };
    d += `L${p.x},${p.y}Q${b.x},${b.y} ${q.x},${q.y}`;
  }
  const z = pts[pts.length - 1];
  return `${d}L${z.x},${z.y}`;
}
