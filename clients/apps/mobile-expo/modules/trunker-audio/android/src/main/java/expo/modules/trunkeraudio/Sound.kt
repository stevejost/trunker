package expo.modules.trunkeraudio

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.os.Process

/**
 * The sound output: a thread that plays what JavaScript renders, as the web app's AudioWorklet does
 * (pull.ts). It keeps a short queue and asks for more through [pull] as that drains; when JavaScript
 * falls behind it plays silence, and counts it.
 */
internal class Sound(private val pull: (samples: Int) -> Unit) {
    private val lock = Any()
    private val queue = ArrayDeque<FloatArray>()
    private var offset = 0
    private var queued = 0
    private var requested = 0
    private var underruns = 0
    private var volume = 1f

    @Volatile private var thread: Thread? = null

    @Volatile private var track: AudioTrack? = null

    val running get() = thread != null

    fun start() {
        if (thread != null) return
        val track = open()
        track.setVolume(volume)
        synchronized(lock) {
            queue.clear()
            offset = 0
            queued = 0
            requested = 0
            underruns = 0
        }
        this.track = track
        thread = Thread({ play(track) }, "trunker-sound").also { it.start() }
    }

    fun stop() {
        val playing = thread ?: return
        thread = null
        playing.join()
        track = null
    }

    fun setVolume(volume: Float) {
        this.volume = volume
        track?.setVolume(volume)
    }

    /** What JavaScript rendered for a [pull]. */
    fun push(samples: FloatArray) = synchronized(lock) {
        requested = maxOf(0, requested - samples.size)
        queue.addLast(samples)
        queued += samples.size
    }

    /** Chunks played short since the last call. */
    fun takeUnderruns(): Int = synchronized(lock) { underruns.also { underruns = 0 } }

    private fun play(track: AudioTrack) {
        Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
        val chunk = FloatArray(CHUNK)
        track.play()
        ask()
        Thread.sleep(START_WAIT_MS)
        while (thread === Thread.currentThread()) {
            fill(chunk)
            ask()
            if (track.write(chunk, 0, chunk.size, AudioTrack.WRITE_BLOCKING) < 0) break
        }
        track.release()
        if (thread === Thread.currentThread()) thread = null // the output failed: it can be started again
    }

    private fun fill(out: FloatArray) = synchronized(lock) {
        var at = 0
        while (at < out.size) {
            val head = queue.firstOrNull() ?: break
            val count = minOf(head.size - offset, out.size - at)
            head.copyInto(out, at, offset, offset + count)
            at += count
            offset += count
            queued -= count
            if (offset == head.size) {
                queue.removeFirst()
                offset = 0
            }
        }
        if (at < out.size) underruns += 1
        out.fill(0f, at)
    }

    private fun ask() {
        val wanted = synchronized(lock) {
            val chunks = maxOf(0, (TARGET - queued - requested + CHUNK - 1) / CHUNK)
            requested += chunks * CHUNK
            chunks * CHUNK
        }
        if (wanted > 0) pull(wanted)
    }

    private fun open(): AudioTrack {
        val format = AudioFormat.Builder()
            .setSampleRate(SAMPLE_RATE)
            .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
            .setEncoding(AudioFormat.ENCODING_PCM_FLOAT)
            .build()
        val least = AudioTrack.getMinBufferSize(SAMPLE_RATE, AudioFormat.CHANNEL_OUT_MONO, AudioFormat.ENCODING_PCM_FLOAT)
        return AudioTrack.Builder()
            .setAudioAttributes(AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA).setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build())
            .setAudioFormat(format)
            .setTransferMode(AudioTrack.MODE_STREAM)
            .setBufferSizeInBytes(maxOf(least, 2 * CHUNK * Float.SIZE_BYTES))
            .build()
    }

    companion object {
        /** The wire's audio, in hertz; Android resamples the one stream. */
        const val SAMPLE_RATE = 8_000

        /** Samples written at a time: 25 ms. */
        private const val CHUNK = 200

        /** Samples kept queued or asked for: 200 ms, to cover JavaScript's jitter. */
        private const val TARGET = 1_600

        /** Time for the first samples to come, in ms. */
        private const val START_WAIT_MS = 100L
    }
}
