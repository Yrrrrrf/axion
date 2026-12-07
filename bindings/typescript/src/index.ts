import { spawn, type ChildProcess } from "node:child_process";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { launcher } from "./launcher.generated.js";

export type Driver = "postgres" | "mssql" | "sqlite" | "turso" | "surrealql";

export interface AxionOptions {
  driver: Driver;
  databaseUrl: string;
  schemas?: string[];
  /** Required for SurrealDB. */
  namespace?: string;
  /** Required for SurrealDB. */
  database?: string;
  listen?: string;
  grpcListen?: string;
  settings?: Record<string, unknown>;
  details?: boolean;
  summary?: boolean;
  logFilter?: string;
  executable?: string;
  signal?: AbortSignal;
}

export interface AxionServer extends AsyncDisposable {
  readonly baseUrl: string;
  readonly grpcUrl?: string;
  readonly pid: number;
  readonly exited: Promise<number>;
  close(): Promise<void>;
}

export class AxionStartError extends Error {
  constructor(message: string, readonly code?: string) {
    super(message);
  }

  get addressInUse(): boolean {
    return this.code === undefined
      ? /address already in use|EADDRINUSE/i.test(this.message)
      : this.code === launcher.AddressInUse;
  }
}

export function docsPreset(name: keyof typeof launcher.DocsPresets) {
  return { ...launcher.DocsPresets[name] };
}

function readyUrl(value: unknown, label = "URL"): string {
  if (typeof value !== "string" || !value) throw new AxionStartError(`Axion ready event is missing its ${label}`);
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    throw new AxionStartError(`Axion ready event has an invalid ${label}`);
  }
  if (!["http:", "https:"].includes(url.protocol) || url.username || url.password) {
    throw new AxionStartError(`Axion ready event has an invalid HTTP ${label}`);
  }
  if (url.hostname === "0.0.0.0") url.hostname = "127.0.0.1";
  else if (url.hostname === "[::]") url.hostname = "[::1]";
  return url.href.replace(/\/$/, "");
}

/** Start Axion and resolve with the address reported by the child. */
export async function startAxion(options: AxionOptions): Promise<AxionServer> {
  const signal = options.signal
    ? AbortSignal.any([options.signal, AbortSignal.timeout(launcher.StartupTimeoutMs)])
    : AbortSignal.timeout(launcher.StartupTimeoutMs);
  signal.throwIfAborted();
  const directory = await mkdtemp(join(tmpdir(), "axion-"));
  try {
    const config = join(directory, "server.json");
    await writeFile(config, JSON.stringify({
      server: { bind: options.listen ?? launcher.DefaultBind },
      database: {
        driver: options.driver,
        url_env: launcher.DatabaseUrlEnv,
        schemas: options.schemas,
        namespace: options.namespace,
        database: options.database,
      },
      api: options.settings,
    }), { mode: 0o600 });
    const executable = locateExecutable(options.executable);
    const args: string[] = [
      ...launcher.Args, launcher.ConfigArg, config, launcher.LanguageArg, "typescript",
      launcher.LogFilterArg, options.logFilter ?? launcher.DefaultLogFilter,
    ];
    if (options.grpcListen) args.push(launcher.GrpcBindArg, options.grpcListen);
    if (options.details) args.push(launcher.DetailsArg);
    if (options.summary) args.push(launcher.SummaryArg);

    signal.throwIfAborted();
    const child = spawn(executable, args, {
      env: { ...process.env, [launcher.DatabaseUrlEnv]: options.databaseUrl },
      stdio: ["pipe", "pipe", "pipe"],
    });
    const { exited, close } = manage(child);

    let diagnostics = "";
    child.stderr.on("data", (chunk: Buffer) => {
      diagnostics = (diagnostics + chunk.toString()).slice(-8192);
      process.stderr.write(chunk);
    });
    const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
    let handleEvent: ((line: string) => boolean) | undefined;
    lines.on("line", line => {
      if (!handleEvent?.(line)) process.stdout.write(line + "\n");
    });

    let removeAbortListener = () => {};
    const readiness = new Promise<{ baseUrl: string; grpcUrl?: string }>((resolve, reject) => {
      handleEvent = line => {
        if (!line.startsWith("{")) return false;
        let event;
        try {
          event = JSON.parse(line);
        } catch {
          return false;
        }
        if (event?.event !== launcher.Ready && event?.event !== launcher.StartupError) return false;
        handleEvent = undefined;
        try {
          const legacy = event.event === launcher.Ready && event.protocol_version === undefined;
          if (!legacy && event.protocol_version !== launcher.ProtocolVersion) {
            throw new AxionStartError("Unsupported Axion launcher protocol version");
          }
          if (event.event === launcher.StartupError) {
            if (typeof event.code !== "string" || !event.code || typeof event.message !== "string") {
              throw new AxionStartError("Invalid Axion startup error event");
            }
            throw new AxionStartError(event.message, event.code);
          }
          if (!legacy && (event.driver !== options.driver || typeof event.version !== "string" || !event.version)) {
            throw new AxionStartError("Axion ready event has an unexpected driver or missing version");
          }
          const baseUrl = readyUrl(event.url);
          const grpcUrl = event.grpc_url !== undefined && event.grpc_url !== null
            ? readyUrl(event.grpc_url, "gRPC URL")
            : undefined;
          resolve(grpcUrl !== undefined ? { baseUrl, grpcUrl } : { baseUrl });
        } catch (error) {
          reject(error);
        }
        return true;
      };
      child.once("error", error => reject(new AxionStartError(`Could not run ${executable}: ${error.message}`)));
      void exited.then(code => reject(new AxionStartError(
        `Axion exited before readiness (status ${code})${diagnostics ? `\n${diagnostics.trim()}` : ""}`,
      )));
      const abort = () => reject(signal.reason);
      signal.addEventListener("abort", abort, { once: true });
      removeAbortListener = () => signal.removeEventListener("abort", abort);
      if (signal.aborted) abort();
    });
    try {
      const { baseUrl, grpcUrl } = await readiness;
      return {
        baseUrl,
        ...(grpcUrl !== undefined ? { grpcUrl } : {}),
        pid: child.pid!,
        exited,
        close,
        [Symbol.asyncDispose]: close,
      };
    } catch (error) {
      await close();
      throw error;
    } finally {
      handleEvent = undefined;
      removeAbortListener();
    }
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}

function locateExecutable(override?: string): string {
  return override ?? process.env.AXION_BIN
    ?? fileURLToPath(new URL("../bin/axion", import.meta.url));
}

function manage(child: ChildProcess) {
  child.stdin!.on("error", () => {});
  const exited = new Promise<number>(resolve => child.once("close", code => resolve(code ?? 1)));
  let closing: Promise<void> | undefined;
  function close(): Promise<void> {
    return closing ??= (async () => {
      const kill = setTimeout(() => child.kill("SIGKILL"), launcher.ShutdownTimeoutMs);
      child.stdin!.end();
      try {
        await exited;
      } finally {
        clearTimeout(kill);
      }
    })();
  }
  return { exited, close };
}

/** Run the shared foreground example using the bundled CLI. */
export async function runFull(args: string[], signal?: AbortSignal): Promise<number> {
  if (signal?.aborted) return 0;
  const child = spawn(
    locateExecutable(),
    [launcher.FullCommand, launcher.LanguageArg, "typescript", launcher.StdinCloseArg, ...args],
    { stdio: ["pipe", "inherit", "inherit"] },
  );
  const { exited, close } = manage(child);
  const stop = () => { void close(); };
  signal?.addEventListener("abort", stop, { once: true });
  try {
    return await Promise.race([
      exited,
      new Promise<never>((_, reject) => child.once("error", reject)),
    ]);
  } finally {
    signal?.removeEventListener("abort", stop);
  }
}
