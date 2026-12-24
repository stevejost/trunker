package expo.modules.trunkeraudio;

/**
 * A minute of playing, summed up for the log: how the page did, and whether the processor slept.
 * Times are in ms, from SystemClock: elapsedRealtime runs on in sleep, uptimeMillis does not.
 */
final class MinuteReport {

    /** What the page last said of itself (Beat in native.ts). */
    record Beat(int lateMs, String page, String wire, int reconnects, String audio, int samples, int underruns) {}

    /** What the log line says; {@code last} is null when the page never reported. */
    record Line(long sleptMs, long beatAgeMs, int beats, int worstMs, long samples, int underruns, Beat last) {}

    private long sinceElapsed;
    private long sinceUptime;
    private long beatAt;
    private int beats = 0;
    private int worstMs = 0;
    private long samples = 0;
    private int underruns = 0;
    private Beat last = null;

    MinuteReport(long elapsedMs, long uptimeMs) {
        sinceElapsed = elapsedMs;
        sinceUptime = uptimeMs;
        beatAt = elapsedMs;
    }

    void beat(Beat beat, long elapsedMs) {
        last = beat;
        beatAt = elapsedMs;
        beats += 1;
        worstMs = Math.max(worstMs, beat.lateMs());
        samples += beat.samples();
        underruns += beat.underruns();
    }

    /** The line for the time since the last one, and begin again. */
    Line take(long elapsedMs, long uptimeMs) {
        long slept = (elapsedMs - sinceElapsed) - (uptimeMs - sinceUptime);
        Line line = new Line(slept, elapsedMs - beatAt, beats, worstMs, samples, underruns, last);
        sinceElapsed = elapsedMs;
        sinceUptime = uptimeMs;
        beats = 0;
        worstMs = 0;
        samples = 0;
        underruns = 0;
        return line;
    }
}
