#include "trunker_opus.h"

#include <limits.h>
#include <opus.h>

void *trunker_opus_create(int32_t sample_rate) {
    int error = OPUS_OK;
    OpusDecoder *decoder = opus_decoder_create(sample_rate, 1, &error);
    return error == OPUS_OK ? decoder : NULL;
}

int32_t trunker_opus_decode(void *decoder, const uint8_t *packet, size_t packet_bytes, float *out, size_t out_samples) {
    // An empty packet would mean a lost one, which libopus conceals: not what an empty packet of ours is.
    if (decoder == NULL || packet == NULL || out == NULL || packet_bytes == 0 || packet_bytes > INT_MAX || out_samples > INT_MAX) return OPUS_BAD_ARG;
    return opus_decode_float(decoder, packet, (opus_int32)packet_bytes, out, (int)out_samples, 0);
}

void trunker_opus_destroy(void *decoder) {
    if (decoder != NULL) opus_decoder_destroy(decoder);
}
