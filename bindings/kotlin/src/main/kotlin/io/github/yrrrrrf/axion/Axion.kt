package io.github.yrrrrrf.axion

import com.google.gson.GsonBuilder
import com.google.gson.JsonElement
import com.google.gson.JsonObject
import com.google.gson.JsonParseException
import com.google.gson.JsonPrimitive
import com.google.gson.Strictness
import java.io.IOException
import java.net.URI
import java.net.URISyntaxException
import java.net.http.HttpClient
import java.nio.file.Files
import java.nio.file.Path
import java.time.Duration
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ExecutionException
import java.util.concurrent.TimeUnit.MILLISECONDS
import java.util.concurrent.TimeoutException
import kotlin.concurrent.thread

enum class Driver(internal val cliName: String) {
    POSTGRES("postgres"),
    MSSQL("mssql"),
    SQLITE("sqlite"),
    TURSO("turso"),
    SURREALQL("surrealql"),
}

class AxionOptions(
    val driver: Driver,
    val databaseUrl: String,
    val schemas: List<String> = emptyList(),
    val namespace: String? = null,
    val database: String? = null,
    val listen: String = LauncherContract.DefaultBind,
    val grpcListen: String? = null,
    val settings: Map<String, Any?> = emptyMap(),
    val details: Boolean = false,
    val summary: Boolean = false,
    val logFilter: String = LauncherContract.DefaultLogFilter,
    val executable: Path? = null,
)

class AxionStartException @JvmOverloads constructor(
    message: String,
    val code: String? = null,
    cause: Throwable? = null,
) : RuntimeException(message, cause) {
    val isAddressInUse: Boolean
        get() = code?.let { it == LauncherContract.AddressInUse }
            ?: (message.orEmpty().contains("address already in use", ignoreCase = true) ||
                message.orEmpty().contains("EADDRINUSE", ignoreCase = true))
}

class AxionServer internal constructor(
    private val process: Process,
    val baseUrl: URI,
    val grpcUrl: URI?,
) : AutoCloseable {
    val pid: Long get() = process.pid()
    val httpClient: HttpClient get() = sharedHttpClient

    @Throws(InterruptedException::class)
    fun waitForExit(): Int = process.waitFor()

    @Synchronized
    override fun close() = stopProcess(process)
}

object Axion {
    @JvmStatic
    fun docsPreset(name: String): Map<String, Boolean> = LauncherContract.DocsPresets.getValue(name).toMap()

    @JvmStatic
    fun start(driver: Driver, databaseUrl: String): AxionServer = start(AxionOptions(driver, databaseUrl))

    /** Wait for readiness. Interrupting this thread during startup stops the child. */
    @JvmStatic
    fun start(options: AxionOptions): AxionServer {
        require(options.databaseUrl.isNotBlank()) { "Axion requires a database URL" }
        var process: Process? = null
        try {
            return withTempDirectory { directory ->
                val config = directory.resolve("server.json")
                Files.writeString(config, json.toJson(mapOf(
                    "server" to mapOf("bind" to options.listen),
                    "database" to mapOf(
                        "driver" to options.driver.cliName,
                        "url_env" to LauncherContract.DatabaseUrlEnv,
                        "schemas" to options.schemas,
                        "namespace" to options.namespace,
                        "database" to options.database,
                    ),
                    "api" to options.settings,
                )))
                val command = buildList {
                    add(executable(directory, options.executable))
                    addAll(LauncherContract.Args)
                    addAll(listOf(
                        LauncherContract.ConfigArg, config.toString(),
                        LauncherContract.LanguageArg, "kotlin",
                        LauncherContract.LogFilterArg, options.logFilter,
                    ))
                    options.grpcListen?.let { addAll(listOf(LauncherContract.GrpcBindArg, it)) }
                    if (options.details) add(LauncherContract.DetailsArg)
                    if (options.summary) add(LauncherContract.SummaryArg)
                }
                val builder = ProcessBuilder(command)
                builder.environment()[LauncherContract.DatabaseUrlEnv] = options.databaseUrl
                val child = builder.start().also { process = it }
                val ready = readStartup(child, options.driver)
                AxionServer(child, ready.url, ready.grpcUrl)
            }
        } catch (error: Throwable) {
            process?.let(::stopProcess)
            throw when (error) {
                is InterruptedException -> {
                    Thread.currentThread().interrupt()
                    AxionStartException("Axion startup was interrupted", cause = error)
                }
                is TimeoutException -> AxionStartException("Axion did not report readiness in time", cause = error)
                is IOException -> AxionStartException("Could not launch Axion: ${error.message}", cause = error)
                else -> error
            }
        }
    }

    /** Run the Rust CLI's shared foreground example. */
    @JvmStatic
    @Throws(IOException::class, InterruptedException::class)
    fun runFull(args: List<String>): Int = withTempDirectory { directory ->
        val process = ProcessBuilder(
            listOf(executable(directory, null), LauncherContract.FullCommand,
                LauncherContract.LanguageArg, "kotlin", LauncherContract.StdinCloseArg) + args,
        ).redirectOutput(ProcessBuilder.Redirect.INHERIT)
            .redirectError(ProcessBuilder.Redirect.INHERIT)
            .start()
        val hook = Thread({
            stopProcess(process)
            directory.toFile().deleteRecursively()
        }, "axion-shutdown")
        try {
            Runtime.getRuntime().addShutdownHook(hook)
            process.waitFor()
        } finally {
            try {
                Runtime.getRuntime().removeShutdownHook(hook)
            } catch (_: IllegalStateException) {
                // A terminating JVM is already running its hooks.
            }
            stopProcess(process)
        }
    }
}

private val json = GsonBuilder().setStrictness(Strictness.STRICT).create()
private val sharedHttpClient by lazy {
    HttpClient.newBuilder().connectTimeout(Duration.ofSeconds(30)).build()
}

private data class Ready(val url: URI, val grpcUrl: URI?)

private fun readStartup(process: Process, driver: Driver): Ready {
    val ready = CompletableFuture<Ready>()
    val diagnostics = ArrayDeque<String>()
    thread(name = "axion-stderr", isDaemon = true) {
        process.errorStream.bufferedReader(Charsets.UTF_8).useLines { lines ->
            lines.forEach { line ->
                synchronized(diagnostics) {
                    if (diagnostics.size == 25) diagnostics.removeFirst()
                    diagnostics.addLast(line.takeLast(320))
                }
                System.err.println(line)
            }
        }
    }
    thread(name = "axion-stdout", isDaemon = true) {
        try {
            process.inputStream.bufferedReader(Charsets.UTF_8).useLines { lines ->
                lines.forEach { line ->
                    val event = try {
                        if (ready.isDone) null else startupEvent(line, driver)
                    } catch (error: AxionStartException) {
                        ready.completeExceptionally(error)
                        return@forEach
                    }
                    if (event != null) ready.complete(event) else System.out.println(line)
                }
            }
        } catch (error: IOException) {
            ready.completeExceptionally(AxionStartException("Could not read Axion startup output", cause = error))
        } finally {
            val detail = synchronized(diagnostics) { diagnostics.joinToString("\n") }
            ready.completeExceptionally(AxionStartException(
                listOf("Axion exited before readiness", detail).filter { it.isNotBlank() }.joinToString("\n"),
            ))
        }
    }
    return try {
        ready.get(LauncherContract.StartupTimeoutMs.toLong(), MILLISECONDS)
    } catch (error: ExecutionException) {
        throw error.cause ?: error
    }
}

private fun startupEvent(line: String, driver: Driver): Ready? {
    if (!line.startsWith("{")) return null
    val event = try {
        json.fromJson(line, JsonObject::class.java)
    } catch (_: JsonParseException) {
        return null
    }
    val kind = event.get("event").stringValue()
    if (kind != LauncherContract.Ready && kind != LauncherContract.StartupError) return null
    val protocol = event.get("protocol_version")
    val legacy = kind == LauncherContract.Ready && protocol == null
    if (!legacy && ((protocol as? JsonPrimitive)?.isNumber != true ||
            protocol.asString != LauncherContract.ProtocolVersion.toString())
    ) {
        throw AxionStartException("Unsupported Axion launcher protocol version")
    }
    if (kind == LauncherContract.StartupError) {
        val code = event.get("code").stringValue()?.takeIf { it.isNotEmpty() }
        val message = event.get("message").stringValue()
        if (code == null || message == null) throw AxionStartException("Invalid Axion startup error event")
        throw AxionStartException(message, code)
    }
    if (!legacy && (event.get("driver").stringValue() != driver.cliName ||
            event.get("version").stringValue().isNullOrEmpty())
    ) {
        throw AxionStartException("Axion ready event has an unexpected driver or missing version")
    }
    val grpcUrl = event.get("grpc_url")?.takeUnless { it.isJsonNull }
    return Ready(
        readyUrl(event.get("url"), "URL"),
        grpcUrl?.let { readyUrl(it, "gRPC URL") },
    )
}

private fun JsonElement?.stringValue(): String? =
    (this as? JsonPrimitive)?.takeIf { it.isString }?.asString

private fun readyUrl(value: JsonElement?, label: String): URI {
    val raw = value.stringValue()
    val uri = try {
        raw?.let(::URI)
    } catch (_: URISyntaxException) {
        null
    }
    if (uri?.host == null || uri.scheme !in listOf("http", "https") ||
        uri.userInfo != null || uri.port > 65535
    ) {
        throw AxionStartException("Axion ready event has an invalid HTTP $label")
    }
    val loopback = when (uri.host) {
        "0.0.0.0" -> "127.0.0.1"
        "[::]" -> "[::1]"
        else -> return uri
    }
    return URI(uri.scheme, null, loopback, uri.port, uri.path, uri.query, uri.fragment)
}

private inline fun <T> withTempDirectory(action: (Path) -> T): T {
    val directory = Files.createTempDirectory("axion-")
    try {
        return action(directory)
    } finally {
        directory.toFile().deleteRecursively()
    }
}

private fun executable(directory: Path, override: Path?): String {
    if (override != null) return override.toString()
    System.getenv("AXION_BIN")?.takeIf { it.isNotEmpty() }?.let { return it }
    if (System.getProperty("os.name") != "Linux" || System.getProperty("os.arch") !in listOf("amd64", "x86_64")) {
        throw AxionStartException("The bundled Axion executable requires Linux x64. Set AXION_BIN for this platform.")
    }
    val path = directory.resolve("axion")
    val resource = Axion::class.java.getResourceAsStream("linux-x64/axion")
        ?: throw AxionStartException("The bundled Axion executable is missing. Set AXION_BIN or build the package.")
    resource.use { Files.copy(it, path) }
    if (!path.toFile().setExecutable(true, true)) throw IOException("Could not make $path executable")
    return path.toString()
}

private fun stopProcess(process: Process) {
    try {
        process.outputStream.close()
    } catch (_: IOException) {
        // The child may already have closed its stdin.
    }
    try {
        if (process.waitFor(LauncherContract.ShutdownTimeoutMs.toLong(), MILLISECONDS)) return
    } catch (_: InterruptedException) {
        Thread.currentThread().interrupt()
    }
    process.destroyForcibly().onExit().join()
}
