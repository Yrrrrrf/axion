package axion.probe

import io.github.yrrrrrf.axion.Axion
import io.github.yrrrrrf.axion.AxionOptions
import io.github.yrrrrrf.axion.Driver

fun main() {
    val driver = Driver.valueOf(System.getenv("AXION_TEST_DRIVER").uppercase())
    val surreal = driver == Driver.SURREALQL
    val settings = if (surreal) {
        mapOf("exclude_resources" to System.getenv("AXION_TEST_EXCLUDE_RESOURCES").split(','))
    } else {
        emptyMap()
    }
    Axion.start(AxionOptions(
        driver = driver,
        databaseUrl = System.getenv("DATABASE_URL"),
        namespace = System.getenv("SURREAL_NAMESPACE").takeIf { surreal },
        database = System.getenv("AHUB_DATABASE").takeIf { surreal },
        grpcListen = "127.0.0.1:0",
        settings = settings,
    )).use { server ->
        println("""{"url":"${server.baseUrl}","grpc_url":"${server.grpcUrl}"}""")
        System.out.flush()
        System.`in`.transferTo(java.io.OutputStream.nullOutputStream())
    }
}
