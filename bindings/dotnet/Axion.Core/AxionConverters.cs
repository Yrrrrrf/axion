using System.Globalization;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace Axion;

// Timestamps as databases store them: ISO 8601 from PostgreSQL and SQL Server, and whatever text
// SQLite holds, such as `2024-05-01 10:00:00` with a space. System.Text.Json accepts only the
// first; these accept both and write ISO 8601 round-trip text.

/// <summary>Reads any ISO 8601-like timestamp; writes the round-trip format.</summary>
public sealed class AxionDateTimeConverter : JsonConverter<DateTime>
{
    /// <remarks>Text with an offset or <c>Z</c> is returned in UTC; text without one, unspecified.</remarks>
    public override DateTime Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
    {
        var text = reader.GetString() ?? "";
        var parsed = DateTimeOffset.Parse(
            text, CultureInfo.InvariantCulture, DateTimeStyles.AssumeUniversal | DateTimeStyles.AllowWhiteSpaces);
        return HasOffset(text) ? parsed.UtcDateTime : parsed.DateTime;
    }

    // An offset follows the time: Z, or a sign after the T or space that starts the time.
    private static bool HasOffset(string text)
    {
        var value = text.AsSpan().Trim();
        var start = value.IndexOfAny('T', ' ');
        if (start < 0)
            return false;
        var time = value[(start + 1)..];
        return time.EndsWith("Z", StringComparison.OrdinalIgnoreCase) || time.IndexOfAny('+', '-') >= 0;
    }

    public override void Write(Utf8JsonWriter writer, DateTime value, JsonSerializerOptions options) =>
        writer.WriteStringValue(value.ToString("O", CultureInfo.InvariantCulture));
}

/// <summary>Reads any ISO 8601-like timestamp, as UTC when it has no offset; writes the round-trip format.</summary>
public sealed class AxionDateTimeOffsetConverter : JsonConverter<DateTimeOffset>
{
    public override DateTimeOffset Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) =>
        DateTimeOffset.Parse(
            reader.GetString() ?? "", CultureInfo.InvariantCulture,
            DateTimeStyles.AssumeUniversal | DateTimeStyles.AllowWhiteSpaces);

    public override void Write(Utf8JsonWriter writer, DateTimeOffset value, JsonSerializerOptions options) =>
        writer.WriteStringValue(value.ToString("O", CultureInfo.InvariantCulture));
}
