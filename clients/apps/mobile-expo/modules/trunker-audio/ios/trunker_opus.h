// libopus decoding one call's packets, as far as Swift needs it.
#ifndef TRUNKER_OPUS_H
#define TRUNKER_OPUS_H

#include <stddef.h>
#include <stdint.h>

/// A mono decoder; null when there is no memory for it.
void *trunker_opus_create(int32_t sample_rate);

/// The samples written to `out`, or a negative libopus error.
int32_t trunker_opus_decode(void *decoder, const uint8_t *packet, size_t packet_bytes, float *out, size_t out_samples);

void trunker_opus_destroy(void *decoder);

#endif
