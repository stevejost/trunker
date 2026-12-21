// The WebCodecs Opus backend. `AudioDecoder` exists only in secure contexts
// (https, localhost). Chromium outputs Opus at 48 kHz whatever rate it is
// configured with (measured, #249), so the samples go through a Decimator
// to 8 kHz; a browser that honours 8 kHz passes straight through.
//
// The types below are the slice of WebCodecs this file uses: the package
// compiles without the DOM library, and tests substitute a fake.

import { AUDIO_SAMPLE_RATE_HZ } from "@trunker/protocol";

import { Decimator } from "./decimate.ts";
import { OPUS_FRAME_SAMPLES } from "./opus-types.ts";
import type { OpusCallDecoder, OpusDecoderOptions } from "./opus-types.ts";

/** Microseconds in one decoded packet (EncodedAudioChunk timestamps are µs). */
const PACKET_MICROSECONDS = (OPUS_FRAME_SAMPLES * 1_000_000) / AUDIO_SAMPLE_RATE_HZ;

/** The parts of a WebCodecs `AudioData` this backend reads. */
export type AudioDataLike = {
  readonly sampleRate: number;
  readonly numberOfFrames: number;
  copyTo(destination: Float32Array, options: { planeIndex: number; format?: string }): void;
  close(): void;
};

/** The parts of a WebCodecs `AudioDecoder` this backend uses. */
export type AudioDecoderLike = {
  readonly state: string;
  configure(config: { codec: string; sampleRate: number; numberOfChannels: number }): void;
  decode(chunk: unknown): void;
  flush(): Promise<void>;
  close(): void;
};

/** The WebCodecs constructors, as globals or a test's fakes. */
export type WebCodecsApi = {
  AudioDecoder: {
    new (init: { output: (data: AudioDataLike) => void; error: (error: Error) => void }): AudioDecoderLike;
    isConfigSupported(config: {
      codec: string;
      sampleRate: number;
      numberOfChannels: number;
    }): Promise<{ supported?: boolean }>;
  };
  EncodedAudioChunk: new (init: { type: "key"; timestamp: number; data: Uint8Array }) => unknown;
};

/** This context's WebCodecs, or null where there is none (insecure context, Node, old browser). */
export function webCodecsApi(): WebCodecsApi | null {
  const scope = globalThis as Partial<WebCodecsApi>;
  if (typeof scope.AudioDecoder !== "function" || typeof scope.EncodedAudioChunk !== "function") return null;
  return { AudioDecoder: scope.AudioDecoder, EncodedAudioChunk: scope.EncodedAudioChunk };
}

/** Copy an AudioData's first channel out as 32-bit floats. */
function readSamples(data: AudioDataLike): Float32Array {
  const samples = new Float32Array(data.numberOfFrames);
  data.copyTo(samples, { planeIndex: 0, format: "f32-planar" });
  return samples;
}

/** Create one call's decoder on `api`'s AudioDecoder. */
export function createWebCodecsOpusDecoder(options: OpusDecoderOptions, api: WebCodecsApi): OpusCallDecoder {
  let decimator: Decimator | null = null;
  let closed = false;
  let sequence = 0;

  const output = (data: AudioDataLike): void => {
    try {
      if (closed) return;
      if (decimator?.factor !== data.sampleRate / AUDIO_SAMPLE_RATE_HZ) {
        decimator = new Decimator(data.sampleRate, AUDIO_SAMPLE_RATE_HZ);
      }
      options.onPcm(decimator.process(readSamples(data)));
    } catch (error) {
      // An output this backend cannot convert (e.g. a 12 kHz one): keep the cadence.
      options.onError?.(error instanceof Error ? error : new Error(String(error)));
      options.onPcm(new Float32Array(OPUS_FRAME_SAMPLES));
    } finally {
      data.close();
    }
  };
  const failed = (error: Error): void => {
    closed = true;
    options.onError?.(error);
  };
  const decoder = new api.AudioDecoder({ output, error: failed });
  decoder.configure({ codec: "opus", sampleRate: AUDIO_SAMPLE_RATE_HZ, numberOfChannels: 1 });

  return {
    backend: "webcodecs",
    decode(packet: Uint8Array): void {
      if (closed) return;
      const timestamp = sequence * PACKET_MICROSECONDS;
      sequence += 1;
      decoder.decode(new api.EncodedAudioChunk({ type: "key", timestamp, data: packet }));
    },
    async flush(): Promise<void> {
      if (!closed) await decoder.flush();
    },
    close(): void {
      if (closed) return;
      closed = true;
      if (decoder.state !== "closed") decoder.close();
    },
  };
}
