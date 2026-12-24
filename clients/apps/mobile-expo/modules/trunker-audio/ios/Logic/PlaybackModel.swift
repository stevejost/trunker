/// What to do about other apps' sound, calls, Siri and headphones. No iOS calls, for the tests.
struct PlaybackModel {
    /// What the user should notice of a change.
    enum Action: Equatable {
        case nothing
        /// Silent until the sound is back.
        case fallSilent
        /// Take the sound back now, and again later when iOS refuses.
        case takeBack
        case pause
        case play
    }

    /// iOS does not always say that an interruption ended. After this long with no other sound, try.
    static let giveUpWaiting: Duration = .seconds(30)

    private enum Sound {
        case ours
        /// A call, Siri or another app has it.
        case taken(at: ContinuousClock.Instant)
        /// It is ours to take back, once iOS allows.
        case free
    }

    private var sound = Sound.ours
    private(set) var muted = false
    /// The output that was unplugged or went out of reach, when that paused us.
    private var lostOutput: String?

    init(muted: Bool) {
        self.muted = muted
    }

    /// Whether to be silent though the user did not mute.
    var interrupted: Bool {
        if case .ours = sound { return false }
        return true
    }

    /// True when it is new.
    mutating func setMuted(_ muted: Bool) -> Bool {
        guard muted != self.muted else { return false }
        self.muted = muted
        if !muted { lostOutput = nil }
        return true
    }

    mutating func interruptionBegan(at now: ContinuousClock.Instant = .now) -> Action {
        let silent = interrupted
        sound = .taken(at: now)
        return silent ? .nothing : .fallSilent
    }

    /// `resume`: iOS says to go on. Without it the other app may only have ended: `othersPlay` tells.
    mutating func interruptionEnded(resume: Bool, othersPlay: Bool) -> Action {
        guard interrupted else { return .nothing }
        guard resume || !othersPlay else { return muted ? .nothing : .pause }
        sound = .free
        return .takeBack
    }

    /// Looked at every few seconds.
    func tick(othersPlay: Bool, at now: ContinuousClock.Instant = .now) -> Action {
        switch sound {
        case .ours: .nothing
        case .free: .takeBack
        case .taken(let since): !muted && !othersPlay && now - since > Self.giveUpWaiting ? .takeBack : .nothing
        }
    }

    /// True when it was not ours before.
    mutating func tookBack() -> Bool {
        defer { sound = .ours }
        return interrupted
    }

    /// Headphones or a speaker went: not out loud on the device instead.
    mutating func outputLost(_ output: String?) -> Action {
        guard !muted else { return .nothing }
        lostOutput = output
        return .pause
    }

    /// The speaker that went out of reach is back: go on, if that was why we paused.
    mutating func outputFound(_ outputs: [String]) -> Action {
        guard let lost = lostOutput, muted, outputs.contains(lost) else { return .nothing }
        lostOutput = nil
        return .play
    }
}
