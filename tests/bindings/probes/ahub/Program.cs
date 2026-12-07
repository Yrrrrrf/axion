using System.Text.Json;
using Axion;

var driver = Environment.GetEnvironmentVariable("AXION_TEST_DRIVER")!;
var url = Environment.GetEnvironmentVariable("DATABASE_URL")!;
await using var server = driver == "surrealql"
    ? await GeneratedApi.ConnectSurrealAsync("axion-all", url,
        Environment.GetEnvironmentVariable("SURREAL_NAMESPACE")!,
        Environment.GetEnvironmentVariable("AHUB_DATABASE")!,
        options: new GeneratedOptions().ExcludeResources(
            Environment.GetEnvironmentVariable("AXION_TEST_EXCLUDE_RESOURCES")!.Split(',')))
    : await GeneratedApi.ConnectAsync("axion-all", driver, url);
await server.StartAsync("127.0.0.1:0", grpcAddress: "127.0.0.1:0");
Console.WriteLine(JsonSerializer.Serialize(new { url = server.BaseAddress, grpc_url = server.GrpcAddress }));
await Console.In.ReadToEndAsync();
