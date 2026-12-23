import AVFAudio
import MediaPlayer
import Network

/// What the lock screen shows.
struct NowPlaying: Equatable {
    var title: String
    var text: String
    var muted: Bool
}

/// The scanner's place among the device's sounds: the audio session, the lock screen and its buttons.
///
/// The sound itself comes from the page. With the app's `audio` background mode this is what asks iOS
/// to let the app run on behind a locked screen. Whether the page then runs on through the silence
/// between calls is what #248 has to find out on a device. All of this runs on the main thread.
final class Playback {
    /// What the page hears.
    enum Event: Equatable {
        /// Play or pause: the lock screen, a headset, or headphones that were unplugged.
        case control(play: Bool)
        /// Another app has the sound for a while, or gave it back.
        case interrupted(Bool)
        /// It ended by itself.
        case stopped(why: String)
        case networkChanged
    }

    /// Longest pause before it ends by itself, as on Android: a paused scanner should not hold a connection for hours.
    private static let pauseLimit: TimeInterval = 9 * 60
    private static let minute: TimeInterval = 60

    private let tell: (Event) -> Void
    private let session = AVAudioSession.sharedInstance()
    private let commands = MPRemoteCommandCenter.shared()
    private var now: NowPlaying?
    /// Another app has the sound. iOS may never say that it gave it back.
    private var interrupted = false
    private var pauseTimer: Timer?
    private var minuteTimer: Timer?
    private var report = MinuteReport()
    private var network: NWPathMonitor?
    /// The network in use, by its interface's name; nil before the first is known.
    private var interface: String?
    private var networkLost = false

    init(tell: @escaping (Event) -> Void) {
        self.tell = tell
        let center = NotificationCenter.default
        center.addObserver(self, selector: #selector(interruption), name: AVAudioSession.interruptionNotification, object: session)
        center.addObserver(self, selector: #selector(routeChanged), name: AVAudioSession.routeChangeNotification, object: session)
        for (command, play) in [(commands.playCommand, true), (commands.pauseCommand, false)] {
            command.addTarget { [weak self] _ in self?.control(play: play) ?? .commandFailed }
            command.isEnabled = false
        }
        commands.togglePlayPauseCommand.addTarget { [weak self] _ in
            guard let self, let now else { return .commandFailed }
            return control(play: now.muted)
        }
        commands.togglePlayPauseCommand.isEnabled = false
    }

    var isRunning: Bool { now != nil }

    /// Begin, or show `now` when it runs. Throws when iOS does not give the app the sound.
    func start(_ now: NowPlaying) throws {
        if isRunning {
            show(now)
            takeSoundBack()
            return
        }
        try session.setCategory(.playback, mode: .spokenAudio)
        try session.setActive(true)
        self.now = now
        Diagnostics.shared.log("start")
        enableCommands(true)
        watchNetwork()
        report = MinuteReport()
        var due = ContinuousClock.now + .seconds(Self.minute)
        minuteTimer = Timer.scheduledTimer(withTimeInterval: Self.minute, repeats: true) { [weak self] _ in
            let lateMs = Int((ContinuousClock.now - due) / .milliseconds(1))
            due = .now + .seconds(Self.minute)
            self?.logMinute(lateMs: lateMs)
        }
        mutedChanged()
        showNow()
    }

    func show(_ now: NowPlaying) {
        guard let shown = self.now, shown != now else { return }
        self.now = now
        if now.muted != shown.muted { mutedChanged() }
        showNow()
    }

    func beat(_ beat: MinuteReport.Beat) {
        if isRunning { report.beat(beat) }
    }

    /// End without telling the page.
    func stop(_ why: String) {
        guard isRunning else { return }
        now = nil
        Diagnostics.shared.log("stop", ["why": why])
        pauseTimer?.invalidate()
        minuteTimer?.invalidate()
        network?.cancel()
        network = nil
        interface = nil
        networkLost = false
        interrupted = false
        enableCommands(false)
        MPNowPlayingInfoCenter.default().nowPlayingInfo = nil
        // Fails while the page's sound still runs out; iOS then takes the session back by itself.
        try? session.setActive(false, options: .notifyOthersOnDeactivation)
    }

    // MARK: - The lock screen

    private func enableCommands(_ on: Bool) {
        for command in [commands.playCommand, commands.pauseCommand, commands.togglePlayPauseCommand] { command.isEnabled = on }
    }

    private func control(play: Bool) -> MPRemoteCommandHandlerStatus {
        guard isRunning else { return .noActionableNowPlayingItem }
        if play { takeSoundBack() }
        tell(.control(play: play))
        return .success
    }

    private func showNow() {
        guard let now else { return }
        MPNowPlayingInfoCenter.default().nowPlayingInfo = [
            MPMediaItemPropertyTitle: now.title,
            MPMediaItemPropertyArtist: now.text,
            MPNowPlayingInfoPropertyIsLiveStream: true,
            // Playing through every silence between calls.
            MPNowPlayingInfoPropertyPlaybackRate: now.muted || interrupted ? 0.0 : 1.0,
        ]
    }

    private func mutedChanged() {
        pauseTimer?.invalidate()
        guard now?.muted == true else { return takeSoundBack() }
        pauseTimer = Timer.scheduledTimer(withTimeInterval: Self.pauseLimit, repeats: false) { [weak self] _ in
            self?.stop("paused for long")
            self?.tell(.stopped(why: "paused for long"))
        }
    }

    // MARK: - Other sounds

    /// Notifications of the audio session come on any thread.
    @objc private func interruption(_ note: Notification) {
        let type = (note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt).flatMap(AVAudioSession.InterruptionType.init)
        let options = AVAudioSession.InterruptionOptions(rawValue: note.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt ?? 0)
        DispatchQueue.main.async { [self] in
            guard isRunning, let type else { return }
            let resume = options.contains(.shouldResume)
            Diagnostics.shared.log("interrupted", ["on": type == .began, "resume": resume])
            if type == .began {
                interrupted = true
                tell(.interrupted(true))
                showNow()
            } else if resume {
                takeSoundBack()
            } else {
                tell(.control(play: false)) // the other app keeps the sound: that counts as Pause
            }
        }
    }

    /// After an interruption: when it ends, or when the user turns to the scanner. iOS refuses during a phone call.
    func takeSoundBack() {
        guard isRunning, interrupted, (try? session.setActive(true)) != nil else { return }
        interrupted = false
        tell(.interrupted(false))
        showNow()
    }

    @objc private func routeChanged(_ note: Notification) {
        let reason = (note.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt).flatMap(AVAudioSession.RouteChangeReason.init)
        guard reason == .oldDeviceUnavailable else { return }
        DispatchQueue.main.async { [self] in
            guard isRunning else { return }
            Diagnostics.shared.log("noisy")
            tell(.control(play: false)) // headphones gone: not out loud
        }
    }

    // MARK: - Staying connected, and saying afterwards how it went

    private func watchNetwork() {
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            guard let self else { return }
            guard path.status == .satisfied, let found = path.availableInterfaces.first else {
                if !networkLost { Diagnostics.shared.log("network", ["is": "none"]) }
                networkLost = true
                return
            }
            guard networkLost || found.name != interface else { return }
            Diagnostics.shared.log("network", ["is": "\(found.type)"])
            let first = interface == nil
            interface = found.name
            networkLost = false
            if !first { tell(.networkChanged) } // the old connection is dead, on the same Wi-Fi too
        }
        monitor.start(queue: .main)
        network = monitor
    }

    private func logMinute(lateMs: Int) {
        Diagnostics.shared.log("minute", report.take().merging(["lateMs": lateMs]) { _, new in new })
    }
}
