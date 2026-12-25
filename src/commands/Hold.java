import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;

/**
 * Loaded into a server's JVM before the server is stopped. A JVM that ends takes the box and its files
 * with it. This one says when it is about to (everything is saved and closed by then), and waits.
 */
public class Hold {
    private static final long LONGEST_MS = 15 * 60 * 1000;

    public static void agentmain(String dir) {
        Path stopped = Path.of(dir, "stopped");
        Runtime.getRuntime().addShutdownHook(new Thread(() -> {
            try {
                String now = Long.toString(System.currentTimeMillis() / 1000);
                Files.writeString(stopped, now, StandardOpenOption.CREATE_NEW);
                for (long ms = 0; ms < LONGEST_MS; ms += 100) {
                    Thread.sleep(100);
                }
            } catch (Exception e) {
                // Another one of these waits already.
            }
        }));
    }
}
