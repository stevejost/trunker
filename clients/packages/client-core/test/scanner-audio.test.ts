// The scanner's audio without Web Audio (#252), on fake Opus decoders: one
// decoder per call, packets queued until it is ready, PCM kept for Replay,
// the live call played through the mixer, a flushing decoder's tail
// played before the next call, and replay clips.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { AudioStore, FADE_SAMPLES, OPUS_FRAME_SAMPLES, PREBUFFER_SAMPLES, ScannerAudio } from "../src/index.ts";
import type { OpusCallDecoder, OpusDecoderOptions } from "../src/index.ts";

/** A packet whose decoded block is all `value / 100`. */
const packet = (value: number): Uint8Array => Uint8Array.of(value);

/** A block of decoded samples, all `level`. */
const block = (level: number): Float32Array => new Float32Array(OPUS_FRAME_SAMPLES).fill(level);

/**
 * Fake decoders. Each decodes a packet to a block of `packet[0] / 100`, at
 * once, or (`deferred`) only when flushed, as WebCodecs may. Creation waits
 * for `release()` when `gated`.
 */
class FakeDecoders {
  readonly created: { options: OpusDecoderOptions; closed: boolean; decoded: number[] }[] = [];
  deferred = false;
  gated = false;
  fail = false;
  #gate: (() => void)[] = [];

  readonly create = (options: OpusDecoderOptions): Promise<OpusCallDecoder> => {
    if (this.fail) return Promise.reject(new Error("no decoder here"));
    const record = { options, closed: false, decoded: [] as number[] };
    this.created.push(record);
    const held: number[] = [];
    const emit = (value: number): void => options.onPcm(block(value / 100));
    const decoder: OpusCallDecoder = {
      backend: "wasm",
      decode: (data) => {
        const value = data[0] ?? 0;
        record.decoded.push(value);
        if (this.deferred) held.push(value);
        else emit(value);
      },
      flush: async () => {
        for (const value of held.splice(0)) emit(value);
      },
      close: () => {
        record.closed = true;
      },
    };
    if (!this.gated) return Promise.resolve(decoder);
    return new Promise((resolve) => this.#gate.push(() => resolve(decoder)));
  };

  release(): void {
    for (const open of this.#gate.splice(0)) open();
  }
}

/** Let resolved promises run. */
const settle = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

function rig() {
  const decoders = new FakeDecoders();
  const deferred: (() => void)[] = [];
  const errors: Error[] = [];
  const store = new AudioStore();
  const audio = new ScannerAudio(store, {
    createDecoder: decoders.create,
    defer: (callback) => deferred.push(callback),
    onError: (error) => errors.push(error),
  });
  audio.running = true;
  return { audio, store, decoders, deferred, errors };
}

const CALL_A = { id: 1, key: "1@1000", talkgroup: 4101 };
const CALL_B = { id: 2, key: "2@2000", talkgroup: 5201 };

/** Render `samples` 8 kHz samples. */
function render(audio: ScannerAudio, samples: number): Float32Array {
  const out = new Float32Array(samples);
  audio.render(out);
  return out;
}

/** Enough packets to fill the jitter buffer and one render of `renderSamples`. */
function blocksToStart(renderSamples: number): number {
  return Math.ceil((PREBUFFER_SAMPLES + renderSamples) / OPUS_FRAME_SAMPLES);
}

describe("ScannerAudio", () => {
  it("keeps every clear call's PCM for Replay, one decoder per call", async () => {
    const { audio, store, decoders } = rig();
    audio.packet(CALL_A, packet(10));
    audio.packet(CALL_B, packet(20));
    audio.packet(CALL_A, packet(30));
    await settle(); // decoders are created asynchronously
    assert.equal(decoders.created.length, 2);
    assert.deepEqual(store.forCall(CALL_A.key).map((b) => b[0]), [0.1, 0.3].map(Math.fround));
    assert.deepEqual(store.lastOfTalkgroup(CALL_B.talkgroup, 10).map((b) => b.length), [OPUS_FRAME_SAMPLES]);
  });

  it("queues packets in order until the decoder is ready", async () => {
    const { audio, decoders, store } = rig();
    decoders.gated = true;
    audio.packet(CALL_A, packet(1));
    audio.packet(CALL_A, packet(2));
    assert.equal(store.has(CALL_A.key), false);
    decoders.release();
    await settle();
    audio.packet(CALL_A, packet(3));
    assert.deepEqual(decoders.created[0]?.decoded, [1, 2, 3]);
    assert.equal(store.forCall(CALL_A.key).length, 3);
  });

  it("plays only the live call, after the jitter buffer fills", async () => {
    const { audio } = rig();
    audio.startLive(CALL_A.id);
    assert.equal(audio.liveCallId, CALL_A.id);
    const size = 512;
    for (let n = 0; n < blocksToStart(size); n += 1) {
      audio.packet(CALL_A, packet(50));
      audio.packet(CALL_B, packet(90));
    }
    await settle();
    const out = render(audio, size);
    assert.ok(out.some((v) => Math.abs(v - 0.5) < 1e-6), "call A sounds");
    assert.ok(out.every((v) => v <= 0.5 + 1e-6), "call B does not");
  });

  it("plays nothing while the output is not running", async () => {
    const { audio, store } = rig();
    audio.running = false;
    audio.startLive(CALL_A.id);
    assert.equal(audio.liveCallId, null, "the owner re-syncs once it runs");
    audio.packet(CALL_A, packet(50));
    await settle();
    assert.equal(store.forCall(CALL_A.key).length, 1, "but Replay still keeps it");
    assert.equal(audio.playClip(store.forCall(CALL_A.key)), false);
  });

  it("ends a call: its decoder flushes, the tail plays out, then it closes", async () => {
    const { audio, decoders } = rig();
    decoders.deferred = true;
    audio.startLive(CALL_A.id);
    for (let n = 0; n < 3; n += 1) audio.packet(CALL_A, packet(40));
    await settle();
    const ended = audio.endCall(CALL_A.id);
    audio.finishLive();
    audio.startLive(CALL_B.id);
    assert.equal(decoders.created[0]?.closed, false, "still flushing");
    await ended;
    assert.equal(decoders.created[0]?.closed, true);
    const out = render(audio, 3 * OPUS_FRAME_SAMPLES + 100);
    const loud = out.filter((v) => Math.abs(v - 0.4) < 1e-6).length;
    assert.ok(loud >= 3 * OPUS_FRAME_SAMPLES - 50, `the flushed tail played (${loud})`);
    assert.deepEqual(audio.mixer.streams.map((s) => s.id), [CALL_B.id], "the next call follows");
  });

  it("a live call with no audio finishes at once, so the next one is not held up", () => {
    const { audio } = rig();
    audio.startLive(CALL_A.id);
    audio.finishLive();
    audio.startLive(CALL_B.id);
    render(audio, 64);
    assert.deepEqual(audio.mixer.streams.map((s) => s.id), [CALL_B.id]);
  });

  it("stopLive cuts the call off; later packets of it are not queued", () => {
    const { audio } = rig();
    audio.startLive(CALL_A.id);
    audio.packet(CALL_A, packet(50));
    audio.stopLive();
    audio.packet(CALL_A, packet(50));
    assert.equal(audio.liveCallId, null);
    assert.deepEqual(audio.mixer.streams, []);
  });

  it("a replay clip replaces live audio, and its end is reported outside the audio callback", async () => {
    const { audio, store, deferred } = rig();
    let ended = 0;
    audio.onClipEnd = () => {
      ended += 1;
    };
    audio.startLive(CALL_A.id);
    audio.packet(CALL_A, packet(25));
    audio.packet(CALL_A, packet(25));
    await settle();
    assert.ok(audio.playClip(store.forCall(CALL_A.key)));
    assert.equal(audio.liveCallId, null);
    audio.packet(CALL_A, packet(25));
    assert.deepEqual(audio.mixer.streams.map((s) => s.id), ["clip"], "live audio stays out of the clip");
    const out = render(audio, 2 * OPUS_FRAME_SAMPLES + 50);
    assert.ok(out.slice(FADE_SAMPLES, 2 * OPUS_FRAME_SAMPLES).every((v) => Math.abs(v - 0.25) < 1e-6));
    assert.equal(ended, 0);
    assert.equal(deferred.length, 1);
    deferred[0]?.();
    assert.equal(ended, 1);
    assert.equal(audio.clip, null);
  });

  it("stopClip ends a clip at once", async () => {
    const { audio, store } = rig();
    let ended = 0;
    audio.onClipEnd = () => {
      ended += 1;
    };
    audio.packet(CALL_A, packet(25));
    await settle();
    assert.ok(audio.playClip(store.forCall(CALL_A.key)));
    audio.stopClip();
    assert.equal(ended, 1);
    assert.equal(audio.clip, null);
    assert.equal(audio.playClip([]), false, "nothing to play");
  });

  it("endAll flushes every decoder; close closes them at once", async () => {
    const { audio, decoders } = rig();
    audio.packet(CALL_A, packet(1));
    audio.packet(CALL_B, packet(2));
    await audio.endAll();
    assert.deepEqual(decoders.created.map((d) => d.closed), [true, true]);
    audio.packet(CALL_A, packet(3));
    assert.equal(decoders.created.length, 3, "a call seen again gets a fresh decoder");
    audio.close();
    await settle();
    assert.equal(decoders.created[2]?.closed, true);
  });

  it("a decoder that will not start drops its call's audio and reports it", async () => {
    const { audio, decoders, errors, store } = rig();
    decoders.fail = true;
    audio.packet(CALL_A, packet(1));
    await settle();
    audio.packet(CALL_A, packet(2));
    assert.equal(store.has(CALL_A.key), false);
    assert.equal(errors.length, 1);
    assert.match(errors[0]?.message ?? "", /no decoder here/);
  });

  it("a decoder that resolves after its call was closed is closed too", async () => {
    const { audio, decoders } = rig();
    decoders.gated = true;
    audio.packet(CALL_A, packet(1));
    audio.close();
    decoders.release();
    await settle();
    assert.equal(decoders.created[0]?.closed, true);
    assert.deepEqual(decoders.created[0]?.decoded, []);
  });
});
