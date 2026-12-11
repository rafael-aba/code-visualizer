import { CHANGED, Fields, Models, Section, sourceUrl } from "./Panel";
import type { EndpointBlock, FunctionBlock, Report, TypeRef } from "./types";

export type TabBlock = EndpointBlock | FunctionBlock;

export const tabTitle = (b: TabBlock) => (b.kind === "endpoint" ? `${b.method} ${b.path}` : b.label);

/** Placeholder until this block's own chart is designed. */
export function BlockTab({ block, report }: { block: TabBlock; report: Report }) {
  return (
    <div className="blocktab">
      <p className="tag">{block.kind === "endpoint" ? "API" : "Function"}</p>
      <h1>{tabTitle(block)}</h1>
      {block.kind === "endpoint" && <p>Handled by <code>{block.label}</code></p>}
      <a className="at" href={sourceUrl(report, block.file, block.line, block.change)} target="_blank" rel="noreferrer">
        {block.file}, lines {block.line} to {block.endLine}
      </a>
      {block.change && <p className="red">{CHANGED[block.change]}</p>}
      {block.kind === "endpoint" && <Contract block={block} report={report} />}
      <p className="soon">This block's own chart is coming soon.</p>
    </div>
  );
}

/** No arrow points into an API, so what it receives and returns is shown here. */
function Contract({ block, report }: { block: EndpointBlock; report: Report }) {
  const { request, response, before } = block;
  const types = [...request.map((p) => p.type), ...response];
  return (
    <>
      <Section title="Receives">
        {request.length > 0 || before?.request.length ? (
          <Fields fields={request} before={before?.request} />
        ) : (
          <p className="none">Nothing found in the code.</p>
        )}
      </Section>
      <Section title="Returns">
        {response.length > 0 || before?.response.length ? (
          <Types now={response} before={before?.response} />
        ) : (
          <p className="none">Nothing found in the code.</p>
        )}
      </Section>
      <Models ctx={{ report }} types={types} />
    </>
  );
}

function Types({ now, before }: { now: TypeRef[]; before?: TypeRef[] }) {
  const was = new Set(before?.map((t) => t.text));
  const is = new Set(now.map((t) => t.text));
  const gone = before?.filter((t) => !is.has(t.text)) ?? [];
  return (
    <ul className="rows">
      {gone.map((t) => (
        <li key={t.text} className="red"><del><code>{t.text}</code></del></li>
      ))}
      {now.map((t) => (
        <li key={t.text} className={before && !was.has(t.text) ? "red" : undefined}><code>{t.text}</code></li>
      ))}
    </ul>
  );
}
