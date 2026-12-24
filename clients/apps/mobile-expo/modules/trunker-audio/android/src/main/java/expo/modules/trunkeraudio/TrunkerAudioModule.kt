package expo.modules.trunkeraudio

import android.annotation.SuppressLint
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import com.facebook.react.bridge.Arguments
import com.facebook.react.bridge.ReactContext
import com.facebook.react.jstasks.HeadlessJsTaskConfig
import com.facebook.react.jstasks.HeadlessJsTaskContext
import expo.modules.kotlin.Promise
import expo.modules.kotlin.exception.CodedException
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import expo.modules.kotlin.typedarray.Float32Array
import expo.modules.kotlin.typedarray.Uint8Array

/** The app's native half: Opus, the sound output, and the media service that keeps them alive with the screen locked. */
class TrunkerAudioModule : Module(), PlaybackService.Listener {
    private val main = Handler(Looper.getMainLooper())
    private val sound = Sound { samples -> sendEvent("pull", mapOf("samples" to samples)) }

    /** Native decoders by the id JavaScript has: an address does not fit in its numbers. JavaScript's thread only. */
    private val decoders = mutableMapOf<Int, Long>()
    private var lastDecoder = 0
    private var starting: Promise? = null

    /** The headless task that keeps JavaScript's timers running, or null; the main thread only. */
    private var timers: Int? = null

    private val context get() = requireNotNull(appContext.reactContext)

    override fun definition() = ModuleDefinition {
        Name("TrunkerAudio")
        Events("pull", "control", "interrupted", "stopped", "network")

        Function("createDecoder") { ->
            val handle = OpusDecoder.create(Sound.SAMPLE_RATE)
            if (handle == 0L) throw CodedException("There is no memory for an Opus decoder")
            lastDecoder += 1
            decoders[lastDecoder] = handle
            lastDecoder
        }
        Function("decode") { decoder: Int, packet: Uint8Array, out: Float32Array ->
            val handle = decoders[decoder] ?: throw CodedException("The Opus decoder is closed")
            OpusDecoder.decode(handle, packet.toDirectBuffer(), packet.length, out.toDirectBuffer(), out.length)
        }
        Function("closeDecoder") { decoder: Int ->
            decoders.remove(decoder)?.let(OpusDecoder::destroy)
            Unit
        }

        Function("startSound") { -> sound.start() }
        Function("stopSound") { -> sound.stop() }
        Function("setVolume") { volume: Float -> sound.setVolume(volume) }
        Function("push") { samples: Float32Array ->
            val copy = FloatArray(samples.length)
            samples.toDirectBuffer().asFloatBuffer().get(copy)
            sound.push(copy)
        }
        Function("soundRunning") { -> sound.running }

        AsyncFunction("startPlayback") { title: String, text: String, muted: Boolean, promise: Promise ->
            main.post {
                starting?.reject(CodedException("Started again"))
                starting = promise
                PlaybackService.start(context, PlaybackService.NowPlaying(title, text, muted), this@TrunkerAudioModule)
            }
        }
        Function("updatePlayback") { title: String, text: String, muted: Boolean ->
            main.post { PlaybackService.show(PlaybackService.NowPlaying(title, text, muted)) }
            Unit
        }
        Function("stopPlayback") { why: String ->
            main.post {
                PlaybackService.stop(why)
                keepTimers(false)
            }
            Unit
        }
        Function("holdTimers") { ms: Int ->
            main.post {
                // React Native ends the task after its time, whatever JavaScript does.
                reactTasks()?.startTask(timersTask(ms.toLong()))
            }
            Unit
        }
        Function("beat") { lateMs: Int, page: String, wire: String, reconnects: Int, samples: Int ->
            val beat = MinuteReport.Beat(lateMs, page, wire, reconnects, if (sound.running) "running" else "none", samples, sound.takeUnderruns())
            main.post { PlaybackService.beat(beat) }
            beat.underruns()
        }
        Function("noteError") { from: String -> Diagnostics.log(context, "error", "from", from) }
        Function("readLog") { -> Diagnostics.read(context) }
        Function("shareLog") { ->
            val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, Diagnostics.read(context))
            appContext.currentActivity?.startActivity(Intent.createChooser(send, null))
            Unit
        }
        Function("clearLog") { -> Diagnostics.clear(context) }

        Function("batteryExempt") { -> context.getSystemService(PowerManager::class.java).isIgnoringBatteryOptimizations(context.packageName) }
        Function("askBatteryExemption") { -> askBatteryExemption() }

        OnDestroy {
            main.post {
                PlaybackService.stop("page ended")
                PlaybackService.forget(this@TrunkerAudioModule)
                keepTimers(false)
            }
            sound.stop()
            decoders.values.forEach(OpusDecoder::destroy)
            decoders.clear()
        }
    }

    /** Playing for hours with the screen off is what Android's exemption is for; it shows the question itself. */
    @SuppressLint("BatteryLife")
    private fun askBatteryExemption(): Boolean {
        val activity = appContext.currentActivity ?: return false
        val ask = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.fromParts("package", context.packageName, null))
        return try {
            activity.startActivity(ask)
            true
        } catch (_: ActivityNotFoundException) {
            false
        }
    }

    /** React Native stops every timer while the app is not on the screen, unless a headless task runs. */
    private fun keepTimers(keep: Boolean) {
        if (keep == (timers != null)) return
        val tasks = reactTasks() ?: return
        timers = if (keep) {
            tasks.startTask(timersTask(0))
        } else {
            timers?.let(tasks::finishTask)
            null
        }
    }

    private fun reactTasks() = (appContext.reactContext as? ReactContext)?.let(HeadlessJsTaskContext::getInstance)

    /** Ends after [timeout] ms, or only when told to if that is 0. */
    private fun timersTask(timeout: Long) = HeadlessJsTaskConfig(TIMERS_TASK, Arguments.createMap(), timeout, true)

    override fun onStarted(error: String?) {
        keepTimers(error == null)
        starting?.let { if (error == null) it.resolve() else it.reject(CodedException(error)) }
        starting = null
    }

    override fun onControl(play: Boolean) = sendEvent("control", mapOf("play" to play))

    override fun onInterrupted(on: Boolean) = sendEvent("interrupted", mapOf("on" to on))

    override fun onStopped(why: String) {
        keepTimers(false)
        sendEvent("stopped", mapOf("why" to why))
    }

    override fun onNetworkChanged() = sendEvent("network", emptyMap<String, Any>())

    private companion object {
        /** Registered in index.ts. */
        const val TIMERS_TASK = "TrunkerPlaying"
    }
}
