# Axion for Kotlin and Java

The JVM binding starts Axion's Rust server and exposes its HTTP and optional gRPC
addresses. The Maven package includes a Linux x64 glibc executable with PostgreSQL,
SQLite, SQL Server, SurrealDB, and Turso enabled. It runs on JDK 17 or later.

## Install locally

With a JDK and Gradle 8.14, run `just pkg-bindings kotlin` from the Axion checkout.
The recipe writes a Maven repository to `bindings/dist/maven`. Add it to your project.

```kotlin
repositories {
    maven { url = uri("/path/to/axion/bindings/dist/maven") }
    mavenCentral()
}

dependencies {
    implementation("io.github.yrrrrrf:axion-kotlin:0.0.6")
}
```

Maven projects can use the same coordinates with a `file:///path/to/axion/bindings/dist/maven`
repository. The package metadata declares its JVM dependencies.

## Kotlin

```kotlin
import io.github.yrrrrrf.axion.Axion
import io.github.yrrrrrf.axion.AxionOptions
import io.github.yrrrrrf.axion.Driver
import java.net.http.HttpRequest
import java.net.http.HttpResponse

val options = AxionOptions(
    driver = Driver.POSTGRES,
    databaseUrl = checkNotNull(System.getenv("DATABASE_URL")),
    schemas = listOf("public"),
    grpcListen = "127.0.0.1:0",
)
Axion.start(options).use { server ->
    val request = HttpRequest.newBuilder(server.baseUrl.resolve("/public/items")).build()
    val response = server.httpClient.send(request, HttpResponse.BodyHandlers.ofString())
    println(response.body())
    println(server.grpcUrl)
}
```

## Java

```java
import io.github.yrrrrrf.axion.Axion;
import io.github.yrrrrrf.axion.Driver;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;

try (var server = Axion.start(Driver.POSTGRES, System.getenv("DATABASE_URL"))) {
    var request = HttpRequest.newBuilder(server.getBaseUrl().resolve("/health/ready")).build();
    var response = server.getHttpClient().send(request, HttpResponse.BodyHandlers.ofString());
    System.out.println(response.statusCode());
}
```

`Axion.start` waits for the ready event and uses a free loopback port by default.
For SurrealDB, set `Driver.SURREALQL`, `namespace`, and `database` in `AxionOptions`.
The `settings` map accepts the keys in the [API settings schema](../dotnet/settings.schema.json).
Use `Axion.docsPreset("scalar_only")` or another preset as the value of `docs`.
`AxionOptions.executable` or `AXION_BIN` can select a current local Axion executable.

The [foreground example](examples/full.kt) calls `Axion.runFull` and accepts the same
arguments as [`axion full`](../../docs/cli.md).
