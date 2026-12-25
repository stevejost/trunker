import AVFAudio
import MediaPlayer
import Network
import UIKit

/// What the lock screen shows.
struct NowPlaying: Equatable {
    var title: String
    var text: String
    var muted: Bool
}

/// The scanner's place among the device's sounds: the audio session, the sound output, the lock screen
/// and its buttons.
///
/// With the app's `audio` background mode iOS lets the app run on behind a locked screen for as long as
/// the output plays, and it plays silence between calls. Whoever listens there cannot press anything:
/// whatever stops the sound, this tries to start it again until it plays. All of it runs on the main thread.
final class Playback {
    /// What JavaScript hears.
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
    /// How often to look whether the sound still plays.
    private static let watch: TimeInterval = 3
    /// JavaScript that has not reported for this long was suspended with the app: its connection is dead.
    private static let suspendedAfter: Duration = .seconds(20)

    private let tell: (Event) -> Void
    private let sound: Sound
    private let session = AVAudioSession.sharedInstance()
    private let commands = MPRemoteCommandCenter.shared()
    /// Our handlers of the lock screen's buttons.
    private var targets: [(MPRemoteCommand, Any)] = []
    private var now: NowPlaying?
    private var model = PlaybackModel(muted: false)
    private var report = MinuteReport()
    private var timers: [Timer] = []
    private var pauseTimer: Timer?
    /// `sound.renders` at the last look.
    private var seen = 0
    /// Starting the sound failed at the last try, which the log says once.
    private var failing = false
    /// Keeps the app running while the sound is away.
    private let grace = BackgroundTime(name: "sound")
    private var network: NWPathMonitor?
    /// The network in use, by its interface's name; nil before the first is known.
    private var interface: String?
    private var networkLost = false
    private lazy var artwork: MPMediaItemArtwork? = {
        // The icon's file, as made for each kind of device: the icon set itself is not to be had by name.
        let icons = ["CFBundleIcons~ipad", "CFBundleIcons"].compactMap { Bundle.main.infoDictionary?[$0] as? [String: Any] }
        let files = icons.compactMap { ($0["CFBundlePrimaryIcon"] as? [String: Any])?["CFBundleIconFiles"] as? [String] }.joined()
        guard let icon = files.reversed().lazy.compactMap({ UIImage(named: $0) }).first else { return nil }
        return MPMediaItemArtwork(boundsSize: icon.size) { _ in icon }
    }()

    init(sound: Sound, tell: @escaping (Event) -> Void) {
        self.sound = sound
        self.tell = tell
        let center = NotificationCenter.default
        center.addObserver(self, selector: #selector(interruption), name: AVAudioSession.interruptionNotification, object: session)
        center.addObserver(self, selector: #selector(routeChanged), name: AVAudioSession.routeChangeNotification, object: session)
        center.addObserver(self, selector: #selector(servicesReset), name: AVAudioSession.mediaServicesWereResetNotification, object: session)
        for (command, play) in [(commands.playCommand, true), (commands.pauseCommand, false)] {
            targets.append((command, command.addTarget { [weak self] _ in self?.control(play: play) ?? .commandFailed }))
        }
        targets.append((commands.togglePlayPauseCommand, commands.togglePlayPauseCommand.addTarget { [weak self] _ in
            guard let self, let now else { return .commandFailed }
            return control(play: now.muted)
        }))
        enableCommands(false)
    }

    deinit {
        for (command, target) in targets { command.removeTarget(target) } // its own only: after a reload another one listens too
    }

    var isRunning: Bool { now != nil }

    /// What the log calls the state of the sound.
    var state: String {
        guard isRunning else { return "none" }
        return model.interrupted ? "interrupted" : failing ? "failed" : "running"
    }

    /// Begin, or show `now` when it runs. Throws when iOS does not give the app the sound.
    func start(_ now: NowPlaying) throws {
        if isRunning {
            show(now)
            if model.interrupted { takeSoundBack() }
            return
        }
        try claimSound()
        self.now = now
        model = PlaybackModel(muted: now.muted)
        failing = false
        Diagnostics.shared.log("start")
        enableCommands(true)
        watchNetwork()
        report = MinuteReport()
        var due = ContinuousClock.now + .seconds(Self.minute)
        every(Self.minute) { playback in
            let lateMs = Int((ContinuousClock.now - due) / .milliseconds(1))
            due = .now + .seconds(Self.minute)
            playback.logMinute(lateMs: lateMs)
        }
        every(Self.watch) { $0.lookAfterSound() }
        limitPause()
        showNow()
    }

    func show(_ now: NowPlaying) {
        guard let shown = self.now, shown != now else { return }
        self.now = now
        if model.setMuted(now.muted) {
            limitPause()
            if !now.muted && model.interrupted { takeSoundBack() }
        }
        showNow()
    }

    func beat(_ beat: MinuteReport.Beat) {
        guard isRunning else { return }
        var beat = beat
        beat.audio = state
        report.beat(beat)
    }

    /// The app is on the screen.
    func appShown() {
        if isRunning && model.interrupted { takeSoundBack() }
    }

    /// End without telling JavaScript.
    func stop(_ why: String) {
        guard isRunning else { return }
        now = nil
        Diagnostics.shared.log("stop", ["why": why])
        pauseTimer?.invalidate()
        for timer in timers { timer.invalidate() }
        timers = []
        network?.cancel()
        network = nil
        interface = nil
        networkLost = false
        enableCommands(false)
        MPNowPlayingInfoCenter.default().nowPlayingInfo = nil
        sound.stop()
        try? session.setActive(false, options: .notifyOthersOnDeactivation)
        grace.end()
    }

    private func every(_ seconds: TimeInterval, _ work: @escaping (Playback) -> Void) {
        timers.append(Timer.scheduledTimer(withTimeInterval: seconds, repeats: true) { [weak self] _ in
            if let self { work(self) }
        })
    }

    // MARK: - The lock screen

    private func enableCommands(_ on: Bool) {
        for command in [commands.playCommand, commands.pauseCommand, commands.togglePlayPauseCommand] { command.isEnabled = on }
    }

    private func control(play: Bool) -> MPRemoteCommandHandlerStatus {
        guard isRunning else { return .noActionableNowPlayingItem }
        if play && model.interrupted { takeSoundBack() }
        tell(.control(play: play))
        return .success
    }

    private func showNow() {
        guard let now else { return }
        var info: [String: Any] = [
            MPMediaItemPropertyTitle: now.title,
            MPMediaItemPropertyArtist: now.text,
            MPNowPlayingInfoPropertyIsLiveStream: true,
            // Playing through every silence between calls.
            MPNowPlayingInfoPropertyPlaybackRate: now.muted || model.interrupted ? 0.0 : 1.0,
        ]
        info[MPMediaItemPropertyArtwork] = artwork
        MPNowPlayingInfoCenter.default().nowPlayingInfo = info
        MPNowPlayingInfoCenter.default().playbackState = now.muted ? .paused : model.interrupted ? .interrupted : .playing
    }

    private func limitPause() {
        pauseTimer?.invalidate()
        guard model.muted else { return }
        pauseTimer = Timer.scheduledTimer(withTimeInterval: Self.pauseLimit, repeats: false) { [weak self] _ in
            self?.stop("paused for long")
            self?.tell(.stopped(why: "paused for long"))
        }
    }

    // MARK: - The sound, and who else wants it

    /// Notifications of the audio session come on any thread.
    @objc private func interruption(_ note: Notification) {
        let type = (note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt).flatMap(AVAudioSession.InterruptionType.init)
        let options = AVAudioSession.InterruptionOptions(rawValue: note.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt ?? 0)
        DispatchQueue.main.async { [self] in
            guard isRunning, let type else { return }
            let resume = options.contains(.shouldResume)
            Diagnostics.shared.log("interrupted", ["on": type == .began, "resume": resume])
            act(type == .began ? model.interruptionBegan() : model.interruptionEnded(resume: resume, othersPlay: session.isOtherAudioPlaying))
        }
    }

    @objc private func routeChanged(_ note: Notification) {
        let reason = (note.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt).flatMap(AVAudioSession.RouteChangeReason.init)
        let before = note.userInfo?[AVAudioSessionRouteChangePreviousRouteKey] as? AVAudioSessionRouteDescription
        DispatchQueue.main.async { [self] in
            guard isRunning else { return }
            switch reason {
            case .oldDeviceUnavailable:
                Diagnostics.shared.log("noisy")
                act(model.outputLost(before?.outputs.first?.uid))
            case .newDeviceAvailable:
                act(model.outputFound(session.currentRoute.outputs.map(\.uid)))
            default: break
            }
        }
    }

    /// iOS's sound system restarted: everything made of it is dead.
    @objc private func servicesReset(_: Notification) {
        DispatchQueue.main.async { [self] in
            guard isRunning else { return }
            Diagnostics.shared.log("sound reset")
            takeSoundBack()
        }
    }

    private func act(_ action: PlaybackModel.Action) {
        switch action {
        case .nothing: break
        case .fallSilent:
            grace.begin()
            tell(.interrupted(true))
            showNow()
        case .takeBack: takeSoundBack()
        case .pause: tell(.control(play: false)) // JavaScript mutes, and tells us so
        case .play: tell(.control(play: true))
        }
    }

    private func claimSound() throws {
        try session.setCategory(.playback, mode: .spokenAudio)
        // A ringing call then interrupts only once it is answered.
        try? session.setPrefersNoInterruptionsFromSystemAlerts(true)
        try session.setActive(true)
        try sound.start()
        seen = sound.renders
    }

    /// iOS refuses during a call, say: `lookAfterSound` tries again.
    private func takeSoundBack() {
        do {
            try claimSound()
        } catch {
            if !failing { Diagnostics.shared.log("no sound", ["code": (error as? Sound.Failure).map { Int($0.status) } ?? (error as NSError).code]) }
            failing = true
            grace.begin()
            return
        }
        failing = false
        grace.end()
        if model.tookBack() {
            tell(.interrupted(false))
            showNow()
        }
        // The app was suspended meanwhile: do not wait for the dead connection to be noticed.
        if report.beatAge() > Self.suspendedAfter { tell(.networkChanged) }
    }

    private func lookAfterSound() {
        if model.interrupted {
            act(model.tick(othersPlay: session.isOtherAudioPlaying))
            return
        }
        let renders = sound.renders
        if renders == seen {
            if !failing { Diagnostics.shared.log("silent") }
            takeSoundBack()
        }
        seen = renders
    }

    // MARK: - Staying connected, and saying afterwards how it went

    private func watchNetwork() {
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            guard let self, isRunning else { return }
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

/// Asks iOS to let the app run on for a while without sound, half a minute at most. The main thread only.
final class BackgroundTime {
    private let name: String
    private var task = UIBackgroundTaskIdentifier.invalid

    init(name: String) {
        self.name = name
    }

    func begin() {
        guard task == .invalid else { return }
        task = UIApplication.shared.beginBackgroundTask(withName: name) { [weak self] in self?.end() }
    }

    /// Must be called, or iOS ends the app when the time is up.
    func end() {
        guard task != .invalid else { return }
        UIApplication.shared.endBackgroundTask(task)
        task = .invalid
    }
}
