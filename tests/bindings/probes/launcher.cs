#:package Axion.MSSql@0.0.6-*
using Axion;

try
{
    await using var server = await GeneratedApi.ConnectMSSqlAsync(
        Environment.GetEnvironmentVariable("DATABASE_URL")!);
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
