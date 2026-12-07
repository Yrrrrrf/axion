using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace Axion;

/// <summary>The server could not be started or reached.</summary>
public sealed class AxionStartException(string message) : Exception(message)
{
    public string? Code { get; internal init; }

    /// <summary>True when the requested address was already taken.</summary>
    public bool AddressInUse => Code is null
        ? Message.Contains("address already in use", StringComparison.OrdinalIgnoreCase)
            || Message.Contains("EADDRINUSE", StringComparison.OrdinalIgnoreCase)
        : Code == LauncherContract.AddressInUse;
}

/// <summary>
/// An Axion server for one database, run as a child process. Driver packages add the
/// <c>Connect…Async</c> methods.
/// </summary>
public sealed class GeneratedApi : IAsyncDisposable
{
    private static readonly TimeSpan StartTimeout = TimeSpan.FromMilliseconds(LauncherContract.StartupTimeoutMs);

    private readonly string _executable;
    private readonly string _driver;
    private readonly string _databaseUrl;
    private readonly string[] _schemas;
    private readonly GeneratedOptions _options;
    private readonly PoolConfig? _pool;
    private readonly string? _namespace;
    private readonly string? _database;
    private readonly Queue<string> _recentLog = new();
    private Process? _process;
    private HttpClient? _http;
    private bool _details;

    private GeneratedApi(
        string executable, string driver, string databaseUrl, string[] schemas,
        GeneratedOptions options, PoolConfig? pool, string? @namespace, string? database)
    {
        _executable = executable;
        _driver = driver;
        _databaseUrl = databaseUrl;
        _schemas = schemas;
        _options = options;
        _pool = pool;
        _namespace = @namespace;
        _database = database;
    }

    /// <summary>Receives the server's log lines. Defaults to standard error.</summary>
    public Action<string> Log { get; set; } = Console.Error.WriteLine;

    /// <summary>Client whose base address is the running server.</summary>
    public HttpClient HttpClient =>
        _http ?? throw new InvalidOperationException("Call StartAsync or ServeAsync first.");

    public Uri BaseAddress => HttpClient.BaseAddress!;

    /// <summary>gRPC listener address when started with <c>grpcAddress</c>, otherwise <see langword="null"/>.</summary>
    public Uri? GrpcAddress { get; private set; }

    /// <summary>True while the server process is alive.</summary>
    public bool IsRunning => _process is { HasExited: false };

    /// <summary>
    /// For driver packages: check that the database is reachable with
    /// <paramref name="executable"/> and return a server that is not yet listening.
    /// </summary>
    public static Task<GeneratedApi> ConnectAsync(
        string executable, string driver, string databaseUrl, string[]? schemas = null,
        GeneratedOptions? options = null, PoolConfig? pool = null,
        CancellationToken cancellationToken = default) =>
        ConnectCoreAsync(executable, driver, databaseUrl, schemas, options, pool,
            null, null, cancellationToken);

    /// <summary>Check the SurrealDB connection and select its namespace and database.</summary>
    public static Task<GeneratedApi> ConnectSurrealAsync(
        string executable, string databaseUrl, string @namespace, string database,
        string[]? schemas = null, GeneratedOptions? options = null,
        CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(@namespace);
        ArgumentException.ThrowIfNullOrWhiteSpace(database);
        return ConnectCoreAsync(executable, "surrealql", databaseUrl, schemas, options, null,
            @namespace, database, cancellationToken);
    }

    private static async Task<GeneratedApi> ConnectCoreAsync(
        string executable, string driver, string databaseUrl, string[]? schemas,
        GeneratedOptions? options, PoolConfig? pool, string? @namespace, string? database,
        CancellationToken cancellationToken)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(databaseUrl);
        var api = new GeneratedApi(
            Locate(executable), driver, databaseUrl, schemas ?? [], options ?? new(), pool,
            @namespace, database);
        await api.RunAsync(["db", "check"], cancellationToken);
        return api;
    }

    /// <summary>Print enums, tables (with C# types), routines, routes and counts when the server starts.</summary>
    public void PrintDetails() => _details = true;

    /// <summary>Start listening and return once the server accepts requests.</summary>
    /// <remarks>Quiet unless <see cref="PrintDetails"/> was called: the address is usually private.</remarks>
    public Task StartAsync(
        string address = LauncherContract.DefaultBind,
        string? grpcAddress = null,
        CancellationToken cancellationToken = default) =>
        StartCoreAsync(address, grpcAddress, links: false, cancellationToken);

    private async Task StartCoreAsync(
        string address, string? grpcAddress, bool links, CancellationToken cancellationToken)
    {
        if (_process is not null)
            throw new InvalidOperationException("The server was already started.");

        var config = await WriteConfigAsync(address, cancellationToken);
        List<string> arguments =
        [
            .. LauncherContract.Args, LauncherContract.ConfigArg, config,
            LauncherContract.LogFilterArg, _options.LogFilterValue, LauncherContract.LanguageArg, "csharp",
        ];
        if (!string.IsNullOrWhiteSpace(grpcAddress))
        {
            arguments.Add(LauncherContract.GrpcBindArg);
            arguments.Add(grpcAddress);
        }
        if (_details)
            arguments.Add(LauncherContract.DetailsArg);
        if (links)
            arguments.Add(LauncherContract.SummaryArg);

        var ready = new TaskCompletionSource<(Uri BaseAddress, Uri? GrpcAddress)>(
            TaskCreationOptions.RunContinuationsAsynchronously);
        var process = Spawn(arguments);
        // The two pipes are read independently. While the report is arriving on stdout, log
        // lines from stderr wait, so they cannot land in the middle of it.
        var gate = new Lock();
        List<string>? held = null;
        var reported = false;
        void Release()
        {
            lock (gate)
            {
                reported = true;
                foreach (var line in held ?? [])
                    Log(line);
                held = null;
            }
        }
        process.OutputDataReceived += (_, e) =>
        {
            if (e.Data is null)
                return;
            if (!ready.Task.IsCompleted)
            {
                try
                {
                    if (ReadStartupEvent(e.Data, _driver) is { } address)
                    {
                        Release();
                        ready.TrySetResult(address);
                        return;
                    }
                }
                catch (AxionStartException error)
                {
                    Release();
                    ready.TrySetException(error);
                    return;
                }
            }
            lock (gate)
            {
                if (!reported)
                    held ??= [];
                Console.WriteLine(e.Data);
            }
        };
        // Until it is ready, an `error:` line is reported by the exception instead of echoed.
        process.ErrorDataReceived += (_, e) =>
        {
            var echo = ready.Task.IsCompletedSuccessfully
                || e.Data?.StartsWith("error:", StringComparison.Ordinal) != true;
            lock (gate)
            {
                Record(e.Data, echo && held is null);
                if (echo && e.Data is not null)
                    held?.Add(e.Data);
            }
        };
        process.EnableRaisingEvents = true;
        process.Exited += (_, _) =>
        {
            // Drain the redirected streams before reporting why the process ended.
            process.WaitForExit();
            Release();
            ready.TrySetException(new AxionStartException(
                $"axion exited with code {process.ExitCode} before it was ready.\n{RecentLog()}"));
        };

        try
        {
            process.Start();
            _process = process;
            process.BeginOutputReadLine();
            process.BeginErrorReadLine();
            var (baseAddress, grpcUri) = await ready.Task.WaitAsync(StartTimeout, cancellationToken);
            _http = new HttpClient { BaseAddress = baseAddress };
            GrpcAddress = grpcUri;
        }
        catch
        {
            await DisposeAsync();
            throw;
        }
        finally
        {
            File.Delete(config);
        }
    }

    /// <summary>Wait until the server process ends.</summary>
    public Task WaitForExitAsync(CancellationToken cancellationToken = default) =>
        _process?.WaitForExitAsync(cancellationToken) ?? Task.CompletedTask;

    /// <summary>Listen on <paramref name="address"/> until Ctrl+C or SIGTERM.</summary>
    public Task ServeAsync(
        string address = "127.0.0.1:8000",
        string? grpcAddress = null,
        CancellationToken cancellationToken = default) =>
        UntilShutdownAsync(async stop =>
        {
            await StartCoreAsync(address, grpcAddress, links: true, stop);
            try
            {
                await WaitForExitAsync(stop);
            }
            catch (OperationCanceledException) when (stop.IsCancellationRequested)
            {
            }
            finally
            {
                await DisposeAsync();
            }
            return 0;
        }, cancellationToken);

    /// <summary>Run the bundled foreground example with the binding's report language.</summary>
    public static Task<int> RunFullAsync(string executable, string defaultDriver, string[] args) =>
        UntilShutdownAsync(async stop =>
        {
            using var process = CreateProcess(Locate(executable),
                [LauncherContract.FullCommand, LauncherContract.LanguageArg, "csharp",
                    LauncherContract.StdinCloseArg, "--default-driver", defaultDriver, .. args],
                captureOutput: false);
            process.Start();
            try
            {
                await process.WaitForExitAsync(stop);
                return process.ExitCode;
            }
            catch (OperationCanceledException) when (stop.IsCancellationRequested)
            {
                await StopProcessAsync(process);
                return 0;
            }
        }, CancellationToken.None);

    private static async Task<T> UntilShutdownAsync<T>(
        Func<CancellationToken, Task<T>> run, CancellationToken cancellationToken)
    {
        using var stop = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        void Stop(PosixSignalContext context)
        {
            context.Cancel = true;
            stop.Cancel();
        }
        using var interrupt = PosixSignalRegistration.Create(PosixSignal.SIGINT, Stop);
        using var terminate = PosixSignalRegistration.Create(PosixSignal.SIGTERM, Stop);

        return await run(stop.Token);
    }

    public async ValueTask DisposeAsync()
    {
        var process = Interlocked.Exchange(ref _process, null);
        _http?.Dispose();
        _http = null;
        GrpcAddress = null;
        if (process is null)
            return;
        using (process)
            await StopProcessAsync(process);
    }

    private static async Task StopProcessAsync(Process process)
    {
        try
        {
            if (!process.HasExited)
            {
                process.StandardInput.Close();
                using var timeout = new CancellationTokenSource(TimeSpan.FromMilliseconds(LauncherContract.ShutdownTimeoutMs));
                await process.WaitForExitAsync(timeout.Token);
            }
        }
        catch (OperationCanceledException)
        {
            if (!process.HasExited)
                process.Kill(entireProcessTree: true);
            await process.WaitForExitAsync();
        }
        catch (InvalidOperationException)
        {
            // The process never started.
        }
    }

    private static string Locate(string executable)
    {
        var file = OperatingSystem.IsWindows() ? executable + ".exe" : executable;
        string[] directories =
        [
            Environment.GetEnvironmentVariable("AXION_BIN_DIR") ?? "",
            AppContext.BaseDirectory,
            Path.Combine(AppContext.BaseDirectory, "runtimes", RuntimeInformation.RuntimeIdentifier, "native"),
            Path.Combine(AppContext.BaseDirectory, "runtimes", PortableRid(), "native"),
        ];
        foreach (var directory in directories.Where(d => d.Length > 0))
        {
            var path = Path.Combine(directory, file);
            if (!File.Exists(path))
                continue;
            MakeExecutable(path);
            return path;
        }
        throw new AxionStartException(
            $"{file} was not found. This platform ({RuntimeInformation.RuntimeIdentifier}) may not be packaged yet.");
    }

    private static string PortableRid()
    {
        var os = OperatingSystem.IsWindows() ? "win" : OperatingSystem.IsMacOS() ? "osx" : "linux";
        return $"{os}-{RuntimeInformation.ProcessArchitecture.ToString().ToLowerInvariant()}";
    }

    // NuGet does not preserve every execute bit.
    private static void MakeExecutable(string path)
    {
        if (OperatingSystem.IsWindows())
            return;
        const UnixFileMode execute =
            UnixFileMode.UserExecute | UnixFileMode.GroupExecute | UnixFileMode.OtherExecute;
        var mode = File.GetUnixFileMode(path);
        if ((mode & execute) == execute)
            return;
        try
        {
            File.SetUnixFileMode(path, mode | execute);
        }
        catch (Exception error) when (error is UnauthorizedAccessException or IOException)
        {
            // Not ours to change; starting the process reports it if the bit really is missing.
        }
    }

    private Process Spawn(IEnumerable<string> arguments)
    {
        var process = CreateProcess(_executable, arguments, captureOutput: true);
        process.StartInfo.Environment[LauncherContract.DatabaseUrlEnv] = _databaseUrl;
        return process;
    }

    private static Process CreateProcess(string executable, IEnumerable<string> arguments, bool captureOutput)
    {
        var start = new ProcessStartInfo(executable)
        {
            RedirectStandardInput = true,
            RedirectStandardOutput = captureOutput,
            RedirectStandardError = captureOutput,
            UseShellExecute = false,
        };
        foreach (var argument in arguments)
            start.ArgumentList.Add(argument);
        // The output is piped here; keep its colors when it ends up on a terminal.
        if (!Console.IsOutputRedirected && Environment.GetEnvironmentVariable("NO_COLOR") is null)
            start.Environment["CLICOLOR_FORCE"] = "1";
        return new Process { StartInfo = start };
    }

    private async Task RunAsync(string[] command, CancellationToken cancellationToken)
    {
        var config = await WriteConfigAsync(LauncherContract.DefaultBind, cancellationToken);
        try
        {
            using var process = Spawn([.. command, LauncherContract.ConfigArg, config]);
            process.Start();
            try
            {
                var output = process.StandardOutput.ReadToEndAsync(cancellationToken);
                var error = process.StandardError.ReadToEndAsync(cancellationToken);
                await process.WaitForExitAsync(cancellationToken);
                await output;
                if (process.ExitCode != 0)
                    throw new AxionStartException((await error).Trim());
            }
            finally
            {
                // A cancelled caller must not leave the command running.
                if (!process.HasExited)
                    process.Kill();
            }
        }
        finally
        {
            File.Delete(config);
        }
    }

    private async Task<string> WriteConfigAsync(string address, CancellationToken cancellationToken)
    {
        var schemas = new JsonArray();
        foreach (var schema in _schemas)
            schemas.Add((JsonNode?)JsonValue.Create(schema));
        var database = new JsonObject
        {
            ["driver"] = _driver,
            ["url_env"] = LauncherContract.DatabaseUrlEnv,
            ["schemas"] = schemas,
        };
        if (_namespace is not null)
            database["namespace"] = _namespace;
        if (_database is not null)
            database["database"] = _database;
        _pool?.AddTo(database);
        var config = new JsonObject
        {
            ["server"] = new JsonObject { ["bind"] = address },
            ["database"] = database,
            ["api"] = _options.ApiSection(),
        };
        var path = Path.Combine(Path.GetTempPath(), $"axion-{Guid.NewGuid():N}.json");
        await File.WriteAllTextAsync(path, config.ToJsonString(), cancellationToken);
        return path;
    }

    private static Uri ParseReadyUrl(string? raw, string label)
    {
        if (!Uri.TryCreate(raw, UriKind.Absolute, out var url)
            || url.Scheme is not ("http" or "https") || url.Host.Length == 0 || url.UserInfo.Length != 0)
            throw new AxionStartException($"Axion ready event has an invalid HTTP {label}");
        return url.Host switch
        {
            "0.0.0.0" => new UriBuilder(url) { Host = "127.0.0.1" }.Uri,
            "[::]" => new UriBuilder(url) { Host = "[::1]" }.Uri,
            _ => url,
        };
    }

    private static (Uri BaseAddress, Uri? GrpcAddress)? ReadStartupEvent(string line, string driver)
    {
        if (!line.StartsWith('{'))
            return null;
        JsonDocument document;
        try
        {
            document = JsonDocument.Parse(line);
        }
        catch (JsonException)
        {
            return null;
        }
        using var startup = document;
        var root = startup.RootElement;
        if (root.ValueKind != JsonValueKind.Object)
            return null;
        var kind = Text(root, "event");
        if (kind is not (LauncherContract.Ready or LauncherContract.StartupError))
            return null;
        var hasProtocol = root.TryGetProperty("protocol_version", out var protocol);
        if (hasProtocol
            ? protocol.ValueKind != JsonValueKind.Number || !protocol.TryGetInt32(out var number)
                || number != LauncherContract.ProtocolVersion
            : kind != LauncherContract.Ready)
            throw new AxionStartException("Unsupported Axion launcher protocol version");
        if (kind == LauncherContract.StartupError)
        {
            if (Text(root, "code") is not { Length: > 0 } code || Text(root, "message") is not { } message)
                throw new AxionStartException("Invalid Axion startup error event");
            throw new AxionStartException(message) { Code = code };
        }
        var version = Text(root, "version");
        if (hasProtocol && (Text(root, "driver") != driver || string.IsNullOrEmpty(version)))
            throw new AxionStartException("Axion ready event has an unexpected driver or missing version");
        var package = typeof(GeneratedApi).Assembly.GetName().Version!.ToString(3);
        if (version != package)
            throw new AxionStartException($"Server version {version} does not match package version {package}.");
        var baseUrl = ParseReadyUrl(Text(root, "url"), "URL");
        var grpcRaw = Text(root, "grpc_url");
        var grpcUrl = grpcRaw is not null ? ParseReadyUrl(grpcRaw, "gRPC URL") : null;
        return (baseUrl, grpcUrl);
    }

    private static string? Text(JsonElement value, string property) =>
        value.TryGetProperty(property, out var text) && text.ValueKind == JsonValueKind.String
            ? text.GetString() : null;

    private void Record(string? line, bool echo = true)
    {
        if (line is null)
            return;
        lock (_recentLog)
        {
            _recentLog.Enqueue(line);
            if (_recentLog.Count > 40)
                _recentLog.Dequeue();
        }
        if (echo)
            Log(line);
    }

    private string RecentLog()
    {
        lock (_recentLog)
            return string.Join('\n', _recentLog);
    }
}
