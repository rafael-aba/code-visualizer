import type { Block, Engine } from "./types";
import { LOGOS } from "./logos";

/** Rectangle with a wavy base. */
export function wavy(w: number, h: number): string {
  const a = Math.min(8, h * 0.15);
  const y = h - a;
  return `M0.75,0.75H${w - 0.75}V${y}C${w * 0.75},${y - a * 1.6} ${w * 0.66},${y - a * 1.2} ${w / 2},${y}S${w * 0.25},${y + a * 1.6} 0.75,${y}Z`;
}

function hexagon(w: number, h: number): string {
  const c = h * 0.32;
  return `M${c},0.75H${w - c}L${w - 0.75},${h / 2}L${w - c},${h - 0.75}H${c}L0.75,${h / 2}Z`;
}

export function Cylinder({ w, h, engine }: { w: number; h: number; engine: Engine }) {
  const ry = w * 0.15;
  const logo = LOGOS[engine];
  const s = w * 0.5;
  const top = ry * 2;
  return (
    <svg className="cylinder" width={w} height={h} viewBox={`0 0 ${w} ${h}`} aria-hidden="true">
      <path className="side" d={`M1,${ry}V${h - ry}A${w / 2 - 1},${ry - 1} 0 0 0 ${w - 1},${h - ry}V${ry}`} />
      <ellipse className="lid" cx={w / 2} cy={ry} rx={w / 2 - 1} ry={ry - 1} />
      {logo ? (
        <image href={logo} x={(w - s) / 2} y={top + (h - top - ry - s) / 2 + ry * 0.35} width={s} height={s} />
      ) : (
        <text x={w / 2} y={h * 0.68} textAnchor="middle">?</text>
      )}
    </svg>
  );
}

const Globe = () => (
  <svg className="globe" width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
    <g fill="none" stroke="currentColor" strokeWidth="1.2">
      <circle cx="8" cy="8" r="6.4" />
      <ellipse cx="8" cy="8" rx="2.8" ry="6.4" />
      <path d="M1.6,8H14.4" />
    </g>
  </svg>
);

/** One block as it appears on the chart and in the legend. */
export function Shape({ block: b, w, h }: { block: Block; w: number; h: number }) {
  const box = { width: w, height: h };
  const state = b.change ? ` red ${b.change}` : "";
  const sub = (text: string) => (b.change === "removed" ? "removed" : text);
  switch (b.kind) {
    case "endpoint":
      return (
        <span className={`shape endpoint${state}`} style={box}>
          <span className="name">
            <b>{b.method}</b> {b.path}
          </span>
          <span className="sub">{sub(b.label)}</span>
        </span>
      );
    case "function":
      return (
        <span className={`shape function${state}`} style={box}>
          <span className="name">{b.label}</span>
          <span className="sub">{sub(b.file.split("/").pop() ?? "")}</span>
        </span>
      );
    case "class":
      return (
        <span className={`shape class${state}`} style={box}>
          <svg width={w} height={h} aria-hidden="true">
            <path d={wavy(w, h)} />
          </svg>
          <span className="name">{b.label}</span>
          <span className="sub">{sub(b.classKind)}</span>
        </span>
      );
    case "http":
      return (
        <span className={`shape http${state}`} style={box}>
          <svg width={w} height={h} aria-hidden="true">
            <path d={hexagon(w, h)} />
          </svg>
          <Globe />
          <span className="name">{b.label}</span>
        </span>
      );
    case "database":
      return (
        <span className={`shape database${state}`} style={box}>
          <Cylinder w={w - 20} h={h - 26} engine={b.engine} />
          <span className="name">{b.label}</span>
        </span>
      );
  }
}
