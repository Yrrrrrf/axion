using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace Axion;

/// <summary>The server could not be started or reached.</summary>
public sealed class AxionStartException(string message) : Exception(message)
{
    /// <summary>True when the requested address was already taken.</summary>
    public bool AddressInUse => Message.Contains("failed to bind listener", StringComparison.Ordinal);
}

/// <summary>
/// An Axion server for one database, run as a child process. Driver packages add the
/// <c>Connect…Async</c> methods.
/// </summary>
public sealed class GeneratedApi : IAsyncDisposable
{
    private const string UrlVariable = "AXION_DATABASE_URL";
    private static readonly TimeSpan StartTimeout = TimeSpan.FromSeconds(60);

    private readonly string _executable;
    private readonly string _driver;
    private readonly string _databaseUrl;
    private readonly string[] _schemas;
    private readonly GeneratedOptions _options;
    private readonly PoolConfig? _pool;
    private readonly Queue<string> _recentLog = new();
    private Process? _process;
    private HttpClient? _http;
    private bool _details;

    private GeneratedApi(
        string executable, string driver, string databaseUrl, string[] schemas,
        GeneratedOptions options, PoolConfig? pool)
    {
        _executable = executable;
        _driver = driver;
        _databaseUrl = databaseUrl;
        _schemas = schemas;
        _options = options;
        _pool = pool;
    }

    /// <summary>Receives the server's log lines. Defaults to standard error.</summary>
    public Action<string> Log { get; set; } = Console.Error.WriteLine;

    /// <summary>Client whose base address is the running server.</summary>
    public HttpClient HttpClient =>
        _http ?? throw new InvalidOperationException("Call StartAsync or ServeAsync first.");

    public Uri BaseAddress => HttpClient.BaseAddress!;

    /// <summary>True while the server process is alive.</summary>
    public bool IsRunning => _process is { HasExited: false };

    /// <summary>
    /// For driver packages: check that the database is reachable with
    /// <paramref name="executable"/> and return a server that is not yet listening.
    /// </summary>
    public static async Task<GeneratedApi> ConnectAsync(
        string executable, string driver, string databaseUrl, string[]? schemas = null,
        GeneratedOptions? options = null, PoolConfig? pool = null,
        CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(databaseUrl);
        var api = new GeneratedApi(
            Locate(executable), driver, databaseUrl, schemas ?? [], options ?? new(), pool);
        await api.RunAsync(["db", "check"], cancellationToken);
        return api;
    }

    /// <summary>Print enums, tables (with C# types), routines, routes and counts when the server starts.</summary>
    public void PrintDetails() => _details = true;

    /// <summary>Start listening and return once the server accepts requests.</summary>
    /// <remarks>Quiet unless <see cref="PrintDetails"/> was called: the address is usually private.</remarks>
    public Task StartAsync(string address = "127.0.0.1:0", CancellationToken cancellationToken = default) =>
        StartCoreAsync(address, links: false, cancellationToken);

    private async Task StartCoreAsync(string address, bool links, CancellationToken cancellationToken)
    {
        if (_process is not null)
            throw new InvalidOperationException("The server was already started.");

        var config = await WriteConfigAsync(address, cancellationToken);
        var arguments = new List<string>
        {
            "serve", "--config", config, "--ready-json", "--exit-on-stdin-close",
            "--log-level", _options.LogFilterValue, "--types", "csharp",
        };
        if (_details)
            arguments.Add("--details");
        if (links)
            arguments.Add("--summary");

        var ready = new TaskCompletionSource<string>(TaskCreationOptions.RunContinuationsAsynchronously);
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
            if (e.Data.StartsWith("{\"", StringComparison.Ordinal) && e.Data.Contains("\"ready\""))
            {
                Release();
                ready.TrySetResult(e.Data);
                return;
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
            var line = await ready.Task.WaitAsync(StartTimeout, cancellationToken);
            _http = Client(line);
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
    public async Task ServeAsync(string address = "127.0.0.1:8000", CancellationToken cancellationToken = default)
    {
        using var stop = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        void Stop(PosixSignalContext context)
        {
            context.Cancel = true;
            stop.Cancel();
        }
        using var interrupt = PosixSignalRegistration.Create(PosixSignal.SIGINT, Stop);
        using var terminate = PosixSignalRegistration.Create(PosixSignal.SIGTERM, Stop);

        await StartCoreAsync(address, links: true, stop.Token);
        try
        {
            await WaitForExitAsync(stop.Token);
        }
        catch (OperationCanceledException)
        {
        }
        await DisposeAsync();
    }

    public async ValueTask DisposeAsync()
    {
        var process = Interlocked.Exchange(ref _process, null);
        _http?.Dispose();
        _http = null;
        if (process is null)
            return;
        try
        {
            if (!process.HasExited)
            {
                process.StandardInput.Close();
                using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(10));
                await process.WaitForExitAsync(timeout.Token);
            }
        }
        catch (OperationCanceledException)
        {
            process.Kill(entireProcessTree: true);
        }
        catch (InvalidOperationException)
        {
            // The process never started.
        }
        process.Dispose();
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
        var start = new ProcessStartInfo(_executable)
        {
            RedirectStandardInput = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            UseShellExecute = false,
        };
        foreach (var argument in arguments)
            start.ArgumentList.Add(argument);
        // The output is piped here; keep its colors when it ends up on a terminal.
        if (!Console.IsOutputRedirected && Environment.GetEnvironmentVariable("NO_COLOR") is null)
            start.Environment["CLICOLOR_FORCE"] = "1";
        // The URL travels in the environment so no password is written to disk.
        start.Environment[UrlVariable] = _databaseUrl;
        return new Process { StartInfo = start };
    }

    private async Task RunAsync(string[] command, CancellationToken cancellationToken)
    {
        var config = await WriteConfigAsync("127.0.0.1:0", cancellationToken);
        try
        {
            using var process = Spawn([.. command, "--config", config]);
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
            ["url_env"] = UrlVariable,
            ["schemas"] = schemas,
        };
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

    private static HttpClient Client(string readyLine)
    {
        using var ready = JsonDocument.Parse(readyLine);
        var version = ready.RootElement.GetProperty("version").GetString()!;
        var package = typeof(GeneratedApi).Assembly.GetName().Version!.ToString(3);
        if (version != package)
            throw new AxionStartException($"Server version {version} does not match package version {package}.");
        var url = new UriBuilder(ready.RootElement.GetProperty("url").GetString()!);
        // A wildcard bind address is not something a client can connect to.
        if (url.Host is "0.0.0.0")
            url.Host = "127.0.0.1";
        else if (url.Host is "[::]")
            url.Host = "[::1]";
        return new HttpClient { BaseAddress = url.Uri };
    }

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
