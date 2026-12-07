import { startAxion, type AxionOptions, type Driver } from "@yrrrrrf/axion";

const drivers: Driver[] = ["postgres", "sqlite", "mssql", "surrealql", "turso"];
const driver = drivers.find(value => value === process.env.AXION_TEST_DRIVER);
if (!driver) throw new Error("Unknown Axion driver");

const options: AxionOptions = {
  driver,
  databaseUrl: process.env.DATABASE_URL!,
  grpcListen: "127.0.0.1:0",
  logFilter: "warn",
};
if (driver === "surrealql") {
  options.namespace = process.env.SURREAL_NAMESPACE!;
  options.database = process.env.AHUB_DATABASE!;
  options.settings = {
    exclude_resources: process.env.AXION_TEST_EXCLUDE_RESOURCES!.split(","),
  };
}

const server = await startAxion(options);
try {
  console.log(JSON.stringify({ url: server.baseUrl, grpc_url: server.grpcUrl }));
  for await (const chunk of process.stdin) void chunk;
} finally {
  await server.close();
}
