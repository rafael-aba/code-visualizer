import { CHANGED, sourceUrl } from "./Panel";
import type { ClassBlock, EndpointBlock, FunctionBlock, Report } from "./types";

export type TabBlock = EndpointBlock | FunctionBlock | ClassBlock;

export const tabTitle = (b: TabBlock) => (b.kind === "endpoint" ? `${b.method} ${b.path}` : b.label);

const KIND = { endpoint: "API", function: "Function", class: "Class" };

/** Placeholder until this block's own chart is designed. */
export function BlockTab({ block, report }: { block: TabBlock; report: Report }) {
  return (
    <div className="blocktab">
      <p className="tag">{block.kind === "class" ? block.classKind : KIND[block.kind]}</p>
      <h1>{tabTitle(block)}</h1>
      {block.kind === "endpoint" && <p>Handled by <code>{block.label}</code></p>}
      <a className="at" href={sourceUrl(report, block.file, block.line, block.change)} target="_blank" rel="noreferrer">
        {block.file}, lines {block.line} to {block.endLine}
      </a>
      {block.change && <p className="red">{CHANGED[block.change]}</p>}
      <p className="soon">This block's own chart is coming soon.</p>
    </div>
  );
}
