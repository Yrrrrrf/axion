using Axion;
using Microsoft.Extensions.Diagnostics.HealthChecks;
using Microsoft.Extensions.Hosting;

namespace Axion
{
    /// <summary>Owns the server for the lifetime of a .NET host.</summary>
    public sealed class AxionHost(Func<CancellationToken, Task<GeneratedApi>> connect)
        : IHostedService, IAsyncDisposable
    {
        private GeneratedApi? _api;

        public GeneratedApi Api => _api ?? throw new InvalidOperationException("Axion has not started yet.");

        /// <summary>Client whose base address is the running server.</summary>
        public HttpClient HttpClient => Api.HttpClient;

        public async Task StartAsync(CancellationToken cancellationToken)
        {
            var api = await connect(cancellationToken);
            await api.StartAsync(cancellationToken: cancellationToken);
            _api = api;
        }

        public Task StopAsync(CancellationToken cancellationToken) => DisposeAsync().AsTask();

        public ValueTask DisposeAsync() => Interlocked.Exchange(ref _api, null)?.DisposeAsync() ?? default;
    }

    /// <summary>Healthy while the server runs and can reach its database.</summary>
    internal sealed class AxionHealthCheck(AxionHost host) : IHealthCheck
    {
        public async Task<HealthCheckResult> CheckHealthAsync(
            HealthCheckContext context, CancellationToken cancellationToken = default)
        {
            try
            {
                using var response = await host.HttpClient.GetAsync("health/ready", cancellationToken);
                return response.IsSuccessStatusCode
                    ? HealthCheckResult.Healthy()
                    : HealthCheckResult.Unhealthy($"Axion answered {(int)response.StatusCode}.");
            }
            catch (Exception error) when (error is HttpRequestException or InvalidOperationException)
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
        /// Start an Axion server with the host, register <see cref="AxionHost"/> and add the
        /// <c>axion</c> health check.
        /// </summary>
        public static IServiceCollection AddAxion(
            this IServiceCollection services, Func<CancellationToken, Task<GeneratedApi>> connect)
        {
            services.AddSingleton(new AxionHost(connect));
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
