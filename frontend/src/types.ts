// Mirrors backend/src/graph.rs

export type Engine =
  | "postgresql" | "mysql" | "mariadb" | "sqlite" | "sqlserver"
  | "oracle" | "mongodb" | "redis" | "unknown";

/** What a pull request did. Absent when nothing. */
export type Change = "added" | "changed" | "removed";

export type TypeRef = { text: string; models: string[] };
export type Field = { name: string; type: TypeRef };
export type Param = Field & { default?: string };
export type Op = "read" | "write" | "unknown";
export type How = "takes" | "returns" | "creates";
export type Site = { file: string; line: number; text: string };

export type TableUse = Site & { node: string; op: Op; certain: boolean };
export type Table = { name: string | null; fields: Field[]; uses: TableUse[]; change?: Change; before?: Field[] };
export type HttpRequest = { node: string; method: string; url: string; file: string; line: number; change?: Change };

type Base = { id: string; label: string; service: string; change?: Change };
type Located = Base & { file: string; line: number; endLine: number };

export type EndpointBlock = Located & { kind: "endpoint"; method: string; path: string };
export type FunctionBlock = Located & { kind: "function" };
export type ClassBlock = Located & { kind: "class"; classKind: "class" | "model" | "enum" };
export type DatabaseBlock = Base & { kind: "database"; engine: Engine; tables: Table[] };
export type HttpBlock = Base & { kind: "http"; requests: HttpRequest[] };
export type Block = EndpointBlock | FunctionBlock | ClassBlock | DatabaseBlock | HttpBlock;

export type Link = {
  id: string;
  source: string;
  target: string;
  kind: "call" | "class" | "database" | "http";
  certain: boolean;
  params?: Param[];
  returns?: TypeRef;
  uses?: How[];
  tables?: { name: string | null; op: Op; change?: Change }[];
  requests?: HttpRequest[];
  sites: Site[];
  change?: Change;
  /** The contract before the pull request, if it changed. */
  before?: { params: Param[]; returns?: TypeRef; uses?: How[] };
};

export type Model = {
  name: string;
  kind: "class" | "model" | "enum";
  file: string;
  line: number;
  fields: Field[];
};

export type Report = {
  repo: {
    owner: string;
    repo: string;
    ref: string;
    commit: string;
    /** `base` is the commit the pull request started from. */
    pull?: { number: number; title: string; base: string };
  };
  nodes: Block[];
  edges: Link[];
  models: Record<string, Model>;
  modelsBefore?: Record<string, Model>;
  warnings: string[];
};
