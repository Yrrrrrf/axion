import { AxionStartError, startAxion } from "@yrrrrrf/axion";

try {
  const server = await startAxion({ driver: "mssql", databaseUrl: process.env.DATABASE_URL! });
  console.log(server.baseUrl);
  await server.close();
} catch (error) {
  console.error(error instanceof Error ? error.message : error);
  if (error instanceof AxionStartError) console.error(`occupied=${error.addressInUse}`);
  process.exitCode = 1;
}
