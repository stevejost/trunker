import ExpoModulesCore
import TrunkerOpus
import UIKit

/// The app's native half (index.ts documents each function): Opus, the sound output, and playing with the screen locked.
public final class TrunkerAudioModule: Module {
    private lazy var sound = Sound { [weak self] samples in self?.sendEvent("pull", ["samples": samples]) }
    /// Main thread only, as whatever is done with it.
    private lazy var playback = Playback(sound: sound) { [weak self] event in self?.tell(event) }

    /// Native decoders by the id JavaScript has. JavaScript's thread only.
    private var decoders: [Int: UnsafeMutableRawPointer] = [:]
    private var lastDecoder = 0

    /// Whether playing was started and not stopped, for JavaScript's thread: starting the sound again is `playback`'s own work.
    private let running = Flag()

    public func definition() -> ModuleDefinition {
        Name("TrunkerAudio")
        Events("pull", "control", "interrupted", "stopped", "network")

        Function("createDecoder") { () -> Int in
            guard let decoder = trunker_opus_create(Int32(Sound.sampleRate)) else {
                throw Exception(name: "NoDecoder", description: "There is no memory for an Opus decoder")
            }
            lastDecoder += 1
            decoders[lastDecoder] = decoder
            return lastDecoder
        }
        Function("decode") { (decoder: Int, packet: Uint8Array, out: Float32Array) -> Int in
            guard let handle = decoders[decoder] else { throw Exception(name: "NoDecoder", description: "The Opus decoder is closed") }
            return Int(trunker_opus_decode(
                handle, packet.rawPointer.assumingMemoryBound(to: UInt8.self), packet.length,
                out.rawPointer.assumingMemoryBound(to: Float.self), out.length))
        }
        Function("closeDecoder") { (decoder: Int) in
            trunker_opus_destroy(decoders.removeValue(forKey: decoder))
        }

        // The sound starts and stops with playing.
        Function("startSound") {
            if !running.isSet { throw Exception(name: "NoSound", description: "Playing has not started") }
        }
        Function("stopSound") {}
        Function("setVolume") { (volume: Double) in sound.queue.setGain(Float(volume)) }
        Function("push") { (samples: Float32Array) in
            guard samples.length > 0 else { return }
            sound.queue.push(UnsafeBufferPointer(start: samples.rawPointer.assumingMemoryBound(to: Float.self), count: samples.length))
        }
        Function("soundRunning") { () -> Bool in running.isSet }

        AsyncFunction("startPlayback") { (title: String, text: String, muted: Bool, promise: Promise) in
            do {
                try playback.start(NowPlaying(title: title, text: text, muted: muted))
                running.set(true)
                promise.resolve()
            } catch {
                promise.reject(Exception(name: "NotAllowed", description: "iOS did not allow playing. Another app or a call may have the sound"))
            }
        }.runOnQueue(.main)
        Function("updatePlayback") { (title: String, text: String, muted: Bool) in
            onMain { $0.playback.show(NowPlaying(title: title, text: text, muted: muted)) }
        }
        Function("stopPlayback") { (why: String) in
            running.set(false)
            onMain { $0.playback.stop(why) }
        }
        Function("holdTimers") { (ms: Int) in
            // Timers run for as long as the app does; iOS suspends it soon after it is hidden.
            onMain { _ in
                let time = BackgroundTime(name: "saving")
                time.begin()
                DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(ms)) { time.end() }
            }
        }
        Function("beat") { (lateMs: Int, page: String, wire: String, reconnects: Int, samples: Int) -> Int in
            let underruns = sound.queue.takeUnderruns()
            onMain {
                $0.playback.beat(.init(lateMs: lateMs, page: page, wire: wire, reconnects: reconnects, audio: "", samples: samples, underruns: underruns))
            }
            return underruns
        }
        Function("noteError") { (from: String) in Diagnostics.shared.log("error", ["from": from]) }
        Function("readLog") { () -> String in Diagnostics.shared.read() }
        Function("shareLog") { onMain { $0.shareLog() } }
        Function("clearLog") { Diagnostics.shared.clear() }

        // Android's; the app does not offer it here.
        Function("batteryExempt") { () -> Bool in true }
        Function("askBatteryExemption") { () -> Bool in false }

        OnAppEntersForeground {
            Diagnostics.shared.log("visible", ["on": true])
            onMain { $0.playback.appShown() }
        }
        OnAppEntersBackground { Diagnostics.shared.log("visible", ["on": false]) }
        OnDestroy {
            running.set(false)
            let playback = playback
            DispatchQueue.main.async { playback.stop("page ended") }
            for decoder in decoders.values { trunker_opus_destroy(decoder) }
            decoders = [:]
        }
    }

    private func onMain(_ work: @escaping (TrunkerAudioModule) -> Void) {
        DispatchQueue.main.async { [weak self] in
            if let self { work(self) }
        }
    }

    private func tell(_ event: Playback.Event) {
        switch event {
        case .control(let play): sendEvent("control", ["play": play])
        case .interrupted(let on): sendEvent("interrupted", ["on": on])
        case .stopped(let why):
            running.set(false)
            sendEvent("stopped", ["why": why])
        case .networkChanged: sendEvent("network")
        }
    }

    private func shareLog() {
        guard let shower = appContext?.utilities?.currentViewController(), let view = shower.view else { return }
        let sheet = UIActivityViewController(activityItems: [Diagnostics.shared.read()], applicationActivities: nil)
        // An iPad raises an exception unless it knows where to show the sheet.
        sheet.popoverPresentationController?.sourceView = view
        sheet.popoverPresentationController?.sourceRect = CGRect(x: view.bounds.midX, y: view.bounds.midY, width: 0, height: 0)
        sheet.popoverPresentationController?.permittedArrowDirections = []
        shower.present(sheet, animated: true)
    }
}

/// A Boolean for two threads.
private final class Flag: @unchecked Sendable {
    private let lock = NSLock()
    private var on = false

    var isSet: Bool { lock.withLock { on } }

    func set(_ on: Bool) {
        lock.withLock { self.on = on }
    }
}
