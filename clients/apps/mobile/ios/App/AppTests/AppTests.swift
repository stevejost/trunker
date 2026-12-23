// The parts of the native side that can be tested without playing. They run inside the app, as the Keychain needs one.

import AVFAudio
import XCTest

@testable import App

final class BoundedLogTests: XCTestCase {
    private let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)

    override func setUpWithError() throws {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try FileManager.default.removeItem(at: directory)
    }

    func testKeepsLinesInOrderAcrossInstances() throws {
        try BoundedLog(directory: directory, halfBytes: 100).append("one")
        let log = BoundedLog(directory: directory, halfBytes: 100)
        try log.append("two")
        XCTAssertEqual(log.read(), "one\ntwo\n")
        log.clear()
        XCTAssertEqual(log.read(), "")
    }

    func testDropsTheOldestWhenFull() throws {
        let log = BoundedLog(directory: directory, halfBytes: 10)
        for line in ["aaaa", "bbbb", "cccc", "dddd", "eeee"] { try log.append(line) }
        XCTAssertEqual(log.read(), "cccc\ndddd\neeee\n")
    }

    func testFailsWithoutADirectory() {
        let log = BoundedLog(directory: directory.appendingPathComponent("none"), halfBytes: 10)
        XCTAssertThrowsError(try log.append("a"))
        XCTAssertEqual(log.read(), "")
    }
}

final class MinuteReportTests: XCTestCase {
    private let start = MinuteReport.Clocks()

    private func beat(lateMs: Int) -> MinuteReport.Beat {
        .init(lateMs: lateMs, page: "visible", wire: "open", reconnects: 2, audio: "running", samples: 40)
    }

    func testSumsUpAMinuteAndBeginsAgain() {
        var report = MinuteReport(at: start)
        report.beat(beat(lateMs: 30), at: start.elapsed + .seconds(5))
        report.beat(beat(lateMs: 10), at: start.elapsed + .seconds(50))
        let end = MinuteReport.Clocks(elapsed: start.elapsed + .seconds(60), running: start.running + .seconds(45))
        let line = report.take(at: end)
        XCTAssertEqual(line["sleptMs"] as? Int, 15_000)
        XCTAssertEqual(line["beatAgeMs"] as? Int, 10_000)
        XCTAssertEqual(line["beats"] as? Int, 2)
        XCTAssertEqual(line["worstMs"] as? Int, 30)
        XCTAssertEqual(line["samples"] as? Int, 80)
        XCTAssertEqual(line["audio"] as? String, "running")
        let next = report.take(at: end)
        XCTAssertEqual(next["sleptMs"] as? Int, 0)
        XCTAssertEqual(next["beats"] as? Int, 0)
        XCTAssertEqual(next["beatAgeMs"] as? Int, 10_000)
    }

    func testAPageThatNeverReportedHasNoStates() {
        var report = MinuteReport(at: start)
        XCTAssertNil(report.take(at: start)["audio"])
    }
}

final class SecretStoreTests: XCTestCase {
    private let secrets = SecretStore(service: "trunker.tests.\(UUID().uuidString)")

    override func tearDownWithError() throws {
        try secrets.clear()
    }

    func testKeepsReplacesAndForgets() throws {
        XCTAssertNil(try secrets.get("a"))
        try secrets.set("a", to: "one")
        try secrets.set("a", to: "two")
        try secrets.set("b", to: "three")
        XCTAssertEqual(try secrets.get("a"), "two")
        try secrets.remove("a")
        try secrets.remove("a")
        XCTAssertNil(try secrets.get("a"))
        XCTAssertEqual(try secrets.get("b"), "three")
        try secrets.clear()
        XCTAssertNil(try secrets.get("b"))
    }

    func testForgetsAnEarlierInstallOnce() throws {
        let suite = "trunker.tests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        try secrets.set("a", to: "old")
        secrets.forgetEarlierInstall(defaults)
        XCTAssertNil(try secrets.get("a"))
        try secrets.set("a", to: "new")
        secrets.forgetEarlierInstall(defaults)
        XCTAssertEqual(try secrets.get("a"), "new")
    }
}

final class PlaybackTests: XCTestCase {
    private var heard: [Playback.Event] = []
    private lazy var playback = Playback { [weak self] in self?.heard.append($0) }
    private let playing = NowPlaying(title: "Scanning", text: "Synthetic County", muted: false)

    override func tearDown() {
        playback.stop("test")
    }

    /// What iOS sends when another app takes the sound, or gives it back; handled on the next turn of the main queue.
    private func interrupt(_ type: AVAudioSession.InterruptionType, resume: Bool = false) {
        NotificationCenter.default.post(name: AVAudioSession.interruptionNotification, object: AVAudioSession.sharedInstance(), userInfo: [
            AVAudioSessionInterruptionTypeKey: type.rawValue,
            AVAudioSessionInterruptionOptionKey: resume ? AVAudioSession.InterruptionOptions.shouldResume.rawValue : 0,
        ])
        let handled = expectation(description: "handled")
        DispatchQueue.main.async { handled.fulfill() }
        wait(for: [handled], timeout: 5)
    }

    func testGoesOnAfterAnInterruptionThatEnds() throws {
        try playback.start(playing)
        interrupt(.began)
        interrupt(.ended, resume: true)
        XCTAssertEqual(heard, [.interrupted(true), .interrupted(false)])
    }

    func testAnInterruptionThatNeverEndsIsOverWhenTheUserStartsTheScanner() throws {
        try playback.start(playing)
        interrupt(.began)
        try playback.start(playing)
        XCTAssertEqual(heard, [.interrupted(true), .interrupted(false)])
    }

    func testPausesWhenTheOtherAppKeepsTheSoundAndPlaysOnUnmute() throws {
        try playback.start(playing)
        interrupt(.began)
        interrupt(.ended)
        XCTAssertEqual(heard, [.interrupted(true), .control(play: false)])
        var now = playing
        now.muted = true
        playback.show(now)
        XCTAssertEqual(heard.count, 2)
        playback.show(playing)
        XCTAssertEqual(heard.last, .interrupted(false))
    }

    func testStoppedItSaysNothing() throws {
        try playback.start(playing)
        playback.stop("test")
        interrupt(.began)
        XCTAssertEqual(heard, [])
        XCTAssertFalse(playback.isRunning)
    }
}
