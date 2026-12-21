// Opus decoding for trunker-wire audio (#249). The engine encodes every
// call as its own Opus stream (8 kHz mono, one 20 ms packet per IMBE
// frame), so a client runs one decoder per call it plays and feeds it the
// call's packets in order. Two backends behind one interface:
//
// - libopus compiled to WASM (the `opus-decoder` package, loaded on first
//   use): the default everywhere. It needs no secure context, so it works
//   on `p25 trunk --web` over plain http on a LAN IP; it decodes straight
//   to 8 kHz, bit for bit as native libopus (and `p25 listen`) does; and it
//   costs about a tenth of the CPU of WebCodecs (measured, #249).
// - WebCodecs `AudioDecoder`: only where WASM cannot load (a page whose CSP
//   forbids WebAssembly, iOS Lockdown Mode) and only in a secure context
//   (https or localhost).
//
// Both deliver Float32 samples at 8 kHz, 160 per packet, so playout and
// mixing never see which one ran. No DOM or React here: tests run in Node,
// where WebCodecs is absent.

import { AUDIO_SAMPLE_RATE_HZ } from "@trunker/protocol";

import type { OpusCallDecoder, OpusDecoderOptions } from "./opus-types.ts";
import { createWasmOpusDecoder } from "./opus-wasm.ts";
import { createWebCodecsOpusDecoder, webCodecsApi } from "./opus-webcodecs.ts";

export * from "./opus-types.ts";

/** The configuration probed for WebCodecs: the wire's audio format. */
export const OPUS_DECODER_CONFIG = {
  codec: "opus",
  sampleRate: AUDIO_SAMPLE_RATE_HZ,
  numberOfChannels: 1,
} as const;

let webCodecsProbe: Promise<boolean> | null = null;

/**
 * True when this page can decode the wire's Opus with WebCodecs: a secure
 * context whose `AudioDecoder` supports Opus at 8 kHz mono. Probed once.
 */
export function webCodecsOpusSupported(): Promise<boolean> {
  webCodecsProbe ??= probeWebCodecs();
  return webCodecsProbe;
}

async function probeWebCodecs(): Promise<boolean> {
  const api = webCodecsApi();
  if (api === null) return false;
  try {
    const support = await api.AudioDecoder.isConfigSupported(OPUS_DECODER_CONFIG);
    return support.supported === true;
  } catch {
    return false;
  }
}

/** How to create each backend's decoder; tests substitute their own. */
export type OpusBackends = {
  wasm: (options: OpusDecoderOptions) => Promise<OpusCallDecoder>;
  webcodecs: (options: OpusDecoderOptions) => OpusCallDecoder;
  webCodecsSupported: () => Promise<boolean>;
};

/** This context's backends. */
const BACKENDS: OpusBackends = {
  wasm: createWasmOpusDecoder,
  webcodecs: (options) => {
    const api = webCodecsApi();
    if (api === null) throw new Error("WebCodecs AudioDecoder is not available in this context");
    return createWebCodecsOpusDecoder(options, api);
  },
  webCodecsSupported: webCodecsOpusSupported,
};

/**
 * Create one call's decoder: WASM, or WebCodecs when WASM fails to load and
 * WebCodecs supports Opus here. Rejects with WASM's error when neither works.
 */
export async function createOpusDecoder(
  options: OpusDecoderOptions,
  backends: OpusBackends = BACKENDS,
): Promise<OpusCallDecoder> {
  if (options.backend === "webcodecs") return backends.webcodecs(options);
  try {
    return await backends.wasm(options);
  } catch (error) {
    if (options.backend === "wasm" || !(await backends.webCodecsSupported())) throw error;
    return backends.webcodecs(options);
  }
}
