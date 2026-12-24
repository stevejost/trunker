import os

/// The samples between JavaScript, which renders them, and the sound card's own thread, which plays
/// them: a short queue that says how many more it wants. When JavaScript falls behind, silence plays
/// and is counted.
final class SampleQueue: @unchecked Sendable {
    /// Samples kept queued or asked for: 300 ms at 8 kHz. With the screen locked iOS takes 85 ms at a time.
    static let target = 2_400
    /// Asked for in multiples of this: 25 ms.
    static let chunk = 200
    /// The most that is kept; what JavaScript renders beyond it is old, and dropped.
    static let capacity = 8_000
    /// JavaScript lost what it was asked for when it has pushed nothing for this long: ask again.
    static let askAgainAfter: Duration = .seconds(3)

    private let lock: UnsafeMutablePointer<os_unfair_lock>
    private let ring: UnsafeMutablePointer<Float>
    private var head = 0
    private var count = 0
    private var requested = 0
    private var requestedAt: ContinuousClock.Instant?
    /// Something was pushed since the start: before that, silence is no underrun.
    private var primed = false
    private var underruns = 0
    private var gain: Float = 1
    /// The gain at the end of the last `fill`: a change is spread over one, or it would click.
    private var gainNow: Float = 1

    init() {
        lock = .allocate(capacity: 1)
        lock.initialize(to: os_unfair_lock())
        ring = .allocate(capacity: Self.capacity)
        ring.initialize(repeating: 0, count: Self.capacity)
    }

    deinit {
        lock.deallocate()
        ring.deallocate()
    }

    /// No allocation, no waiting on anything but these few lines: the sound card's thread comes here.
    private func locked<T>(_ body: () -> T) -> T {
        os_unfair_lock_lock(lock)
        defer { os_unfair_lock_unlock(lock) }
        return body()
    }

    /// Forget what is queued and asked for: the output starts.
    func restart() {
        locked {
            count = 0
            requested = 0
            requestedAt = nil
            primed = false
        }
    }

    func setGain(_ gain: Float) {
        locked { self.gain = gain.isFinite ? min(max(gain, 0), 1) : 0 }
    }

    /// What JavaScript rendered.
    func push(_ samples: UnsafeBufferPointer<Float>) {
        locked {
            requested = max(0, requested - samples.count)
            requestedAt = requested == 0 ? nil : .now
            primed = true
            for sample in samples.suffix(Self.capacity) {
                ring[(head + count) % Self.capacity] = sample.isFinite ? sample : 0
                if count < Self.capacity { count += 1 } else { head = (head + 1) % Self.capacity }
            }
        }
    }

    /// Fill `out`, with silence where samples lack.
    func fill(_ out: UnsafeMutableBufferPointer<Float>) {
        locked {
            let ready = min(count, out.count)
            let step = out.isEmpty ? 0 : (gain - gainNow) / Float(out.count)
            for index in 0..<out.count {
                out[index] = index < ready ? ring[(head + index) % Self.capacity] * (gainNow + step * Float(index + 1)) : 0
            }
            gainNow = gain
            head = (head + ready) % Self.capacity
            count -= ready
            if ready < out.count && primed { underruns += 1 }
        }
    }

    /// The samples to ask JavaScript for now, or 0.
    func ask(at now: ContinuousClock.Instant = .now) -> Int {
        locked {
            if let requestedAt, now - requestedAt > Self.askAgainAfter { requested = 0 }
            let chunks = max(0, (Self.target - count - requested + Self.chunk - 1) / Self.chunk)
            guard chunks > 0 else { return 0 }
            requested += chunks * Self.chunk
            requestedAt = now
            return chunks * Self.chunk
        }
    }

    /// Times the sound card got less than it wanted, since the last call.
    func takeUnderruns() -> Int {
        locked {
            defer { underruns = 0 }
            return underruns
        }
    }
}
