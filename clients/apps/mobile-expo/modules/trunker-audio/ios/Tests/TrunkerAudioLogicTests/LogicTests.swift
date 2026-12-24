// The parts of the iOS half that need no device.

import XCTest

@testable import TrunkerAudioLogic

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
        .init(lateMs: lateMs, page: "active", wire: "open", reconnects: 2, audio: "running", samples: 40, underruns: 1)
    }

    func testSumsUpAMinuteAndBeginsAgain() {
        var report = MinuteReport(at: start)
        report.beat(beat(lateMs: 30), at: start.elapsed + .seconds(5))
        report.beat(beat(lateMs: 10), at: start.elapsed + .seconds(50))
        let end = MinuteReport.Clocks(elapsed: start.elapsed + .seconds(60), running: start.running + .seconds(45))
        XCTAssertEqual(report.beatAge(at: end.elapsed), .seconds(10))
        let line = report.take(at: end)
        XCTAssertEqual(line["sleptMs"] as? Int, 15_000)
        XCTAssertEqual(line["beatAgeMs"] as? Int, 10_000)
        XCTAssertEqual(line["beats"] as? Int, 2)
        XCTAssertEqual(line["worstMs"] as? Int, 30)
        XCTAssertEqual(line["samples"] as? Int, 80)
        XCTAssertEqual(line["underruns"] as? Int, 2)
        XCTAssertEqual(line["audio"] as? String, "running")
        let next = report.take(at: end)
        XCTAssertEqual(next["sleptMs"] as? Int, 0)
        XCTAssertEqual(next["beats"] as? Int, 0)
        XCTAssertEqual(next["underruns"] as? Int, 0)
        XCTAssertEqual(next["beatAgeMs"] as? Int, 10_000)
    }

    func testAPageThatNeverReportedHasNoStates() {
        var report = MinuteReport(at: start)
        XCTAssertNil(report.take(at: start)["audio"])
    }
}

final class SampleQueueTests: XCTestCase {
    private let queue = SampleQueue()

    private func push(_ samples: [Float]) {
        samples.withUnsafeBufferPointer { queue.push($0) }
    }

    private func play(_ count: Int) -> [Float] {
        var out = [Float](repeating: 9, count: count)
        out.withUnsafeMutableBufferPointer { queue.fill($0) }
        return out
    }

    func testPlaysInOrderThenSilenceAndCountsIt() {
        push([0.1, 0.2])
        push([0.3])
        XCTAssertEqual(play(2), [0.1, 0.2])
        XCTAssertEqual(queue.takeUnderruns(), 0)
        XCTAssertEqual(play(3), [0.3, 0, 0])
        XCTAssertEqual(queue.takeUnderruns(), 1)
        XCTAssertEqual(queue.takeUnderruns(), 0)
    }

    func testSilenceBeforeTheFirstSamplesIsNoUnderrun() {
        XCTAssertEqual(play(2), [0, 0])
        XCTAssertEqual(queue.takeUnderruns(), 0)
    }

    func testAsksForWhatItLacksAndOnlyOnce() {
        XCTAssertEqual(queue.ask(), SampleQueue.target)
        XCTAssertEqual(queue.ask(), 0)
        push([Float](repeating: 0.5, count: SampleQueue.target))
        XCTAssertEqual(queue.ask(), 0)
        _ = play(683)
        XCTAssertEqual(queue.ask(), 800, "whole chunks")
    }

    func testAsksAgainWhenJavaScriptLostTheRequest() {
        let start = ContinuousClock.now
        XCTAssertEqual(queue.ask(at: start), SampleQueue.target)
        XCTAssertEqual(queue.ask(at: start + .seconds(1)), 0)
        XCTAssertEqual(queue.ask(at: start + SampleQueue.askAgainAfter + .seconds(1)), SampleQueue.target)
    }

    func testKeepsTheNewestWhenTooMuchComes() {
        push([Float](repeating: 0.1, count: SampleQueue.capacity))
        push([0.7, 0.8])
        let out = play(SampleQueue.capacity)
        XCTAssertEqual(Array(out.suffix(3)), [0.1, 0.7, 0.8])
        push([Float](repeating: 0.2, count: SampleQueue.capacity + 5) + [0.9])
        XCTAssertEqual(play(SampleQueue.capacity).last, 0.9)
    }

    func testVolumeChangesWithoutAStepAndNothingBrokenPlays() {
        queue.setGain(0)
        push([1, 1, 1, 1, 1, .nan])
        XCTAssertEqual(play(4), [0.75, 0.5, 0.25, 0])
        XCTAssertEqual(play(1), [0])
        queue.setGain(.nan)
        XCTAssertEqual(play(1), [0])
        queue.setGain(5)
        push([0.5, 0.5])
        _ = play(1)
        XCTAssertEqual(play(1), [0.5])
    }

    func testSurvivesManyThreads() {
        DispatchQueue.concurrentPerform(iterations: 4_000) { index in
            switch index % 4 {
            case 0: push([Float](repeating: 0.1, count: 200))
            case 1: _ = play(341)
            case 2: _ = queue.ask()
            default: queue.setGain(Float(index % 2))
            }
        }
        queue.restart()
        XCTAssertEqual(play(1), [0])
        XCTAssertEqual(queue.ask(), SampleQueue.target)
    }
}

final class PlaybackModelTests: XCTestCase {
    private let start = ContinuousClock.now
    private var model = PlaybackModel(muted: false)

    func testGoesOnAfterAnInterruptionThatEnds() {
        XCTAssertEqual(model.interruptionBegan(), .fallSilent)
        XCTAssertTrue(model.interrupted)
        XCTAssertEqual(model.interruptionBegan(), .nothing)
        XCTAssertEqual(model.interruptionEnded(resume: true, othersPlay: true), .takeBack)
        XCTAssertTrue(model.tookBack())
        XCTAssertFalse(model.interrupted)
        XCTAssertFalse(model.tookBack())
    }

    func testTriesAgainUntilIOSGivesTheSoundBack() {
        _ = model.interruptionBegan()
        _ = model.interruptionEnded(resume: true, othersPlay: false)
        XCTAssertEqual(model.tick(othersPlay: false), .takeBack)
        XCTAssertEqual(model.tick(othersPlay: true), .takeBack)
        _ = model.tookBack()
        XCTAssertEqual(model.tick(othersPlay: false), .nothing)
    }

    func testPausesOnlyWhenTheOtherAppPlaysOn() {
        _ = model.interruptionBegan()
        XCTAssertEqual(model.interruptionEnded(resume: false, othersPlay: true), .pause)
        XCTAssertTrue(model.interrupted)
        XCTAssertEqual(model.interruptionEnded(resume: false, othersPlay: false), .takeBack)
    }

    func testAnInterruptionThatNeverEndsIsOverOnceNothingElsePlays() {
        _ = model.interruptionBegan(at: start)
        let later = start + PlaybackModel.giveUpWaiting + .seconds(1)
        XCTAssertEqual(model.tick(othersPlay: false, at: start + .seconds(10)), .nothing)
        XCTAssertEqual(model.tick(othersPlay: true, at: later), .nothing)
        XCTAssertEqual(model.tick(othersPlay: false, at: later), .takeBack)
        _ = model.setMuted(true)
        XCTAssertEqual(model.tick(othersPlay: false, at: later), .nothing)
    }

    func testASpeakerThatComesBackPlaysOn() {
        XCTAssertEqual(model.outputLost("speaker"), .pause)
        XCTAssertTrue(model.setMuted(true))
        XCTAssertEqual(model.outputFound(["headphones"]), .nothing)
        XCTAssertEqual(model.outputFound(["speaker"]), .play)
        XCTAssertEqual(model.outputFound(["speaker"]), .nothing)
    }

    func testTheUsersOwnPauseStays() {
        XCTAssertTrue(model.setMuted(true))
        XCTAssertFalse(model.setMuted(true))
        XCTAssertEqual(model.outputLost("speaker"), .nothing)
        XCTAssertEqual(model.outputFound(["speaker"]), .nothing)
        _ = model.setMuted(false)
        _ = model.outputLost("speaker")
        _ = model.setMuted(true)
        _ = model.setMuted(false) // the user goes on without it
        _ = model.setMuted(true)
        XCTAssertEqual(model.outputFound(["speaker"]), .nothing)
    }
}
