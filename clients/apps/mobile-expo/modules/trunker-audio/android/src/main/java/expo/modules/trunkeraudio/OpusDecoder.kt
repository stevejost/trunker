package expo.modules.trunkeraudio

import java.nio.ByteBuffer

/** libopus, by handle (opus_jni.cpp). The buffers must be direct. */
internal object OpusDecoder {
    init {
        System.loadLibrary("trunker_opus")
    }

    /** A decoder's handle; 0 when there is no memory for it. */
    @JvmStatic external fun create(sampleRate: Int): Long

    /** The samples written to [out], or a negative libopus error. */
    @JvmStatic external fun decode(handle: Long, packet: ByteBuffer, packetBytes: Int, out: ByteBuffer, outSamples: Int): Int

    @JvmStatic external fun destroy(handle: Long)
}
