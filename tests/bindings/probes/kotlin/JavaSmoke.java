package axion.probe;

import io.github.yrrrrrf.axion.Axion;
import io.github.yrrrrrf.axion.AxionServer;
import io.github.yrrrrrf.axion.Driver;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;

public final class JavaSmoke {
    public static void main(String[] args) throws Exception {
        long pid;
        try (AxionServer server = Axion.start(Driver.SQLITE, args[0])) {
            pid = server.getPid();
            var request = HttpRequest.newBuilder(server.getBaseUrl().resolve("/main/items")).build();
            var response = server.getHttpClient().send(request, HttpResponse.BodyHandlers.ofString());
            if (response.statusCode() != 200 || !response.body().contains("Sample item")) {
                throw new AssertionError(response.statusCode() + " " + response.body());
            }
        }
        if (ProcessHandle.of(pid).map(ProcessHandle::isAlive).orElse(false)) {
            throw new AssertionError("Axion is still running after close()");
        }
        System.out.println("Java consumer read SQLite and shut down Axion");
    }
}
