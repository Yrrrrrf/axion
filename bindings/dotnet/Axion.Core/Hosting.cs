using System.Net;
using System.Text;
using Axion;
using Microsoft.Extensions.Diagnostics.HealthChecks;
using Microsoft.Extensions.Hosting;

namespace Axion
{
    /// <summary>How <see cref="AxionHost"/> starts and keeps the server running.</summary>
    public sealed class AxionHostOptions
    {
        /// <summary>
        /// Start the server in the background, so the app listens (and answers its liveness probe)
        /// while the database is still unreachable. When false, host startup waits for the server
        /// and fails if the first attempt does.
        /// </summary>
        public bool StartInBackground { get; set; } = true;

        /// <summary>Wait before the first retry; it doubles after each failure.</summary>
        public TimeSpan RetryDelay { get; set; } = TimeSpan.FromSeconds(1);

        /// <summary>Longest wait between retries.</summary>
        public TimeSpan MaxRetryDelay { get; set; } = TimeSpan.FromSeconds(30);

        /// <summary>Receives start, retry and restart messages. Defaults to standard error.</summary>
        public Action<string> Log { get; set; } = Console.Error.WriteLine;
    }

    /// <summary>The server is not running yet, or not any more; see <see cref="AxionHost.Status"/>.</summary>
    public sealed class AxionNotReadyException(string status)
        : InvalidOperationException($"Axion is not ready: {status}.");

    /// <summary>
    /// Owns the server for the lifetime of a .NET host: starts it (retrying until the database
    /// answers), restarts it if it exits, and stops it with the host.
    /// </summary>
    public sealed class AxionHost : IHostedService, IAsyncDisposable
    {
        private readonly Func<CancellationToken, Task<GeneratedApi>> _connect;
        private readonly AxionHostOptions _options;
        private readonly TaskCompletionSource _started = new(TaskCreationOptions.RunContinuationsAsynchronously);
        private readonly CancellationTokenSource _stopping = new();
        private GeneratedApi? _api;
        private Task _supervisor = Task.CompletedTask;

        public AxionHost(Func<CancellationToken, Task<GeneratedApi>> connect, AxionHostOptions? options = null)
        {
            _connect = connect;
            _options = options ?? new();
            HttpClient = new HttpClient(new Forwarder(this)) { BaseAddress = new Uri("http://axion/") };
        }

        /// <summary>The running server.</summary>
        /// <exception cref="AxionNotReadyException">It is not running.</exception>
        public GeneratedApi Api => _api is { IsRunning: true } api ? api : throw new AxionNotReadyException(Status);

        /// <summary>
        /// Client for the server, usable from the start: requests go to whichever server process
        /// is running, and get 503 Service Unavailable while none is.
        /// </summary>
        public HttpClient HttpClient { get; }

        /// <summary>True while the server runs.</summary>
        public bool IsReady => _api?.IsRunning == true;

        /// <summary>What the host is doing: starting, waiting for the database, running, ...</summary>
        public string Status { get; private set; } = "not started";

        /// <summary>Completes when the server first runs.</summary>
        public Task WaitUntilReadyAsync(CancellationToken cancellationToken = default) =>
            _started.Task.WaitAsync(cancellationToken);

        public async Task StartAsync(CancellationToken cancellationToken)
        {
            Status = "starting";
            if (!_options.StartInBackground)
                await StartServerAsync(cancellationToken);
            _supervisor = Task.Run(() => SuperviseAsync(_stopping.Token), CancellationToken.None);
        }

        public async Task StopAsync(CancellationToken cancellationToken)
        {
            await _stopping.CancelAsync();
            try
            {
                await _supervisor.WaitAsync(cancellationToken);
            }
            catch (OperationCanceledException)
            {
            }
            await DisposeAsync();
        }

        public async ValueTask DisposeAsync()
        {
            Status = "stopped";
            if (Interlocked.Exchange(ref _api, null) is { } api)
                await api.DisposeAsync();
        }

        private async Task StartServerAsync(CancellationToken cancellationToken)
        {
            var api = await _connect(cancellationToken);
            try
            {
                await api.StartAsync(cancellationToken: cancellationToken);
            }
            catch
            {
                await api.DisposeAsync();
                throw;
            }
            _api = api;
            Status = "running";
            _started.TrySetResult();
        }

        private async Task SuperviseAsync(CancellationToken stopping)
        {
            var delay = _options.RetryDelay;
            while (!stopping.IsCancellationRequested)
            {
                if (_api is null)
                {
                    try
                    {
                        await StartServerAsync(stopping);
                        delay = _options.RetryDelay;
                    }
                    catch (OperationCanceledException) when (stopping.IsCancellationRequested)
                    {
                        return;
                    }
                    catch (Exception error)
                    {
                        var reason = error.Message.Split('\n')[0];
                        Status = $"waiting for the database ({reason})";
                        _options.Log($"axion: could not start: {reason}; retrying in {delay.TotalSeconds:0.#}s");
                        try
                        {
                            await Task.Delay(delay, stopping);
                        }
                        catch (OperationCanceledException)
                        {
                            return;
                        }
                        delay = TimeSpan.FromTicks(Math.Min(delay.Ticks * 2, _options.MaxRetryDelay.Ticks));
                        continue;
                    }
                }
                try
                {
                    await _api!.WaitForExitAsync(stopping);
                }
                catch (OperationCanceledException)
                {
                    return;
                }
                Status = "restarting";
                _options.Log("axion: the server exited unexpectedly; restarting");
                if (Interlocked.Exchange(ref _api, null) is { } exited)
                    await exited.DisposeAsync();
            }
        }

        /// <summary>Sends each request to the running server, or answers 503 while there is none.</summary>
        private sealed class Forwarder(AxionHost host) : DelegatingHandler(new SocketsHttpHandler())
        {
            protected override Task<HttpResponseMessage> SendAsync(
                HttpRequestMessage request, CancellationToken cancellationToken)
            {
                if (host._api is not { IsRunning: true } api)
                {
                    var detail = $"Axion is not ready: {host.Status}.";
                    return Task.FromResult(new HttpResponseMessage(HttpStatusCode.ServiceUnavailable)
                    {
                        RequestMessage = request,
                        Content = new StringContent(
                            $"{{\"detail\":{System.Text.Json.JsonSerializer.Serialize(detail, AxionHostJson.Default.String)}}}",
                            Encoding.UTF8, "application/problem+json"),
                    });
                }
                var target = api.BaseAddress;
                request.RequestUri = new UriBuilder(request.RequestUri!)
                {
                    Scheme = target.Scheme,
                    Host = target.Host,
                    Port = target.Port,
                }.Uri;
                return base.SendAsync(request, cancellationToken);
            }
        }
    }

    [System.Text.Json.Serialization.JsonSerializable(typeof(string))]
    internal sealed partial class AxionHostJson : System.Text.Json.Serialization.JsonSerializerContext;

    /// <summary>Healthy while the server runs and can reach its database.</summary>
    internal sealed class AxionHealthCheck(AxionHost host) : IHealthCheck
    {
        public async Task<HealthCheckResult> CheckHealthAsync(
            HealthCheckContext context, CancellationToken cancellationToken = default)
        {
            if (!host.IsReady)
                return HealthCheckResult.Unhealthy($"Axion is {host.Status}.");
            try
            {
                using var response = await host.HttpClient.GetAsync("health/ready", cancellationToken);
                return response.IsSuccessStatusCode
                    ? HealthCheckResult.Healthy()
                    : HealthCheckResult.Unhealthy($"Axion answered {(int)response.StatusCode}.");
            }
            catch (HttpRequestException error)
            {
                return HealthCheckResult.Unhealthy("Axion is not reachable.", error);
            }
        }
    }
}

namespace Microsoft.Extensions.DependencyInjection
{
    public static class AxionServiceCollectionExtensions
    {
        /// <summary>
        /// Run an Axion server with the host, register <see cref="AxionHost"/> and add the
        /// <c>axion</c> health check. By default the server starts in the background and the
        /// check is Unhealthy until it runs; see <see cref="AxionHostOptions"/>.
        /// </summary>
        public static IServiceCollection AddAxion(
            this IServiceCollection services, Func<CancellationToken, Task<GeneratedApi>> connect,
            Action<AxionHostOptions>? configure = null)
        {
            var options = new AxionHostOptions();
            configure?.Invoke(options);
            services.AddSingleton(new AxionHost(connect, options));
            services.AddHostedService(provider => provider.GetRequiredService<AxionHost>());
            services.AddHealthChecks().Add(new HealthCheckRegistration(
                "axion",
                provider => new AxionHealthCheck(provider.GetRequiredService<AxionHost>()),
                failureStatus: null,
                tags: null));
            return services;
        }
    }
}
