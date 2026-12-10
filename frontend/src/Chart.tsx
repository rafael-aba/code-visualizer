import { createContext, memo, useContext, useEffect, useMemo, useRef, useState } from "react";
import {
  Background, BackgroundVariant, BaseEdge, Controls, Handle, MarkerType, Position, ReactFlow,
  getBezierPath, useNodesInitialized, useReactFlow,
  type Edge, type EdgeProps, type Node, type NodeProps,
} from "@xyflow/react";
import type { Block, Link } from "./types";
import { labelSpot, layout, path, size, type Placed, type Point } from "./layout";
import { Shape } from "./Shapes";

type BlockNode = Node<{ block: Block; children: number; collapsed: boolean; n: number }, "block">;
type LinkEdge = Edge<{ link: Link; points?: Point[]; s: number; t: number }, "link">;

const Toggle = createContext<(id: string) => void>(() => {});

const BlockView = memo(function BlockView({ id, data }: NodeProps<BlockNode>) {
  const toggle = useContext(Toggle);
  const { block, children, collapsed } = data;
  const { w, h } = size(block);
  const title =
    block.kind === "endpoint" ? `${block.method} ${block.path}\n${block.label}` : block.label;
  const change = block.change ? `\n${block.change} by this pull request` : "";
  return (
    <>
      <Handle type="target" position={Position.Top} isConnectable={false} />
      <button type="button" className="block" title={title + change} style={{ width: w, height: h }}>
        <Shape block={block} w={w} h={h} />
      </button>
      {children > 0 && (
        <button
          type="button"
          className="fold"
          aria-expanded={!collapsed}
          aria-label={collapsed ? `Expand ${block.label}` : `Collapse ${block.label}`}
          title={collapsed ? "Show what this calls" : "Hide what this calls"}
          onClick={(e) => {
            e.stopPropagation();
            toggle(id);
          }}
        >
          {collapsed ? `+${children}` : "−"}
        </button>
      )}
      <Handle type="source" position={Position.Bottom} isConnectable={false} />
    </>
  );
});

const LinkView = memo(function LinkView(p: EdgeProps<LinkEdge>) {
  const { link, points, s, t } = p.data!;
  const [bezier, bx, by] = points ? ["", 0, 0] : getBezierPath(p);
  const d = points ? path(points) : bezier;
  const tag = link.change === "removed" && (points ? labelSpot(points) : { x: bx, y: by });
  const state = `${link.certain ? "" : " guess"}${link.change ? ` red ${link.change}` : ""}`;
  return (
    <g className={`link ${link.kind}${state}`} data-s={s} data-t={t} data-id={p.id}>
      <BaseEdge path={d} markerEnd={p.markerEnd} interactionWidth={14} />
      {tag && (
        <text className="removed-tag" x={tag.x} y={tag.y} dominantBaseline="middle">
          removed
        </text>
      )}
    </g>
  );
});

const nodeTypes = { block: BlockView };
const edgeTypes = { link: LinkView };

const RED = "#ff5d57";
const INK: Record<Link["kind"], string> = {
  call: "#8b9bab",
  class: "#3f8780",
  database: "#c3ccd6",
  http: "#8d7bd4",
};

type Props = {
  blocks: Block[];
  links: Link[];
  outDegree: (id: string) => number;
  collapsed: ReadonlySet<string>;
  selected: string | null;
  /** Changes when the view should be re-framed rather than kept in place. */
  frame: string;
  onToggle: (id: string) => void;
  onBlock: (b: Block) => void;
  onLink: (l: Link) => void;
  onClear: () => void;
};

type View = { at: Placed; blocks: Block[]; links: Link[]; frame: string };

export function Chart(props: Props) {
  const { blocks, links, outDegree, collapsed, frame } = props;
  const [placed, setPlaced] = useState<View>();
  const [error, setError] = useState(false);
  const [busy, setBusy] = useState(true);

  useEffect(() => {
    let stale = false;
    setBusy(true);
    setError(false);
    layout(blocks, links)
      .then((at) => {
        if (!stale) setPlaced({ at, blocks, links, frame });
      })
      .catch(() => !stale && setError(true))
      .finally(() => !stale && setBusy(false));
    return () => {
      stale = true;
    };
  }, [blocks, links, frame]);

  const nodes = useMemo<BlockNode[]>(
    () =>
      placed?.blocks.map((block, n) => {
        const { w, h } = size(block);
        return {
          id: block.id,
          type: "block",
          position: placed.at.pos.get(block.id) ?? { x: 0, y: 0 },
          width: w,
          height: h,
          data: { block, n, children: outDegree(block.id), collapsed: collapsed.has(block.id) },
        };
      }) ?? [],
    [placed, outDegree, collapsed],
  );

  const numbers = useMemo(() => new Map(placed?.blocks.map((b, i) => [b.id, i])), [placed]);

  const edges = useMemo<LinkEdge[]>(
    () =>
      // Changes last, so they are drawn on top.
      placed?.links.toSorted((a, b) => Number(!!a.change) - Number(!!b.change)).map((link) => ({
        id: link.id,
        type: "link",
        source: link.source,
        target: link.target,
        data: {
          link,
          points: placed.at.routes.get(link.id),
          s: numbers.get(link.source) ?? -1,
          t: numbers.get(link.target) ?? -1,
        },
        markerEnd: { type: MarkerType.ArrowClosed, color: link.change ? RED : INK[link.kind], width: 15, height: 15 },
      })) ?? [],
    [placed, numbers],
  );

  // Hovering a block lights up its arrows. Done with one stylesheet so a chart
  // with thousands of arrows does not re-render.
  const sheet = useRef<HTMLStyleElement>(null);
  const hover = (n: number | null) => {
    if (!sheet.current) return;
    sheet.current.textContent =
      n === null
        ? ""
        : `.chart .link{opacity:.16}.chart .link[data-s="${n}"],.chart .link[data-t="${n}"]{opacity:1}` +
          `.chart .link[data-s="${n}"] .react-flow__edge-path,.chart .link[data-t="${n}"] .react-flow__edge-path{stroke-width:2.4}`;
  };
  useEffect(() => hover(null), [placed]);

  const many = blocks.length > 150;
  return (
    <Toggle.Provider value={props.onToggle}>
      <div className="chart" aria-busy={busy}>
        <style ref={sheet} />
        {props.selected && (
          <style>{`.chart .link[data-id="${CSS.escape(props.selected)}"] .react-flow__edge-path{stroke:#fff;stroke-width:2.6}.chart .link[data-id="${CSS.escape(props.selected)}"]{opacity:1!important}`}</style>
        )}
        <ReactFlow
          nodes={nodes}
          edges={edges}
          nodeTypes={nodeTypes}
          edgeTypes={edgeTypes}
          className="dark"
          nodesDraggable={false}
          nodesConnectable={false}
          nodesFocusable={false}
          edgesFocusable={false}
          onlyRenderVisibleElements={many}
          minZoom={0.04}
          maxZoom={2}
          onNodeClick={(_, n) => props.onBlock(n.data.block)}
          onEdgeClick={(_, e) => e.data && props.onLink(e.data.link)}
          onPaneClick={props.onClear}
          onNodeMouseEnter={(_, n) => hover(n.data.n)}
          onNodeMouseLeave={() => hover(null)}
          proOptions={{ hideAttribution: false }}
        >
          <Background variant={BackgroundVariant.Dots} gap={24} size={1} color="#222c37" />
          <Controls showInteractive={false} position="bottom-right" />
          {placed && <Framer {...placed} />}
        </ReactFlow>
        {busy && <div className="note">Arranging {blocks.length} blocks…</div>}
        {error && (
          <div className="note" role="alert">
            This chart is too large to arrange. Pick fewer APIs in the list on the left.
          </div>
        )}
      </div>
    </Toggle.Provider>
  );
}

/** Frames the chart when it is new; leaves the view alone when blocks fold. */
function Framer({ at, blocks, links, frame }: View) {
  const flow = useReactFlow();
  const ready = useNodesInitialized();
  const last = useRef("");
  useEffect(() => {
    if (last.current === frame) return;
    const pane = document.querySelector(".chart")?.getBoundingClientRect();
    if (!pane || !at.width) return;
    last.current = frame;
    const fit = Math.min((pane.width - 60) / at.width, (pane.height - 80) / at.height);
    const zoom = Math.max(0.6, Math.min(1, fit));
    const fits = at.width * zoom < pane.width;
    let x = fits ? (pane.width - at.width * zoom) / 2 : 30;
    let y = 40;
    if (fit < zoom) {
      // Too big to read as a whole. Start at the top left, where the APIs are,
      // or for a pull request at the topmost, leftmost thing it changed.
      const red = new Set(links.filter((l) => l.change).map((l) => l.source));
      const spots = blocks
        .filter((b) => (b.change && b.kind !== "database" && b.kind !== "http") || red.has(b.id))
        .map((b) => ({ ...at.pos.get(b.id)!, w: size(b).w }))
        .sort((p, q) => p.y - q.y || p.x - q.x);
      const first = spots[0];
      if (first) {
        if (!fits) x = Math.min(30, pane.width / 3 - (first.x + first.w / 2) * zoom);
        if (first.y * zoom > pane.height * 0.6) y = pane.height / 3 - first.y * zoom;
      }
    }
    flow.setViewport({ x, y, zoom });
  }, [at, blocks, links, frame, flow, ready]);
  return null;
}
