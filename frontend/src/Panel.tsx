import type { ReactNode } from "react";
import type { Index } from "./visible";
import type { Block, Change, DatabaseBlock, Field, HttpBlock, Link, Op, Report, TypeRef } from "./types";

export type Focus =
  | { kind: "link"; link: Link }
  | { kind: "database"; block: DatabaseBlock }
  | { kind: "http"; block: HttpBlock };

type Ctx = { report: Report; ix: Index };

export const CHANGED: Record<Change, string> = {
  added: "Added by this pull request.",
  changed: "Changed by this pull request.",
  removed: "Removed by this pull request.",
};

/** Code a pull request removed is only there in the version before it. */
export function sourceUrl(r: Report, file: string, line: number, change?: Change): string {
  const { owner, repo, pull } = r.repo;
  const commit = change === "removed" && pull ? pull.base : r.repo.commit;
  const path = file.split("/").map(encodeURIComponent).join("/");
  return `https://github.com/${owner}/${repo}/blob/${commit}/${path}#L${line}`;
}

function At(p: { report: Report; file: string; line: number; change?: Change }) {
  const { report, file, line, change } = p;
  return (
    <a className="at" href={sourceUrl(report, file, line, change)} target="_blank" rel="noreferrer">
      {file}:{line}
    </a>
  );
}

const name = (b: Block | undefined) =>
  !b ? "" : b.kind === "endpoint" ? `${b.method} ${b.path}` : b.label;

const mark = (c?: Change) => (c ? `red ${c}` : undefined);

const OPS: Record<Op, string> = { read: "reads", write: "writes", unknown: "uses" };

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section>
      <h3>{title}</h3>
      {children}
    </section>
  );
}

type Row = Field & { default?: string };

const type = (f: Row) => f.type.text + (f.default ? ` = ${f.default}` : "");

/** A list of fields. Given how it looked `before` a pull request, marks what changed. */
function Fields({ fields, before }: { fields: Row[]; before?: Row[] }) {
  const was = new Map(before?.map((f) => [f.name, f]));
  const now = new Set(fields.map((f) => f.name));
  const gone = before?.filter((f) => !now.has(f.name)) ?? [];
  return (
    <dl className="fields">
      {fields.map((f) => {
        const old = was.get(f.name);
        const added = before && !old;
        const edited = old && type(old) !== type(f);
        return (
          <div key={f.name} className={added ? "red" : undefined}>
            <dt>{f.name}</dt>
            <dd>
              {edited && <><del className="red">{type(old) || "no type given"}</del> </>}
              {edited ? (
                <span className="red">{type(f) || "no type given"}</span>
              ) : (
                <>
                  {f.type.text || <i>no type given</i>}
                  {f.default && <span className="def"> = {f.default}</span>}
                </>
              )}
            </dd>
          </div>
        );
      })}
      {gone.map((f) => (
        <div key={f.name} className="red">
          <dt><del>{f.name}</del></dt>
          <dd><del>{type(f) || "no type given"}</del></dd>
        </div>
      ))}
    </dl>
  );
}

/** The models a contract mentions, and the models those mention. */
function Models({ ctx, types, open }: { ctx: Ctx; types: TypeRef[]; open?: boolean }) {
  const ids: string[] = [];
  const add = (t: TypeRef) =>
    t.models.forEach((m) => {
      if (ids.includes(m) || !ctx.report.models[m]) return;
      ids.push(m);
      ctx.report.models[m].fields.forEach((f) => add(f.type));
    });
  types.forEach(add);
  const direct = new Set(types.flatMap((t) => t.models));
  if (ids.length === 0) return null;
  return (
    <Section title={ids.length === 1 ? "Model" : "Models"}>
      {ids.map((id) => {
        const m = ctx.report.models[id];
        const old = ctx.report.modelsBefore?.[id];
        return (
          <details key={id} open={open || direct.has(id) || !!old} className="card">
            <summary>
              <code className={old && "red"}>{m.name}</code> <span className="tag">{m.kind}</span>
            </summary>
            {m.fields.length > 0 || old ? <Fields fields={m.fields} before={old?.fields} /> : <p className="none">No fields.</p>}
            <At report={ctx.report} file={m.file} line={m.line} />
          </details>
        );
      })}
    </Section>
  );
}

function Sites({ ctx, title, link }: { ctx: Ctx; title: string; link: Link }) {
  if (link.sites.length === 0) return null;
  return (
    <Section title={title}>
      <ul className="sites">
        {link.sites.map((s) => (
          <li key={`${s.file}${s.line}${s.text}`}>
            {s.text && <code>{s.text}</code>}
            <At report={ctx.report} file={s.file} line={s.line} change={link.change} />
          </li>
        ))}
      </ul>
    </Section>
  );
}

function LinkPanel({ ctx, link }: { ctx: Ctx; link: Link }) {
  const to = ctx.ix.blocks.get(link.target);
  switch (link.kind) {
    case "call":
      return (
        <>
          {!link.certain && (
            <p className="warn">
              This call is a guess. The code does not say for sure which function it reaches.
            </p>
          )}
          <Section title="Sends">
            {link.params?.length || link.before?.params.length ? (
              <Fields fields={link.params ?? []} before={link.before?.params} />
            ) : (
              <p className="none">Nothing.</p>
            )}
          </Section>
          <Section title="Returns">
            {link.before && (link.before.returns?.text ?? "") !== (link.returns?.text ?? "") ? (
              <p className="type red">
                <del>{link.before.returns?.text || "not declared"}</del> {link.returns?.text || "not declared"}
              </p>
            ) : link.returns?.text ? (
              <p className="type">{link.returns.text}</p>
            ) : (
              <p className="none">The code does not declare a return type.</p>
            )}
          </Section>
          <Models
            ctx={ctx}
            types={[...(link.params ?? []).map((p) => p.type), ...(link.returns ? [link.returns] : [])]}
          />
          <Sites ctx={ctx} title="Called from" link={link} />
        </>
      );
    case "class":
      return (
        <>
          <p className="lead">
            {name(ctx.ix.blocks.get(link.source))} {link.uses?.join(", ")} <code>{to?.label}</code>.
          </p>
          <Models ctx={ctx} types={[{ text: "", models: [link.target] }]} />
          <Sites ctx={ctx} title="Used at" link={link} />
        </>
      );
    case "database":
      return (
        <>
          {!link.certain && (
            <p className="warn">
              These tables are a guess. This function works on several and the code does not say which.
            </p>
          )}
          <Section title="Tables">
            <ul className="rows">
              {link.tables?.map((t) => (
                <li key={`${t.name}${t.op}`} className={mark(t.change)}>
                  <span className={`op ${t.op}`}>{OPS[t.op]}</span>
                  <code>{t.name ?? "unknown table"}</code>
                </li>
              ))}
            </ul>
          </Section>
          {to?.kind === "database" && (
            <TableFields block={to} names={new Set(link.tables?.map((t) => t.name))} />
          )}
          <Sites ctx={ctx} title="Statements" link={link} />
        </>
      );
    case "http":
      return (
        <>
          <Section title="Requests">
            <ul className="rows">
              {link.requests?.map((r) => (
                <li key={`${r.file}${r.line}${r.url}`} className={mark(r.change)}>
                  <span className="op">{r.method}</span>
                  <code>{r.url}</code>
                </li>
              ))}
            </ul>
          </Section>
          <Sites ctx={ctx} title="Called from" link={link} />
        </>
      );
  }
}

function TableFields({ block, names }: { block: DatabaseBlock; names: Set<string | null> }) {
  const tables = block.tables.filter((t) => names.has(t.name) && (t.fields.length > 0 || t.before));
  if (tables.length === 0) return null;
  return (
    <Section title="Columns">
      {tables.map((t) => (
        <details key={t.name} className="card" open={tables.length === 1}>
          <summary>
            <code className={mark(t.change)}>{t.name}</code>
          </summary>
          <Fields fields={t.fields} before={t.before} />
        </details>
      ))}
    </Section>
  );
}

function DatabasePanel({ ctx, block }: { ctx: Ctx; block: DatabaseBlock }) {
  const named = block.tables.filter((t) => t.name !== null && t.change !== "removed").length;
  const what = block.engine === "mongodb" ? "collection" : block.engine === "redis" ? "key" : "table";
  return (
    <>
      <p className="lead">
        {named} {what}
        {named === 1 ? "" : "s"} used{block.engine === "unknown" && ". The code does not say which database this is"}.
      </p>
      {block.tables.map((t) => (
        <details key={t.name ?? ""} className="card" open={block.tables.length <= 3}>
          <summary>
            <code className={mark(t.change)}>{t.name ?? `unknown ${what}`}</code>
            {t.change && <span className="red tag"> {t.change === "added" ? "newly used" : t.change === "removed" ? "no longer used" : "changed"}</span>}
            <span className="ops">
              {[...new Set(t.uses.map((u) => u.op))].sort().map((op) => (
                <span key={op} className={`op ${op}`}>{OPS[op]}</span>
              ))}
            </span>
          </summary>
          {(t.fields.length > 0 || t.before) && <Fields fields={t.fields} before={t.before} />}
          <ul className="sites">
            {t.uses.map((u) => (
              <li key={`${u.node}${u.line}${u.op}`}>
                <span>
                  <code>{name(ctx.ix.blocks.get(u.node))}</code> {OPS[u.op]}
                  {!u.certain && " (a guess)"}
                </span>
                <At report={ctx.report} file={u.file} line={u.line} change={t.change} />
              </li>
            ))}
          </ul>
        </details>
      ))}
    </>
  );
}

function HttpPanel({ ctx, block }: { ctx: Ctx; block: HttpBlock }) {
  return (
    <ul className="sites">
      {block.requests.map((r) => (
        <li key={`${r.node}${r.line}${r.url}`} className={mark(r.change)}>
          <span className="rows">
            <span className="op">{r.method}</span> <code>{r.url}</code>
          </span>
          <span>
            from <code>{name(ctx.ix.blocks.get(r.node))}</code>
          </span>
          <At report={ctx.report} file={r.file} line={r.line} change={r.change} />
        </li>
      ))}
    </ul>
  );
}

export function Panel({ focus, onClose, ...ctx }: Ctx & { focus: Focus; onClose: () => void }) {
  const change = focus.kind === "link" ? focus.link.change : focus.block.change;
  const title =
    focus.kind === "link" ? (
      <>
        <span>{name(ctx.ix.blocks.get(focus.link.source))}</span>
        <span className="arrow" aria-label="to">↓</span>
        <span>{name(ctx.ix.blocks.get(focus.link.target))}</span>
      </>
    ) : (
      <span>{focus.block.label}</span>
    );
  return (
    <aside className="panel" aria-label="Details">
      <header>
        <h2>{title}</h2>
        <button type="button" className="icon" onClick={onClose} aria-label="Close details">×</button>
      </header>
      <div className="body">
        {change && <p className="red lead">{CHANGED[change]}</p>}
        {focus.kind === "link" && <LinkPanel ctx={ctx} link={focus.link} />}
        {focus.kind === "database" && <DatabasePanel ctx={ctx} block={focus.block} />}
        {focus.kind === "http" && <HttpPanel ctx={ctx} block={focus.block} />}
      </div>
    </aside>
  );
}
