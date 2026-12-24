/// A minute of playing, summed up for the log: how JavaScript did, and whether the device slept.
struct MinuteReport {
    /// What the app's JavaScript last said of itself (scanner.ts).
    struct Beat {
        var lateMs: Int
        var page: String
        var wire: String
        var reconnects: Int
        var audio: String
        var samples: Int
        var underruns: Int
    }

    /// Two clocks read at once: `running` stops while the device sleeps, `elapsed` does not.
    struct Clocks {
        var elapsed = ContinuousClock.now
        var running = SuspendingClock.now
    }

    private var since: Clocks
    private var beatAt: ContinuousClock.Instant
    private var beats = 0
    private var worstMs = 0
    private var samples = 0
    private var underruns = 0
    private var last: Beat?

    init(at now: Clocks = Clocks()) {
        since = now
        beatAt = now.elapsed
    }

    mutating func beat(_ beat: Beat, at now: ContinuousClock.Instant = .now) {
        last = beat
        beatAt = now
        beats += 1
        worstMs = max(worstMs, beat.lateMs)
        samples += beat.samples
        underruns += beat.underruns
    }

    /// How long ago JavaScript last reported.
    func beatAge(at now: ContinuousClock.Instant = .now) -> Duration {
        now - beatAt
    }

    /// The log line's fields for the time since the last one, and begin again.
    mutating func take(at now: Clocks = Clocks()) -> [String: Any] {
        let slept = (now.elapsed - since.elapsed) - (now.running - since.running)
        var fields: [String: Any] = [
            "sleptMs": Self.milliseconds(slept), "beatAgeMs": Self.milliseconds(beatAge(at: now.elapsed)),
            "beats": beats, "worstMs": worstMs, "samples": samples, "underruns": underruns,
        ]
        if let last {
            fields["page"] = last.page
            fields["wire"] = last.wire
            fields["reconnects"] = last.reconnects
            fields["audio"] = last.audio
        }
        since = now
        beats = 0
        worstMs = 0
        samples = 0
        underruns = 0
        return fields
    }

    private static func milliseconds(_ duration: Duration) -> Int {
        Int(duration / .milliseconds(1))
    }
}
