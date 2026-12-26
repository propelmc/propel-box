import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;

/**
 * Loaded into a server's JVM before the server is stopped. A JVM that ends takes the box and its files
 * with it. This one says when it is about to (everything is saved and closed by then), and waits, if the
 * server is stopped for its files: the folder has a file "hold" then. Whatever goes wrong here, it waits:
 * these files may be the only ones.
 */
public class Hold {
    private static final int SECONDS = 900;

    public static void agentmain(String dir) {
        Path time = Path.of(dir, "time");
        Runtime.getRuntime().addShutdownHook(new Thread(() -> {
            if (Files.notExists(Path.of(dir, "hold"))) {
                return;
            }
            long end = System.nanoTime() + SECONDS * 1_000_000_000L;
            try {
                // Over the digits that are there: a full /tmp has no room for more.
                String now = Long.toString(System.currentTimeMillis() / 1000);
                Files.writeString(time, now, StandardOpenOption.WRITE);
            } catch (Throwable e) {
                // Then it isn't known since when.
            }
            try {
                Files.move(time, Path.of(dir, "stopped"));
            } catch (Throwable e) {
                // Another one of these has done it.
            }
            while (System.nanoTime() < end) {
                try {
                    Thread.sleep(100);
                } catch (Throwable e) {
                    // Not yet.
                }
            }
        }));
    }
}
