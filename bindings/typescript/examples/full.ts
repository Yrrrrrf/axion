import { runFull } from "@yrrrrrf/axion";

const stop = new AbortController();
const shutdown = () => stop.abort();
process.once("SIGINT", shutdown);
process.once("SIGTERM", shutdown);

try {
  process.exitCode = await runFull(process.argv.slice(2), stop.signal);
} catch (error) {
  console.error(error instanceof Error ? error.message : error);
  process.exitCode = 1;
} finally {
  process.removeListener("SIGINT", shutdown);
  process.removeListener("SIGTERM", shutdown);
}
