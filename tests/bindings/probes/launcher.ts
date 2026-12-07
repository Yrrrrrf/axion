import { AxionStartError, startAxion } from "@yrrrrrf/axion";

try {
  const databaseUrl = process.env.DATABASE_URL!;
  const server = await startAxion(process.env.AXION_TEST_CASE === "surreal"
    ? { driver: "surrealql", databaseUrl, namespace: "test_ns", database: "test_db" }
    : { driver: "mssql", databaseUrl });
  console.log(server.baseUrl);
  await server.close();
} catch (error) {
  console.error(error instanceof Error ? error.message : error);
  if (error instanceof AxionStartError) console.error(`occupied=${error.addressInUse}`);
  process.exitCode = 1;
}
