#:package Axion.MSSql@0.0.6-*
using Axion;

try
{
    var url = Environment.GetEnvironmentVariable("DATABASE_URL")!;
    await using var server = Environment.GetEnvironmentVariable("AXION_TEST_CASE") == "surreal"
        ? await GeneratedApi.ConnectSurrealAsync("axion-mssql", url, "test_ns", "test_db")
        : await GeneratedApi.ConnectMSSqlAsync(url);
    await server.StartAsync();
    Console.WriteLine(server.BaseAddress);
    return 0;
}
catch (AxionStartException error)
{
    Console.Error.WriteLine(error.Message);
    Console.Error.WriteLine($"occupied={(error.AddressInUse ? "true" : "false")}");
    return 1;
}
