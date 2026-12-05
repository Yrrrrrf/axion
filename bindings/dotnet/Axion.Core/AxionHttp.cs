using System.Globalization;
using System.Net;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization.Metadata;

namespace Axion;

/// <summary>A request the server answered with an error.</summary>
public sealed class AxionException(HttpStatusCode status, string detail, string? code = null)
    : Exception($"Axion request failed with status {(int)status}: {detail}")
{
    public HttpStatusCode Status { get; } = status;
    public string? Code { get; } = code;
    public string Detail { get; } = detail;
}

/// <summary>Collection options.</summary>
public sealed record AxionList
{
    public int? Limit { get; init; }
    public int? Offset { get; init; }

    /// <summary>Comma-separated fields; prefix a field with <c>-</c> for descending order.</summary>
    public string? Sort { get; init; }

    /// <summary>Equality filters, or operator filters keyed <c>field__operator</c>.</summary>
    public IReadOnlyDictionary<string, string>? Filters { get; init; }
}

public sealed record AxionPage<T>(List<T> Rows, string? NextCursor);

/// <summary>
/// Base of generated write models. Only assigned properties are sent, so assigning <c>null</c>
/// clears a column and leaving a property alone does not touch it.
/// </summary>
public abstract class AxionWrite
{
    private readonly JsonObject _values = new();

    protected void Set(string name, string? value) => _values[name] = value is null ? null : JsonValue.Create(value);
    protected void Set(string name, bool? value) => _values[name] = value is { } v ? JsonValue.Create(v) : null;
    protected void Set(string name, long? value) => _values[name] = value is { } v ? JsonValue.Create(v) : null;
    protected void Set(string name, int? value) => _values[name] = value is { } v ? JsonValue.Create(v) : null;
    protected void Set(string name, short? value) => _values[name] = value is { } v ? JsonValue.Create(v) : null;
    protected void Set(string name, double? value) => _values[name] = value is { } v ? JsonValue.Create(v) : null;
    // Decimals and temporals travel as text, as the server sends them: no digit or offset is lost.
    protected void Set(string name, decimal? value) => Set(name, value?.ToString(CultureInfo.InvariantCulture));
    protected void Set(string name, DateOnly? value) => Set(name, value?.ToString("yyyy-MM-dd", CultureInfo.InvariantCulture));
    protected void Set(string name, TimeOnly? value) => Set(name, value?.ToString("HH:mm:ss.FFFFFFF", CultureInfo.InvariantCulture));
    protected void Set(string name, DateTime? value) => Set(name, value?.ToString("O", CultureInfo.InvariantCulture));
    protected void Set(string name, DateTimeOffset? value) => Set(name, value?.ToString("O", CultureInfo.InvariantCulture));
    protected void Set(string name, Guid? value) => _values[name] = value is { } v ? JsonValue.Create(v) : null;
    protected void Set(string name, JsonNode? value) => _values[name] = value?.DeepClone();

    public string ToJson() => _values.ToJsonString();
}

/// <summary>Runtime of the generated clients.</summary>
public static class AxionHttp
{
    public static string ListPath(string path, AxionList? options, string? cursor = null)
    {
        var query = new List<(string, string)>();
        if (options?.Limit is { } limit)
            query.Add(("limit", Format(limit)));
        if (options?.Offset is { } offset)
            query.Add(("offset", Format(offset)));
        if (options?.Sort is { } sort)
            query.Add(("sort", sort));
        foreach (var (field, value) in options?.Filters ?? new Dictionary<string, string>())
            query.Add((field, value));
        if (cursor is not null)
            query.Add(("cursor", cursor));
        return WithQuery(path, query);
    }

    public static string KeyPath(string path, object key) => $"{path}/{Uri.EscapeDataString(Format(key))}";

    public static string KeyQuery(string path, params (string Field, object Value)[] keys) =>
        WithQuery(path, keys.Select(k => (k.Field, Format(k.Value))));

    public static async Task<T> GetAsync<T>(
        HttpClient http, string path, JsonTypeInfo<T> type, CancellationToken cancellationToken)
    {
        using var response = await http.GetAsync(path, cancellationToken);
        return await ReadAsync(response, type, cancellationToken);
    }

    public static async Task<AxionPage<T>> PageAsync<T>(
        HttpClient http, string path, JsonTypeInfo<List<T>> type, CancellationToken cancellationToken)
    {
        using var response = await http.GetAsync(path, cancellationToken);
        var rows = await ReadAsync(response, type, cancellationToken);
        var next = response.Headers.TryGetValues("x-next-cursor", out var values) ? values.First() : null;
        return new AxionPage<T>(rows, next);
    }

    public static async Task<T> WriteAsync<T>(
        HttpClient http, HttpMethod method, string path, AxionWrite values, JsonTypeInfo<T> type,
        CancellationToken cancellationToken)
    {
        using var request = new HttpRequestMessage(method, path) { Content = Json(values.ToJson()) };
        using var response = await http.SendAsync(request, cancellationToken);
        return await ReadAsync(response, type, cancellationToken);
    }

    public static async Task<JsonElement> QueryAsync(
        HttpClient http, string path, JsonObject spec, CancellationToken cancellationToken)
    {
        using var response = await http.PostAsync(path, Json(spec.ToJsonString()), cancellationToken);
        await EnsureAsync(response, cancellationToken);
        await using var stream = await response.Content.ReadAsStreamAsync(cancellationToken);
        using var document = await JsonDocument.ParseAsync(stream, cancellationToken: cancellationToken);
        return document.RootElement.Clone();
    }

    public static async Task DeleteAsync(HttpClient http, string path, CancellationToken cancellationToken)
    {
        using var response = await http.DeleteAsync(path, cancellationToken);
        await EnsureAsync(response, cancellationToken);
    }

    private static StringContent Json(string body) => new(body, Encoding.UTF8, "application/json");

    private static string Format(object value) => value switch
    {
        bool flag => flag ? "true" : "false",
        DateOnly date => date.ToString("yyyy-MM-dd", CultureInfo.InvariantCulture),
        TimeOnly time => time.ToString("HH:mm:ss.FFFFFFF", CultureInfo.InvariantCulture),
        DateTime moment => moment.ToString("O", CultureInfo.InvariantCulture),
        DateTimeOffset moment => moment.ToString("O", CultureInfo.InvariantCulture),
        IFormattable formattable => formattable.ToString(null, CultureInfo.InvariantCulture),
        _ => value.ToString() ?? "",
    };

    private static string WithQuery(string path, IEnumerable<(string Name, string Value)> query)
    {
        var text = string.Join('&', query.Select(q => $"{Uri.EscapeDataString(q.Name)}={Uri.EscapeDataString(q.Value)}"));
        return text.Length == 0 ? path : $"{path}?{text}";
    }

    private static async Task EnsureAsync(HttpResponseMessage response, CancellationToken cancellationToken)
    {
        if (response.IsSuccessStatusCode)
            return;
        var body = await response.Content.ReadAsStringAsync(cancellationToken);
        string? code = null;
        try
        {
            using var doc = JsonDocument.Parse(body);
            if (doc.RootElement.ValueKind == JsonValueKind.Object
                && doc.RootElement.TryGetProperty("code", out var codeEl)
                && codeEl.ValueKind == JsonValueKind.String)
            {
                code = codeEl.GetString();
            }
        }
        catch (JsonException) { }
        throw new AxionException(response.StatusCode, body, code);
    }

    private static async Task<T> ReadAsync<T>(
        HttpResponseMessage response, JsonTypeInfo<T> type, CancellationToken cancellationToken)
    {
        await EnsureAsync(response, cancellationToken);
        await using var stream = await response.Content.ReadAsStreamAsync(cancellationToken);
        return await JsonSerializer.DeserializeAsync(stream, type, cancellationToken)
            ?? throw new AxionException(response.StatusCode, "The server returned no record.");
    }
}
