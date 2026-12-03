namespace Axion;

/// <summary>SQL Server connection methods, as <c>GeneratedApiConnectExt</c> provides in Rust.</summary>
public static class MSSqlConnectExtensions
{
    extension(GeneratedApi)
    {
        public static Task<GeneratedApi> ConnectMSSqlAsync(
            string connectionString, string[]? schemas = null,
            CancellationToken cancellationToken = default) =>
            GeneratedApi.ConnectMSSqlWithOptionsAsync(
                connectionString, schemas, null, cancellationToken: cancellationToken);

        public static Task<GeneratedApi> ConnectMSSqlWithOptionsAsync(
            string connectionString, string[]? schemas, GeneratedOptions? options,
            PoolConfig? pool = null, CancellationToken cancellationToken = default) =>
            GeneratedApi.ConnectAsync(
                "axion-mssql", "mssql", connectionString, schemas, options, pool, cancellationToken);
    }
}
