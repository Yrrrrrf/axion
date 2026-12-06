#:package Axion.MSSql@0.0.6-*
using Axion;

try
{
    return await GeneratedApi.RunFullAsync("axion-mssql", "mssql", args);
}
catch (Exception error)
{
    Console.Error.WriteLine(error.Message);
    return 1;
}
