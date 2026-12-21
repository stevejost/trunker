// The Opus decoders against packets from the Rust encoder
// (test/fixtures/opus/, written by crates/wire/tests/opus_fixtures.rs):
// the WASM backend for real, and the WebCodecs backend on a fake
// AudioDecoder that behaves as Chromium's does (48 kHz out, one output per
// packet, asynchronous), built from the same libopus at 48 kHz.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, it } from "node:test";

import { OpusDecoder } from "opus-decoder";
import { decodeFrame, readFrame } from "@trunker/protocol";

import {
  Decimator,
  OPUS_FRAME_SAMPLES,
  createOpusDecoder,
  webCodecsOpusSupported,
} from "../src/index.ts";
import type { OpusBackends, OpusCallDecoder, OpusDecoderOptions } from "../src/index.ts";
import { createWebCodecsOpusDecoder } from "../src/audio/opus-webcodecs.ts";
import type { AudioDataLike, WebCodecsApi } from "../src/audio/opus-webcodecs.ts";

const FIXTURES = join(import.meta.dirname, "fixtures", "opus");

type Segment = { name: string; start: number; end: number };
const meta = JSON.parse(readFileSync(join(FIXTURES, "voice_sweep.json"), "utf8")) as {
  packets: number;
  call_id: number;
  segments: Segment[];
};

/** The fixture's Opus packets, read as a client reads the TCP stream. */
function packets(): Uint8Array[] {
  const stream = new Uint8Array(readFileSync(join(FIXTURES, "voice_sweep.bin")));
  const out: Uint8Array[] = [];
  for (let offset = 0; offset < stream.length; ) {
    const { frame, end } = readFrame(stream, offset);
    const message = decodeFrame(frame);
    assert.equal(message.kind, "audio");
    if (message.kind === "audio") out.push(message.audio.data);
    offset = end;
  }
  return out;
}

/** A 16-bit little-endian PCM fixture as floats in [−1, 1). */
function pcm(file: string): Float32Array {
  const bytes = readFileSync(join(FIXTURES, file));
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.length);
  return Float32Array.from({ length: bytes.length / 2 }, (_, i) => view.getInt16(2 * i, true) / 32768);
}

/** SNR in dB of `test` against `reference` over [start, end), `test` delayed by `lag` samples. */
function snrDb(reference: Float32Array, test: Float32Array, lag = 0, start = 0, end = reference.length): number {
  let signal = 0;
  let noise = 0;
  for (let n = start; n < Math.min(end, test.length - lag); n += 1) {
    const r = reference[n] ?? 0;
    const e = r - (test[n + lag] ?? 0);
    signal += r * r;
    noise += e * e;
  }
  return 10 * Math.log10(signal / noise);
}

/** How many samples `test` lags `reference`, 0 to `maxLag`, by best cross-correlation. */
function delay(reference: Float32Array, test: Float32Array, maxLag: number): number {
  let best = 0;
  let bestScore = -Infinity;
  for (let lag = 0; lag <= maxLag; lag += 1) {
    let score = 0;
    for (let n = 0; n + lag < test.length; n += 1) score += (reference[n] ?? 0) * (test[n + lag] ?? 0);
    if (score > bestScore) [best, bestScore] = [lag, score];
  }
  return best;
}

/** DFT frame for spectra: 32 ms at 8 kHz, Hann-windowed, half overlapped. */
const SPECTRUM_FRAME = 256;

/** Highest bin compared: 3.6 kHz, the top of P25 voice. */
const SPECTRUM_TOP_BIN = Math.round((3_600 / 8_000) * SPECTRUM_FRAME);

/** Average magnitude spectrum of `samples` over [start, end), bins 1 to 3.6 kHz. */
function spectrum(samples: Float32Array, start: number, end: number): Float64Array {
  const power = new Float64Array(SPECTRUM_TOP_BIN);
  for (let frame = start; frame + SPECTRUM_FRAME <= end; frame += SPECTRUM_FRAME / 2) {
    for (let bin = 1; bin < SPECTRUM_TOP_BIN; bin += 1) {
      let re = 0;
      let im = 0;
      for (let n = 0; n < SPECTRUM_FRAME; n += 1) {
        const angle = (2 * Math.PI * n) / SPECTRUM_FRAME;
        const value = (samples[frame + n] ?? 0) * (0.5 - 0.5 * Math.cos(angle));
        re += value * Math.cos(angle * bin);
        im -= value * Math.sin(angle * bin);
      }
      power[bin] = (power[bin] ?? 0) + re * re + im * im;
    }
  }
  return power.map(Math.sqrt);
}

/**
 * SNR in dB of `test`'s magnitude spectrum against `reference`'s within a
 * segment: blind to phase, which differs between libopus's 8 kHz output and
 * its 48 kHz one (the upsampler's phase response is not linear).
 */
function spectralSnrDb(reference: Float32Array, test: Float32Array, lag: number, segment: Segment): number {
  const margin = SPECTRUM_FRAME / 8;
  const want = spectrum(reference, segment.start + margin, segment.end - margin);
  const got = spectrum(test, segment.start + margin + lag, segment.end - margin + lag);
  let signal = 0;
  let noise = 0;
  want.forEach((magnitude, bin) => {
    signal += magnitude * magnitude;
    noise += (magnitude - (got[bin] ?? 0)) ** 2;
  });
  return 10 * Math.log10(signal / noise);
}

/** Decode every packet and collect the samples in order. */
async function decodeAll(options: Omit<OpusDecoderOptions, "onPcm">, make = createOpusDecoder) {
  const blocks: Float32Array[] = [];
  const errors: Error[] = [];
  const decoder: OpusCallDecoder = await make({ ...options, onPcm: (s) => blocks.push(s), onError: (e) => errors.push(e) });
  for (const packet of packets()) decoder.decode(packet);
  await decoder.flush();
  decoder.close();
  const samples = new Float32Array(blocks.length * OPUS_FRAME_SAMPLES);
  blocks.forEach((block, i) => samples.set(block, i * OPUS_FRAME_SAMPLES));
  return { decoder, blocks, errors, samples };
}

/**
 * Largest sample-to-sample step at packet edges, over the largest step
 * inside packets, within one segment. A click at the edges makes it > 1.
 */
function edgeStepRatio(samples: Float32Array, segment: Segment): number {
  let edge = 0;
  let inner = 0;
  for (let n = segment.start + 1; n < segment.end; n += 1) {
    const step = Math.abs((samples[n] ?? 0) - (samples[n - 1] ?? 0));
    if (n % OPUS_FRAME_SAMPLES === 0) edge = Math.max(edge, step);
    else inner = Math.max(inner, step);
  }
  return edge / inner;
}

/** A fake WebCodecs: libopus at 48 kHz, outputs one microtask later, like Chromium. */
function fakeWebCodecs(): WebCodecsApi {
  class FakeChunk {
    readonly data: Uint8Array;
    constructor(init: { data: Uint8Array }) {
      this.data = init.data;
    }
  }
  class FakeDecoder {
    state = "unconfigured";
    readonly #init: { output: (data: AudioDataLike) => void };
    readonly #opus = new OpusDecoder({ sampleRate: 48_000, channels: 1 });
    #pending: Promise<void> = this.#opus.ready;
    constructor(init: { output: (data: AudioDataLike) => void }) {
      this.#init = init;
    }
    static isConfigSupported() {
      return Promise.resolve({ supported: true });
    }
    configure() {
      this.state = "configured";
    }
    decode(chunk: unknown) {
      this.#pending = this.#pending.then(() => {
        const samples = this.#opus.decodeFrame((chunk as FakeChunk).data).channelData[0] ?? new Float32Array();
        this.#init.output({
          sampleRate: 48_000,
          numberOfFrames: samples.length,
          copyTo: (destination) => destination.set(samples),
          close: () => {},
        });
      });
    }
    flush() {
      return this.#pending;
    }
    close() {
      this.state = "closed";
      void this.#pending.then(() => this.#opus.free());
    }
  }
  return { AudioDecoder: FakeDecoder, EncodedAudioChunk: FakeChunk };
}

describe("Opus fixtures", () => {
  it("hold one call of 150 packets from the Rust encoder", () => {
    assert.equal(packets().length, meta.packets);
    assert.equal(pcm("voice_sweep_source.pcm").length, meta.packets * OPUS_FRAME_SAMPLES);
  });
});

describe("WASM backend", () => {
  it("is the default, and Node has no WebCodecs", async () => {
    assert.equal(await webCodecsOpusSupported(), false);
    const { decoder } = await decodeAll({});
    assert.equal(decoder.backend, "wasm");
  });

  it("decodes every packet to 160 samples, as native libopus does", async () => {
    const { blocks, errors, samples } = await decodeAll({ backend: "wasm" });
    assert.deepEqual(errors, []);
    assert.equal(blocks.length, meta.packets);
    assert.ok(blocks.every((block) => block.length === OPUS_FRAME_SAMPLES));
    // Same libopus, float build against Rust's fixed-point one: within a rounding step.
    const snr = snrDb(pcm("voice_sweep_libopus.pcm"), samples);
    assert.ok(snr > 60, `WASM vs native libopus: ${snr.toFixed(1)} dB`);
  });

  it("keeps packet edges continuous", async () => {
    const { samples } = await decodeAll({ backend: "wasm" });
    for (const segment of meta.segments.filter((s) => s.name !== "silence")) {
      const ratio = edgeStepRatio(samples, segment);
      assert.ok(ratio <= 1, `${segment.name}: edge step ${ratio.toFixed(2)} × the largest inner step`);
    }
  });

  it("delivers silence and an error for a packet that will not decode", async () => {
    const blocks: Float32Array[] = [];
    const errors: Error[] = [];
    const decoder = await createOpusDecoder({ backend: "wasm", onPcm: (s) => blocks.push(s), onError: (e) => errors.push(e) });
    const quiet = console.error;
    console.error = () => {}; // the package logs libopus errors itself
    try {
      decoder.decode(Uint8Array.of(0x0b)); // code 3 with no frame count byte (RFC 6716 §3.2.5)
    } finally {
      console.error = quiet;
      decoder.close();
    }
    assert.equal(errors.length, 1);
    assert.deepEqual(blocks, [new Float32Array(OPUS_FRAME_SAMPLES)]);
  });

  it("delivers nothing after close", async () => {
    const blocks: Float32Array[] = [];
    const decoder = await createOpusDecoder({ backend: "wasm", onPcm: (s) => blocks.push(s) });
    decoder.close();
    decoder.decode(packets()[0] ?? new Uint8Array());
    assert.equal(blocks.length, 0);
  });
});

describe("WebCodecs backend (fake Chromium decoder)", () => {
  const make = (options: OpusDecoderOptions) => Promise.resolve(createWebCodecsOpusDecoder(options, fakeWebCodecs()));

  it("decimates 48 kHz output to 160 samples a packet, in order", async () => {
    const { decoder, blocks, errors } = await decodeAll({}, make);
    assert.equal(decoder.backend, "webcodecs");
    assert.deepEqual(errors, []);
    assert.equal(blocks.length, meta.packets);
    assert.ok(blocks.every((block) => block.length === OPUS_FRAME_SAMPLES));
  });

  it("has the 8 kHz libopus decode's spectrum", async () => {
    const { samples } = await decodeAll({}, make);
    const reference = pcm("voice_sweep_libopus.pcm");
    const lag = delay(reference, samples, 40);
    assert.ok(lag < 40, `delay ${lag} samples`);
    for (const segment of meta.segments.filter((s) => s.name !== "silence")) {
      const snr = spectralSnrDb(reference, samples, lag, segment);
      assert.ok(snr > 40, `${segment.name}: spectra differ, ${snr.toFixed(1)} dB at lag ${lag}`);
    }
  });

  it("keeps packet edges continuous", async () => {
    const { samples } = await decodeAll({}, make);
    for (const segment of meta.segments.filter((s) => s.name !== "silence")) {
      const ratio = edgeStepRatio(samples, segment);
      assert.ok(ratio <= 1, `${segment.name}: edge step ${ratio.toFixed(2)} × the largest inner step`);
    }
  });

  it("reports a decoder failure and stops", async () => {
    const errors: Error[] = [];
    const api = fakeWebCodecs();
    let fail: (error: Error) => void = () => {};
    const Failing = class extends api.AudioDecoder {
      constructor(init: { output: (data: AudioDataLike) => void; error: (error: Error) => void }) {
        super(init);
        fail = init.error;
      }
    };
    const blocks: Float32Array[] = [];
    const decoder = createWebCodecsOpusDecoder(
      { onPcm: (s) => blocks.push(s), onError: (e) => errors.push(e) },
      { ...api, AudioDecoder: Failing },
    );
    fail(new Error("EncodingError"));
    decoder.decode(packets()[0] ?? new Uint8Array());
    await decoder.flush();
    decoder.close();
    assert.equal(errors.length, 1);
    assert.equal(blocks.length, 0);
  });
});

describe("backend choice", () => {
  const wasmFails: OpusBackends["wasm"] = () => Promise.reject(new Error("CompileError: WebAssembly is disallowed"));
  const viaWebCodecs: OpusBackends["webcodecs"] = (options) => createWebCodecsOpusDecoder(options, fakeWebCodecs());
  const options = { onPcm: () => {} };

  it("falls back to WebCodecs when WASM will not load", async () => {
    const backends = { wasm: wasmFails, webcodecs: viaWebCodecs, webCodecsSupported: () => Promise.resolve(true) };
    const decoder = await createOpusDecoder(options, backends);
    assert.equal(decoder.backend, "webcodecs");
    decoder.close();
  });

  it("rejects with WASM's error when WebCodecs cannot stand in", async () => {
    const backends = { wasm: wasmFails, webcodecs: viaWebCodecs, webCodecsSupported: () => Promise.resolve(false) };
    await assert.rejects(createOpusDecoder(options, backends), /WebAssembly is disallowed/);
  });

  it("does not fall back from a backend the caller chose", async () => {
    const backends = { wasm: wasmFails, webcodecs: viaWebCodecs, webCodecsSupported: () => Promise.resolve(true) };
    await assert.rejects(createOpusDecoder({ ...options, backend: "wasm" }, backends), /WebAssembly is disallowed/);
  });
});

describe("Decimator", () => {
  const tone = (hz: number, rate: number, length: number) =>
    Float32Array.from({ length }, (_, n) => Math.sin((2 * Math.PI * hz * n) / rate));
  const rms = (samples: Float32Array) => Math.sqrt(samples.reduce((sum, s) => sum + s * s, 0) / samples.length);

  it("passes voice and stops what would alias onto it", () => {
    for (const [hz, low, high] of [
      [1_000, 0.99, 1.01],
      [3_000, 0.98, 1.02],
      [5_000, 0, 0.001], // −60 dB: would fold onto 3 kHz
    ] as const) {
      const out = new Decimator(48_000, 8_000).process(tone(hz, 48_000, 9_600));
      const level = rms(out.subarray(100)) / Math.SQRT1_2;
      assert.ok(level >= low && level <= high, `${hz} Hz: gain ${level.toFixed(4)}`);
    }
  });

  it("gives the same output whatever the block sizes", () => {
    const input = tone(700, 48_000, 4_800);
    const whole = new Decimator(48_000, 8_000).process(input);
    const pieces = new Decimator(48_000, 8_000);
    const parts: number[] = [];
    for (let at = 0, size = 1; at < input.length; at += size, size = (size * 7) % 23 || 5) {
      parts.push(...pieces.process(input.subarray(at, Math.min(input.length, at + size))));
    }
    assert.deepEqual(Float32Array.from(parts), whole);
  });

  it("passes 8 kHz through and refuses a fractional ratio", () => {
    const input = tone(400, 8_000, 160);
    assert.deepEqual(new Decimator(8_000, 8_000).process(input), input);
    assert.throws(() => new Decimator(12_000, 8_000), RangeError);
  });
});
