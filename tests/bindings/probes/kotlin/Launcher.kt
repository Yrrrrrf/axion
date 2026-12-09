package axion.probe

import io.github.yrrrrrf.axion.Axion
import io.github.yrrrrrf.axion.AxionOptions
import io.github.yrrrrrf.axion.AxionStartException
import io.github.yrrrrrf.axion.Driver
import kotlin.system.exitProcess

fun main() {
    val case = System.getenv("AXION_TEST_CASE")
    val surreal = case == "surreal"
    val grpc = case == "grpc" || case == "grpc-url"
    try {
        Axion.start(AxionOptions(
            driver = if (surreal) Driver.SURREALQL else Driver.MSSQL,
            databaseUrl = System.getenv("DATABASE_URL"),
            namespace = "test_ns".takeIf { surreal },
            database = "test_db".takeIf { surreal },
            grpcListen = "127.0.0.1:0".takeIf { grpc },
        )).use { server ->
            check(!grpc || server.grpcUrl.toString() == "http://[::1]:54321")
            println(server.baseUrl)
        }
    } catch (error: AxionStartException) {
        System.err.println(error.message)
        System.err.println("occupied=${error.isAddressInUse}")
        exitProcess(1)
    }
}
