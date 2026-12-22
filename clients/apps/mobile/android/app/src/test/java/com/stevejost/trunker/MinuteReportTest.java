package com.stevejost.trunker;

import static org.testng.Assert.assertEquals;
import static org.testng.Assert.assertNull;

import org.testng.annotations.Test;

public class MinuteReportTest {

    private static MinuteReport.Beat beat(int lateMs, int samples) {
        return new MinuteReport.Beat(lateMs, "visible", "open", 0, "running", samples);
    }

    @Test
    public void sumsUpTheBeatsOfOneMinute() {
        MinuteReport report = new MinuteReport(1_000, 500);
        report.beat(beat(10, 40_000), 6_000);
        report.beat(beat(700, 40_000), 11_000);
        report.beat(beat(20, 40_000), 16_000);
        MinuteReport.Line line = report.take(61_000, 60_500);
        assertEquals(line, new MinuteReport.Line(0, 45_000, 3, 700, 120_000, beat(20, 40_000)));
        assertEquals(report.take(121_000, 120_500), new MinuteReport.Line(0, 105_000, 0, 0, 0, beat(20, 40_000)));
    }

    @Test
    public void tellsHowLongTheProcessorSlept() {
        MinuteReport report = new MinuteReport(0, 0);
        assertEquals(report.take(300_000, 60_000).sleptMs(), 240_000);
        assertEquals(report.take(360_000, 120_000).sleptMs(), 0);
    }

    @Test
    public void aPageThatNeverReportedHasNoLastBeat() {
        MinuteReport.Line line = new MinuteReport(0, 0).take(60_000, 60_000);
        assertNull(line.last());
        assertEquals(line.beatAgeMs(), 60_000);
    }
}
