using System.Text.Json.Nodes;

namespace Axion;

/// <summary>
/// Server options. The builder methods are generated from the Rust <c>ServerSettings</c>; an
/// option that is never set keeps the server's default.
/// </summary>
public sealed partial class GeneratedOptions
{
    private readonly JsonObject _api = new();

    /// <summary>Log filter of the server process, such as <c>info,tower_http=info</c>.</summary>
    internal string LogFilterValue { get; private set; } = LauncherContract.DefaultLogFilter;

    private GeneratedOptions Set(string name, JsonNode? value)
    {
        _api[name] = value;
        return this;
    }

    private static JsonArray Strings(string[] values)
    {
        var array = new JsonArray();
        foreach (var value in values)
            array.Add((JsonNode?)JsonValue.Create(value));
        return array;
    }

    /// <summary>Default and largest page size, as <c>limits</c> does in Rust.</summary>
    public GeneratedOptions Limits(long defaultLimit, long maxLimit) =>
        DefaultLimit(defaultLimit).MaxLimit(maxLimit);

    public GeneratedOptions LogFilter(string filter)
    {
        LogFilterValue = filter;
        return this;
    }

    internal JsonObject ApiSection() => (JsonObject)_api.DeepClone();
}

/// <summary>Connection pool settings. Unset values keep the driver's defaults.</summary>
public sealed record PoolConfig
{
    public int? MaxConnections { get; init; }
    public int? MinConnections { get; init; }
    public int? AcquireTimeoutSecs { get; init; }
    public int? IdleTimeoutSecs { get; init; }
    public bool? TestBeforeAcquire { get; init; }

    internal void AddTo(JsonObject database)
    {
        if (MaxConnections is { } max)
            database["max_connections"] = max;
        if (MinConnections is { } min)
            database["min_connections"] = min;
        if (AcquireTimeoutSecs is { } acquire)
            database["acquire_timeout_secs"] = acquire;
        if (IdleTimeoutSecs is { } idle)
            database["idle_timeout_secs"] = idle;
        if (TestBeforeAcquire is { } test)
            database["test_before_acquire"] = test;
    }
}
