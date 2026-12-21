// The WASM Opus backend: libopus (BSD-3-Clause) compiled to WebAssembly by
// the `opus-decoder` package (MIT; wasm-audio-decoders). The WASM is inlined
// in the package's JavaScript, so it loads over plain http too. It is
// imported on first use, so bundlers put it in its own chunk and pages that
// use WebCodecs never fetch it. libopus decodes straight to 8 kHz.

import { AUDIO_SAMPLE_RATE_HZ } from "@trunker/protocol";

import { OPUS_FRAME_SAMPLES } from "./opus-types.ts";
import type { OpusCallDecoder, OpusDecoderOptions } from "./opus-types.ts";

/** Create one call's decoder on libopus in WASM; resolves once it is ready. */
export async function createWasmOpusDecoder(options: OpusDecoderOptions): Promise<OpusCallDecoder> {
  const { OpusDecoder } = await import("opus-decoder");
  const decoder = new OpusDecoder({ sampleRate: AUDIO_SAMPLE_RATE_HZ, channels: 1 });
  await decoder.ready;
  let closed = false;

  return {
    backend: "wasm",
    decode(packet: Uint8Array): void {
      if (closed) return;
      const decoded = decoder.decodeFrame(packet);
      const samples = decoded.channelData[0];
      if (decoded.errors.length > 0 || samples === undefined || samples.length !== OPUS_FRAME_SAMPLES) {
        const reason = decoded.errors[0]?.message ?? `${decoded.samplesDecoded} samples`;
        options.onError?.(new Error(`Opus packet did not decode to ${OPUS_FRAME_SAMPLES} samples: ${reason}`));
        options.onPcm(new Float32Array(OPUS_FRAME_SAMPLES));
        return;
      }
      options.onPcm(samples);
    },
    flush(): Promise<void> {
      return Promise.resolve();
    },
    close(): void {
      if (closed) return;
      closed = true;
      decoder.free();
    },
  };
}
