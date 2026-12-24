// libopus in the native module, behind client-core's decoder interface. As
// opus-wasm.ts: straight to 8 kHz, and each packet decoded at once.

import { OPUS_FRAME_SAMPLES } from "@trunker/client-core";
import type { OpusCallDecoder, OpusDecoderOptions } from "@trunker/client-core";

import type { DecoderHandle } from "../modules/trunker-audio";

/** The part of the native module used here. */
export type NativeOpus = {
  createDecoder(): DecoderHandle;
  decode(decoder: DecoderHandle, packet: Uint8Array, out: Float32Array): number;
  closeDecoder(decoder: DecoderHandle): void;
};

/** Create one call's decoder on `native`. */
export async function createNativeOpusDecoder(native: NativeOpus, options: OpusDecoderOptions): Promise<OpusCallDecoder> {
  const decoder = native.createDecoder();
  let closed = false;
  return {
    backend: "wasm", // the same libopus; the interface has no name for this one yet
    decode(packet) {
      if (closed) return;
      const samples = new Float32Array(OPUS_FRAME_SAMPLES);
      const written = native.decode(decoder, packet, samples);
      if (written !== OPUS_FRAME_SAMPLES) {
        options.onError?.(new Error(`Opus packet did not decode to ${OPUS_FRAME_SAMPLES} samples: ${written}`));
        samples.fill(0);
      }
      options.onPcm(samples);
    },
    flush: () => Promise.resolve(),
    close() {
      if (closed) return;
      closed = true;
      native.closeDecoder(decoder);
    },
  };
}
