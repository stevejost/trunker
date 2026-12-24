// OpusDecoder.kt's native half: libopus decoding one call's packets.
#include <jni.h>
#include <opus.h>

extern "C" JNIEXPORT jlong JNICALL
Java_expo_modules_trunkeraudio_OpusDecoder_create(JNIEnv *, jclass, jint sample_rate) {
    int error = OPUS_OK;
    OpusDecoder *decoder = opus_decoder_create(sample_rate, 1, &error);
    return error == OPUS_OK ? reinterpret_cast<jlong>(decoder) : 0;
}

// Returns the samples written to `out`, or a negative libopus error. Both buffers are direct.
extern "C" JNIEXPORT jint JNICALL
Java_expo_modules_trunkeraudio_OpusDecoder_decode(JNIEnv *env, jclass, jlong handle, jobject packet, jint packet_bytes, jobject out, jint out_samples) {
    auto *data = static_cast<const unsigned char *>(env->GetDirectBufferAddress(packet));
    auto *samples = static_cast<float *>(env->GetDirectBufferAddress(out));
    if (handle == 0 || data == nullptr || packet_bytes <= 0 || samples == nullptr) return OPUS_BAD_ARG;
    return opus_decode_float(reinterpret_cast<OpusDecoder *>(handle), data, packet_bytes, samples, out_samples, 0);
}

extern "C" JNIEXPORT void JNICALL
Java_expo_modules_trunkeraudio_OpusDecoder_destroy(JNIEnv *, jclass, jlong handle) {
    opus_decoder_destroy(reinterpret_cast<OpusDecoder *>(handle));
}
