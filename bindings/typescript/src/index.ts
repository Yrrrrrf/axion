import { spawn } from "node:child_process";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

export type Driver = "postgres" | "mssql";

export interface AxionOptions {
  driver: Driver;
  databaseUrl: string;
  schemas?: string[];
  listen?: string;
  settings?: Record<string, unknown>;
  details?: boolean;
  summary?: boolean;
  logFilter?: string;
  executable?: string;
  signal?: AbortSignal;
}

export interface AxionServer extends AsyncDisposable {
  readonly baseUrl: string;
  readonly pid: number;
  readonly exited: Promise<number>;
  close(): Promise<void>;
}

export class AxionStartError extends Error {
  get addressInUse(): boolean {
    return /address already in use|EADDRINUSE/i.test(this.message);
  }
}

/** Start Axion and resolve with the address reported by the child. */
export async function startAxion(options: AxionOptions): Promise<AxionServer> {
  const signal = options.signal
    ? AbortSignal.any([options.signal, AbortSignal.timeout(60_000)])
    : AbortSignal.timeout(60_000);
  signal.throwIfAborted();
  const directory = await mkdtemp(join(tmpdir(), "axion-"));
  try {
    const config = join(directory, "server.json");
    await writeFile(config, JSON.stringify({
      server: { bind: options.listen ?? "127.0.0.1:0" },
      database: { driver: options.driver, url_env: "AXION_DATABASE_URL", schemas: options.schemas },
      api: options.settings,
    }));
    const executable = options.executable ?? process.env.AXION_BIN
      ?? fileURLToPath(new URL("../bin/axion", import.meta.url));
    const args = ["serve", "--config", config, "--ready-json", "--exit-on-stdin-close",
      "--types", "typescript", "--log-level", options.logFilter ?? "warn"];
    if (options.details) args.push("--details");
    if (options.summary) args.push("--summary");

    signal.throwIfAborted();
    const child = spawn(executable, args, {
      env: { ...process.env, AXION_DATABASE_URL: options.databaseUrl },
      stdio: ["pipe", "pipe", "pipe"],
    });
    child.stdin.on("error", () => {});
    const exited = new Promise<number>(resolve => child.once("close", code => resolve(code ?? 1)));
    let closing: Promise<void> | undefined;
    function close(): Promise<void> {
      return closing ??= (async () => {
        const kill = setTimeout(() => child.kill("SIGKILL"), 6_000);
        child.stdin.end();
        try {
          await exited;
        } finally {
          clearTimeout(kill);
        }
      })();
    }

    let diagnostics = "";
    child.stderr.on("data", (chunk: Buffer) => {
      diagnostics = (diagnostics + chunk.toString()).slice(-8192);
      process.stderr.write(chunk);
    });
    const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
    let markReady: ((url: string) => void) | undefined;
    lines.on("line", line => {
      if (markReady && line.startsWith("{")) {
        try {
          const event = JSON.parse(line);
          if (event?.event === "ready" && typeof event.url === "string" && event.url) {
            markReady(event.url);
            markReady = undefined;
            return;
          }
        } catch (error) {
          if (!(error instanceof SyntaxError)) throw error;
        }
      }
      process.stdout.write(line + "\n");
    });

    let removeAbortListener = () => {};
    const readiness = new Promise<string>((resolve, reject) => {
      markReady = resolve;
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
      const baseUrl = await readiness;
      return { baseUrl, pid: child.pid!, exited, close, [Symbol.asyncDispose]: close };
    } catch (error) {
      await close();
      throw error;
    } finally {
      markReady = undefined;
      removeAbortListener();
    }
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}
