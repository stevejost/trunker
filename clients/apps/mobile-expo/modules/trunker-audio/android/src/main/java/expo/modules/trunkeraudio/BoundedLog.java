package expo.modules.trunkeraudio;

import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.nio.file.StandardOpenOption;

/** Lines of text in two files of limited size: when the newer is full, the older goes. Survives the process. */
final class BoundedLog {

    private final Path newer;
    private final Path older;
    private final int halfBytes;

    BoundedLog(File directory, int halfBytes) {
        newer = directory.toPath().resolve("diagnostics.1.log");
        older = directory.toPath().resolve("diagnostics.0.log");
        this.halfBytes = halfBytes;
    }

    synchronized void append(String line) throws IOException {
        byte[] bytes = (line + "\n").getBytes(StandardCharsets.UTF_8);
        if (Files.exists(newer) && Files.size(newer) + bytes.length > halfBytes) {
            Files.move(newer, older, StandardCopyOption.REPLACE_EXISTING);
        }
        Files.write(newer, bytes, StandardOpenOption.CREATE, StandardOpenOption.APPEND);
    }

    /** Everything kept, oldest first. */
    synchronized String read() throws IOException {
        return text(older) + text(newer);
    }

    synchronized void clear() throws IOException {
        Files.deleteIfExists(older);
        Files.deleteIfExists(newer);
    }

    private static String text(Path path) throws IOException {
        return Files.exists(path) ? new String(Files.readAllBytes(path), StandardCharsets.UTF_8) : "";
    }
}
