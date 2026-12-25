import AudioToolbox
import CoreAudio

/// The sound output: iOS's own output unit, playing what JavaScript renders, as the web app's
/// AudioWorklet does (pull.ts). It asks for more through `pull`.
///
/// The plain C interface, not AVAudioEngine: that one raises Objective-C exceptions, which Swift cannot
/// catch, when the device's sound changes under it. The unit also converts from 8 kHz to whatever the
/// device plays at, and stays so when headphones come and go.
final class Sound: @unchecked Sendable {
    /// The wire's audio, in hertz.
    static let sampleRate = 8_000

    struct Failure: Error {
        let status: OSStatus
    }

    let queue = SampleQueue()
    private var unit: AudioUnit?
    /// Woken by the sound card's thread, which must not wait for JavaScript.
    private let asks = DispatchSource.makeUserDataAddSource(queue: DispatchQueue(label: "trunker.sound", qos: .userInteractive))
    /// Times the sound card came for samples; the watch in Playback sees whether it still does.
    private let rendered = UnsafeMutablePointer<Int>.allocate(capacity: 1)

    init(pull: @escaping (Int) -> Void) {
        rendered.initialize(to: 0)
        asks.setEventHandler { [queue] in
            let samples = queue.ask()
            if samples > 0 { pull(samples) }
        }
        asks.activate()
    }

    deinit {
        stop()
        asks.cancel()
        rendered.deallocate()
    }

    /// Whole words are read and written at once; only a change counts.
    var renders: Int { rendered.pointee }

    /// Start, or start anew: after an interruption or a restart of iOS's sound the old unit may be dead.
    func start() throws {
        stop()
        queue.restart()
        var description = AudioComponentDescription(
            componentType: kAudioUnitType_Output, componentSubType: kAudioUnitSubType_RemoteIO,
            componentManufacturer: kAudioUnitManufacturer_Apple, componentFlags: 0, componentFlagsMask: 0)
        guard let component = AudioComponentFindNext(nil, &description) else { throw Failure(status: kAudioUnitErr_FailedInitialization) }
        var made: AudioUnit?
        try Self.check(AudioComponentInstanceNew(component, &made))
        guard let made else { throw Failure(status: kAudioUnitErr_FailedInitialization) }
        do {
            try configure(made)
            try Self.check(AudioUnitInitialize(made))
            try Self.check(AudioOutputUnitStart(made))
        } catch {
            AudioComponentInstanceDispose(made)
            throw error
        }
        unit = made
        asks.add(data: 1)
    }

    func stop() {
        guard let unit else { return }
        self.unit = nil
        AudioOutputUnitStop(unit) // returns once the sound card's thread has left `render`
        AudioUnitUninitialize(unit)
        AudioComponentInstanceDispose(unit)
    }

    private func configure(_ unit: AudioUnit) throws {
        let bytes = UInt32(MemoryLayout<Float>.size)
        var format = AudioStreamBasicDescription(
            mSampleRate: Float64(Self.sampleRate), mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagsNativeFloatPacked | kAudioFormatFlagIsNonInterleaved,
            mBytesPerPacket: bytes, mFramesPerPacket: 1, mBytesPerFrame: bytes, mChannelsPerFrame: 1, mBitsPerChannel: 8 * bytes, mReserved: 0)
        try Self.check(AudioUnitSetProperty(
            unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 0, &format, UInt32(MemoryLayout.size(ofValue: format))))
        var callback = AURenderCallbackStruct(inputProc: render, inputProcRefCon: Unmanaged.passUnretained(self).toOpaque())
        try Self.check(AudioUnitSetProperty(
            unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, 0, &callback, UInt32(MemoryLayout.size(ofValue: callback))))
    }

    private static func check(_ status: OSStatus) throws {
        if status != noErr { throw Failure(status: status) }
    }

    /// On the sound card's own thread.
    fileprivate func play(_ buffers: UnsafeMutablePointer<AudioBufferList>?) {
        guard let buffers else { return }
        for buffer in UnsafeMutableAudioBufferListPointer(buffers) { queue.fill(UnsafeMutableBufferPointer<Float>(buffer)) }
        rendered.pointee &+= 1
        asks.add(data: 1)
    }
}

private let render: AURenderCallback = { sound, _, _, _, _, buffers in
    Unmanaged<Sound>.fromOpaque(sound).takeUnretainedValue().play(buffers)
    return noErr
}
