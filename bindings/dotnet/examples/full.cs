#:package Axion.MSSql@0.0.5-*
// Full-featured SQL Server CLI server with `.env` loading, schema/type breakdown, CORS, and HTTP
// tracing: the C# counterpart of src/axion/examples/full.rs.
//
//   dotnet run full.cs -- /path/to/.env
//   dotnet run full.cs -- /path/to/.env --listen 127.0.0.1:3000 --scalar-only --summary-only
//   DATABASE_URL="Server=127.0.0.1,1433;Database=app;User Id=sa;Password=…" AXION_SCHEMAS=dbo dotnet run full.cs
using Axion;

const string Help = """
    Usage: full [ENV_FILE] [OPTIONS]

    Options:
      --env-file <PATH>   Load database config from a .env file
      --schemas <CSV>     Comma-separated schemas (default: all non-system schemas)
      --listen <ADDR>     Bind address (default: 127.0.0.1:8000, falls back to :3000)
      --scalar-only       Mount only Scalar docs (/scalar + /openapi.json)
      --no-docs           Disable all documentation endpoints
      --all-routes        List every route, however many tables there are
      -q, --summary-only  Print only the schema summary table (skip column/route details)
      -h, --help          Show this help message
    """;

try
{
    await Run(args);
    return 0;
}
catch (Exception error)
{
    Console.Error.WriteLine($"Error: {error.Message}");
    return 1;
}

static async Task Run(string[] args)
{
    // Read before any .env file, as full.rs does.
    var logFilter = Env("RUST_LOG") ?? "info,tower_http=info";
    string? envFile = null, schemas = null, listen = null;
    var summaryOnly = false;
    var allRoutes = false;
    var docs = DocsConfig.All();

    var queue = new Queue<string>(args);
    while (queue.TryDequeue(out var arg))
    {
        string Value(string what) =>
            queue.TryDequeue(out var value) ? value : throw new ArgumentException($"{arg} requires {what}");
        switch (arg)
        {
            case "-h" or "--help":
                Console.WriteLine(Help);
                return;
            case "-e" or "--env-file": envFile = Value("a path"); break;
            case "-s" or "--schemas": schemas = Value("a comma-separated list"); break;
            case "-l" or "--listen": listen = Value("host:port"); break;
            case "--scalar-only": docs = DocsConfig.ScalarOnly(); break;
            case "--no-docs": docs = DocsConfig.None(); break;
            case "--all-routes": allRoutes = true; break;
            case "-q" or "--summary-only": summaryOnly = true; break;
            default:
                if (arg.StartsWith('-') || envFile is not null)
                    throw new ArgumentException($"Unknown argument: {arg} (try --help)");
                envFile = arg;
                break;
        }
    }

    LoadEnvFile(envFile);

    var database = ResolveDatabaseUrl();
    var namespaces = (schemas ?? Env("AXION_SCHEMAS") ?? "")
        .Split(',', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries);
    Console.WriteLine(namespaces.Length == 0
        ? "No AXION_SCHEMAS specified; discovering all non-system SQL Server schemas"
        : $"Discovering schemas: {string.Join(", ", namespaces)}");

    var options = new GeneratedOptions().Docs(docs).WithCors(true).WithAllRoutes(allRoutes).LogFilter(logFilter);

    async Task Serve(string address)
    {
        GeneratedApi api;
        try
        {
            api = await GeneratedApi.ConnectMSSqlWithOptionsAsync(database, namespaces, options);
        }
        catch (Exception error)
        {
            throw new InvalidOperationException(
                $"Failed to connect to SQL Server and initialize Axion API\n\nCaused by:\n    {error.Message}", error);
        }
        await using (api)
        {
            if (!summaryOnly)
                api.PrintDetails();
            try
            {
                await api.ServeAsync(address);
            }
            catch (AxionStartException error) when (error.AddressInUse)
            {
                throw new IOException($"Failed to bind to {address}", error);
            }
        }
    }

    if ((listen ?? Env("AXION_LISTEN")) is { } explicitAddress)
    {
        await Serve(explicitAddress);
        return;
    }
    try
    {
        await Serve("127.0.0.1:8000");
    }
    catch (IOException)
    {
        Console.Error.WriteLine("127.0.0.1:8000 is already in use; falling back to 127.0.0.1:3000");
        await Serve("127.0.0.1:3000");
    }
}

static string? Env(params string[] names) =>
    names.Select(Environment.GetEnvironmentVariable)
        .FirstOrDefault(value => value is not null)?.Trim() is { Length: > 0 } found ? found : null;

static string ResolveDatabaseUrl()
{
    if (Env("DATABASE_URL", "MSSQL_URL") is { } url)
        return url;

    var user = Env("DB_USER")
        ?? throw new InvalidOperationException("Missing DATABASE_URL (or DB_USER in .env)");
    var server = Env("DB_SERVER");
    if (server is null)
    {
        var host = Env("DB_HOST") ?? "localhost";
        if (host is "db" or "mssql" or "host.docker.internal" or "host.containers.internal")
        {
            Console.Error.WriteLine($"DB_HOST='{host}' is a container hostname; connecting to 'localhost' instead");
            host = "localhost";
        }
        server = $"{host},{Env("DB_PORT") ?? "1433"}";
    }
    var database = Env("DB_NAME") ?? throw new InvalidOperationException("Missing DB_NAME in .env");

    // Quoted, so a password may contain `;`, quotes or `=`.
    static string Quoted(string value) => $"\"{value.Replace("\"", "\"\"")}\"";
    return $"Server={server};Database={Quoted(database)};User Id={Quoted(user)};" +
        $"Password={Quoted(Env("DB_PASSWORD") ?? "")};Encrypt={Env("DB_ENCRYPT") ?? "true"};" +
        $"TrustServerCertificate={Env("DB_TRUST_CERTIFICATE") ?? "false"}";
}

// As dotenvy: a named file overrides the environment; the nearest `.env` here or above only fills gaps.
static void LoadEnvFile(string? path)
{
    var named = path is not null;
    if (path is null)
    {
        for (var directory = new DirectoryInfo(Environment.CurrentDirectory); directory is not null; directory = directory.Parent)
        {
            var candidate = Path.Combine(directory.FullName, ".env");
            if (File.Exists(candidate))
            {
                path = candidate;
                break;
            }
        }
        if (path is null)
            return;
    }
    else if (!File.Exists(path))
    {
        throw new FileNotFoundException($"Failed to load .env file at {path}");
    }

    foreach (var line in File.ReadLines(path))
    {
        var parts = line.Split('=', 2, StringSplitOptions.TrimEntries);
        if (parts.Length != 2 || parts[0].StartsWith('#'))
            continue;
        var name = parts[0].StartsWith("export ", StringComparison.Ordinal) ? parts[0][7..].Trim() : parts[0];
        var value = parts[1];
        if (value.Length > 1 && value[0] is '"' or '\'' && value[^1] == value[0])
            value = value[1..^1];
        else if (value.IndexOf(" #", StringComparison.Ordinal) is var comment and >= 0)
            value = value[..comment].TrimEnd();
        if (named || Environment.GetEnvironmentVariable(name) is null)
            Environment.SetEnvironmentVariable(name, value);
    }
    Console.WriteLine($"Loaded environment from {path}");
}
