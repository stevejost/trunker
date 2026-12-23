package com.stevejost.trunker;

import static org.testng.Assert.assertEquals;
import static org.testng.Assert.assertTrue;

import java.io.File;
import java.io.IOException;
import java.nio.file.Files;
import org.testng.annotations.BeforeMethod;
import org.testng.annotations.Test;

public class BoundedLogTest {

    private File directory;

    @BeforeMethod
    public void newDirectory() throws IOException {
        directory = Files.createTempDirectory("log").toFile();
        directory.deleteOnExit();
    }

    @Test
    public void keepsLinesInOrderAcrossProcesses() throws IOException {
        assertEquals(new BoundedLog(directory, 1000).read(), "");
        new BoundedLog(directory, 1000).append("one");
        new BoundedLog(directory, 1000).append("two");
        assertEquals(new BoundedLog(directory, 1000).read(), "one\ntwo\n");
    }

    @Test
    public void dropsTheOldestAndKeepsAtLeastHalf() throws IOException {
        BoundedLog log = new BoundedLog(directory, 100);
        for (int line = 1000; line < 1200; line += 1) log.append(String.valueOf(line)); // 5 bytes each
        String kept = log.read();
        assertTrue(kept.length() > 100 && kept.length() <= 200, "kept " + kept.length());
        assertTrue(kept.endsWith("1198\n1199\n"));
        int first = Integer.parseInt(kept.substring(0, 4));
        assertEquals(kept.length(), (1200 - first) * 5);
    }

    @Test
    public void clears() throws IOException {
        BoundedLog log = new BoundedLog(directory, 10);
        for (int line = 0; line < 9; line += 1) log.append("line");
        log.clear();
        assertEquals(log.read(), "");
        log.append("new");
        assertEquals(log.read(), "new\n");
    }
}
