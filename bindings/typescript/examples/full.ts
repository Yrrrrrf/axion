import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { parseArgs, parseEnv } from "node:util";
import { AxionStartError, startAxion, type Driver } from "@yrrrrrf/axion";

const help = `Usage: full [ENV_FILE] [OPTIONS]

Options:
  --env-file <PATH>   Load database config from a .env file
  --driver <NAME>     postgres or mssql (default: AXION_DRIVER or postgres)
  --schemas <CSV>     Comma-separated schemas (default: all non-system schemas)
  --listen <ADDR>     Bind address (default: 127.0.0.1:8000, falls back to :3000)
  --scalar-only       Mount only Scalar docs (/scalar + /openapi.json)
  --no-docs           Disable all documentation endpoints
  --full              List every column and route, however many tables there are
  -q, --summary-only  Print only the schema summary table (skip column/route details)
  -h, --help          Show this help message`;

function env(...names: string[]): string | undefined {
  return names.map(name => process.env[name]?.trim()).find(Boolean);
}

function required(...names: string[]): string {
  const value = env(...names);
  if (!value) throw new Error(`Missing ${names.join(" or ")}`);
  return value;
}

function loadEnvFile(named?: string): void {
  let directory = process.cwd();
  while (true) {
    const path = named ? resolve(named) : join(directory, ".env");
    try {
      for (const [key, value] of Object.entries(parseEnv(readFileSync(path, "utf8")))) {
        if (named || process.env[key] === undefined) process.env[key] = value;
      }
      console.log(`Loaded environment from ${path}`);
      return;
    } catch (error) {
      if (named || (error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    }
    const parent = dirname(directory);
    if (parent === directory) return;
    directory = parent;
  }
}

function databaseHost(driver: Driver): string {
  const host = (driver === "postgres" ? env("DB_HOST", "POSTGRES_HOST") : env("DB_HOST")) ?? "localhost";
  if (["db", driver, "host.docker.internal", "host.containers.internal"].includes(host)) {
    console.error(`DB_HOST='${host}' is a container hostname; connecting to 'localhost' instead`);
    return "localhost";
  }
  return host;
}

function databaseUrl(driver: Driver): string {
  const url = driver === "mssql" ? env("DATABASE_URL", "MSSQL_URL") : env("DATABASE_URL");
  if (url) return url;
  if (driver === "mssql") {
    const quote = (value: string) => `"${value.replaceAll('"', '""')}"`;
    const server = env("DB_SERVER") ?? `${databaseHost(driver)},${env("DB_PORT") ?? "1433"}`;
    return `Server=${server};Database=${quote(required("DB_NAME"))};User Id=${quote(required("DB_USER"))};`
      + `Password=${quote(env("DB_PASSWORD") ?? "")};Encrypt=${env("DB_ENCRYPT") ?? "true"};`
      + `TrustServerCertificate=${env("DB_TRUST_CERTIFICATE") ?? "false"}`;
  }
  const user = encodeURIComponent(required("DB_OWNER_ADMIN", "POSTGRES_USER", "DB_USER"));
  const password = env("DB_OWNER_PWORD", "POSTGRES_PASSWORD", "DB_PASSWORD");
  const auth = password ? `${user}:${encodeURIComponent(password)}` : user;
  const port = env("DB_PORT", "POSTGRES_PORT") ?? "5432";
  return `postgresql://${auth}@${databaseHost(driver)}:${port}/${encodeURIComponent(required("DB_NAME", "POSTGRES_DB"))}`;
}

async function main(): Promise<void> {
  const logFilter = env("RUST_LOG") ?? "info,tower_http=info";
  const { values, positionals, tokens } = parseArgs({
    allowPositionals: true,
    tokens: true,
    options: {
      "env-file": { type: "string", short: "e" },
      driver: { type: "string" },
      schemas: { type: "string", short: "s" },
      listen: { type: "string", short: "l" },
      "scalar-only": { type: "boolean" },
      "no-docs": { type: "boolean" },
      full: { type: "boolean" },
      "summary-only": { type: "boolean", short: "q" },
      help: { type: "boolean", short: "h" },
    },
  });
  if (values.help) {
    console.log(help);
    return;
  }
  if (positionals.length > 1 || (positionals.length && values["env-file"] !== undefined)) {
    throw new Error("Provide a single .env file");
  }
  loadEnvFile(values["env-file"] ?? positionals[0]);
  const driver = values.driver ?? env("AXION_DRIVER") ?? "postgres";
  if (driver !== "postgres" && driver !== "mssql") throw new Error(`Unknown driver: ${driver}`);
  const url = databaseUrl(driver);
  const schemas = (values.schemas ?? env("AXION_SCHEMAS") ?? "").split(",").map(s => s.trim()).filter(Boolean);
  const database = driver === "postgres" ? "PostgreSQL" : "SQL Server";
  console.log(schemas.length
    ? `Discovering schemas: ${schemas.join(", ")}`
    : `No AXION_SCHEMAS specified; discovering all non-system ${database} schemas`);

  const docsOption = tokens.findLast(token => token.kind === "option"
    && (token.name === "no-docs" || token.name === "scalar-only"));
  const settings: Record<string, unknown> = { cors: true, full_report: values.full ?? false };
  if (docsOption?.kind === "option") {
    const scalar = docsOption.name === "scalar-only";
    settings.docs = { openapi: scalar, scalar, swagger: false, redoc: false, studio: false };
  }
  const stop = new AbortController();
  const shutdown = () => stop.abort();
  process.once("SIGINT", shutdown);
  process.once("SIGTERM", shutdown);
  const serve = async (listen: string) => {
    const server = await startAxion({
      driver, databaseUrl: url, schemas, listen, settings, logFilter,
      details: !values["summary-only"], summary: true, signal: stop.signal,
    });
    const close = () => { void server.close(); };
    stop.signal.addEventListener("abort", close, { once: true });
    try {
      if (stop.signal.aborted) await server.close();
      const code = await server.exited;
      if (!stop.signal.aborted && code !== 0) process.exitCode = code;
    } finally {
      stop.signal.removeEventListener("abort", close);
      await server.close();
    }
  };
  try {
    const listen = values.listen ?? env("AXION_LISTEN");
    if (listen !== undefined) {
      await serve(listen);
      return;
    }
    try {
      await serve("127.0.0.1:8000");
    } catch (error) {
      if (!(error instanceof AxionStartError && error.addressInUse)) throw error;
      console.error("127.0.0.1:8000 is already in use; falling back to 127.0.0.1:3000");
      await serve("127.0.0.1:3000");
    }
  } catch (error) {
    if (!stop.signal.aborted) throw error;
  } finally {
    process.removeListener("SIGINT", shutdown);
    process.removeListener("SIGTERM", shutdown);
  }
}

main().catch((error: unknown) => {
  console.error(`Error: ${error instanceof Error ? error.message : error}`);
  process.exitCode = 1;
});
