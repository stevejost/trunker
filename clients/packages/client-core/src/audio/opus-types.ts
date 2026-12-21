// The interface both Opus backends implement (see opus.ts).

import { AUDIO_FRAME_MS, AUDIO_SAMPLE_RATE_HZ } from "@trunker/protocol";

/** Milliseconds in one second. */
const MS_PER_SECOND = 1_000;

/** Samples in one decoded packet: 20 ms at 8 kHz. */
export const OPUS_FRAME_SAMPLES = (AUDIO_SAMPLE_RATE_HZ * AUDIO_FRAME_MS) / MS_PER_SECOND;

/** Which implementation decodes. */
export type OpusBackend = "webcodecs" | "wasm";

/** What a decoder reports to its owner. */
export type OpusDecoderOptions = {
  /**
   * One packet's samples, in packet order: `OPUS_FRAME_SAMPLES` floats in
   * [−1, 1] at 8 kHz. It may run inside `decode` (WASM) or later (WebCodecs).
   */
  onPcm: (samples: Float32Array) => void;
  /**
   * A packet that would not decode (its 20 ms is delivered as silence, so
   * the cadence holds), or a WebCodecs decoder that failed and closed (no
   * more samples come; the owner may create a new decoder).
   */
  onError?: (error: Error) => void;
  /** Use only this backend; by default WASM, and WebCodecs where WASM cannot load. */
  backend?: OpusBackend;
};

/** One call's Opus decoder. */
export type OpusCallDecoder = {
  readonly backend: OpusBackend;
  /** Queue one packet (an audio frame's `data`). Samples come through `onPcm`. */
  decode(packet: Uint8Array): void;
  /** Resolves once every queued packet's samples have reached `onPcm`. */
  flush(): Promise<void>;
  /** Release the decoder. Nothing reaches `onPcm` afterwards. */
  close(): void;
};
