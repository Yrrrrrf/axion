// --- Axion client runtime ---------------------------------------------------

export interface AxionClientOptions {
  /** Server root, including any prefix the API is nested under. */
  baseUrl: string;
  /** Sent with every request; a function is called each time (for fresh tokens). */
  headers?: Record<string, string> | (() => Record<string, string> | Promise<Record<string, string>>);
  /** Replacement for the global `fetch`. */
  fetch?: (url: string, init: RequestInit) => Promise<Response>;
}

export class AxionError extends Error {
  readonly status: number;
  readonly code: string | null;
  readonly detail: unknown;
  constructor(status: number, detail: unknown, code: string | null = null) {
    super(`Axion request failed with status ${status}`);
    this.name = "AxionError";
    this.status = status;
    this.code = code;
    this.detail = detail;
  }
}

export type AxionScalar = string | number | boolean;

export interface AxionListOptions<Row> {
  limit?: number;
  offset?: number;
  /** Comma-separated fields; prefix a field with `-` for descending order. */
  sort?: string;
  /** Equality filters. */
  where?: { [K in keyof Row]?: AxionScalar };
  /** Operator filters, keyed `field__operator`. */
  filters?: Record<string, AxionScalar>;
  signal?: AbortSignal;
}

export interface AxionPageOptions<Row> extends Omit<AxionListOptions<Row>, "offset"> {
  /** `nextCursor` of the previous page; omit for the first page. */
  cursor?: string;
}

export interface AxionPage<Row> {
  rows: Row[];
  /** `null` once the last page has been returned. */
  nextCursor: string | null;
}

export interface AxionTagged<Row> {
  row: Row;
  /** `null` unless the server has ETags enabled. */
  etag: string | null;
}

export interface AxionWriteOptions {
  /** Apply the write only if the record still has this ETag (else status 412). */
  ifMatch?: string;
}

interface AxionRequest {
  method: string;
  path: string;
  query?: URLSearchParams;
  body?: unknown;
  headers?: Record<string, string>;
  signal?: AbortSignal;
}

export function axionTransport(options: AxionClientOptions) {
  const base = options.baseUrl.replace(/\/+$/, "");
  const send = options.fetch ?? ((url: string, init: RequestInit) => fetch(url, init));
  return async function request(req: AxionRequest): Promise<{ data: unknown; headers: Headers }> {
    const shared = typeof options.headers === "function" ? await options.headers() : options.headers;
    const headers: Record<string, string> = { ...shared, ...req.headers };
    const init: RequestInit = { method: req.method, headers };
    if (req.body !== undefined) {
      headers["content-type"] = "application/json";
      init.body = JSON.stringify(req.body);
    }
    if (req.signal !== undefined) {
      init.signal = req.signal;
    }
    const query = req.query?.toString();
    const response = await send(`${base}${req.path}${query ? `?${query}` : ""}`, init);
    const text = response.status === 204 ? "" : await response.text();
    let data: unknown;
    if (text !== "") {
      try {
        data = JSON.parse(text);
      } catch {
        data = text;
      }
    }
    if (!response.ok) {
      const obj = typeof data === "object" && data !== null ? (data as Record<string, unknown>) : null;
      const detail = obj && "detail" in obj ? obj.detail : data;
      const code = obj && typeof obj.code === "string" ? obj.code : null;
      throw new AxionError(response.status, detail, code);
    }
    return { data, headers: response.headers };
  };
}

type AxionTransport = ReturnType<typeof axionTransport>;

export function axionParams<Row>(options: AxionListOptions<Row>): URLSearchParams {
  const query = new URLSearchParams();
  if (options.limit !== undefined) query.set("limit", String(options.limit));
  if (options.offset !== undefined) query.set("offset", String(options.offset));
  if (options.sort !== undefined) query.set("sort", options.sort);
  for (const [key, value] of Object.entries({ ...options.where, ...options.filters })) {
    if (value !== undefined) query.append(key, String(value));
  }
  return query;
}

export function axionSignal(signal: AbortSignal | undefined): { signal?: AbortSignal } {
  return signal === undefined ? {} : { signal };
}

export function axionIfMatch(options: AxionWriteOptions): { headers?: Record<string, string> } {
  return options.ifMatch === undefined ? {} : { headers: { "if-match": options.ifMatch } };
}

export function axionList<Row>(http: AxionTransport, path: string) {
  return {
    async list(options: AxionListOptions<Row> = {}): Promise<Row[]> {
      const req = { method: "GET", path, query: axionParams(options), ...axionSignal(options.signal) };
      return (await http(req)).data as Row[];
    },
  };
}

export function axionPaged<Row>(http: AxionTransport, path: string) {
  return {
    /** Keyset pagination: cost does not grow with the page number. */
    async page(options: AxionPageOptions<Row> = {}): Promise<AxionPage<Row>> {
      const query = axionParams<Row>(options);
      query.set("cursor", options.cursor ?? "");
      const { data, headers } = await http({ method: "GET", path, query, ...axionSignal(options.signal) });
      return { rows: data as Row[], nextCursor: headers.get("x-next-cursor") };
    },
  };
}

export function axionQuery(http: AxionTransport, path: string) {
  return {
    /** `POST $query`: filters, projection and expansion. */
    async query<Result = unknown>(spec: Record<string, unknown>): Promise<Result> {
      return (await http({ method: "POST", path: `${path}/$query`, body: spec })).data as Result;
    },
  };
}

export function axionCreate<Create, Row>(http: AxionTransport, path: string) {
  return {
    async create(values: Create): Promise<Row> {
      return (await http({ method: "POST", path, body: values })).data as Row;
    },
  };
}

type AxionLocate<Identity> = (id: Identity) => { path: string; query?: URLSearchParams };

export function axionKeyPath<Identity>(path: string, field: keyof Identity): AxionLocate<Identity> {
  return (id) => ({ path: `${path}/${encodeURIComponent(String(id[field]))}` });
}

export function axionKeyQuery<Identity>(path: string, fields: (keyof Identity & string)[]): AxionLocate<Identity> {
  return (id) => {
    const query = new URLSearchParams();
    for (const field of fields) query.set(field, String(id[field]));
    return { path, query };
  };
}

export function axionGet<Identity, Row>(http: AxionTransport, locate: AxionLocate<Identity>) {
  async function getTagged(id: Identity): Promise<AxionTagged<Row>> {
    const { data, headers } = await http({ method: "GET", ...locate(id) });
    return { row: data as Row, etag: headers.get("etag") };
  }
  return {
    getTagged,
    async get(id: Identity): Promise<Row> {
      return (await getTagged(id)).row;
    },
  };
}

export function axionUpdate<Identity, Update, Row>(http: AxionTransport, locate: AxionLocate<Identity>) {
  return {
    async update(id: Identity, values: Update, options: AxionWriteOptions = {}): Promise<Row> {
      const req = { method: "PATCH", ...locate(id), body: values, ...axionIfMatch(options) };
      return (await http(req)).data as Row;
    },
  };
}

export function axionDelete<Identity>(http: AxionTransport, locate: AxionLocate<Identity>) {
  return {
    async delete(id: Identity, options: AxionWriteOptions = {}): Promise<void> {
      await http({ method: "DELETE", ...locate(id), ...axionIfMatch(options) });
    },
  };
}

export function axionCall<Args, Result>(http: AxionTransport, path: string) {
  return async function call(args: Args): Promise<Result> {
    return (await http({ method: "POST", path, body: args })).data as Result;
  };
}
