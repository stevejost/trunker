// The scanner's audio without Web Audio (#252): one Opus decoder per call,
// every clear call's PCM kept for Replay, and the playing call (or a
// replay clip) mixed into one continuous 8 kHz stream. The app pulls it
// with `render` from its AudioWorklet or ScriptProcessor (through
// `Resampler` when the AudioContext will not run at 8 kHz) and owns the
// volume. Ported from AudioPlayer in crates/p25/web/audio.js, with Opus
// decoding in place of v1's raw PCM.

import { CallDecoder } from "./call-decoder.ts";
import { createOpusDecoder } from "./opus.ts";
import type { OpusCallDecoder, OpusDecoderOptions } from "./opus-types.ts";
import { Mixer8k, Stream } from "./playout.ts";
import type { SampleSource } from "./playout.ts";
import type { AudioStore } from "../scanner/audio-store.ts";

/** The call an audio packet belongs to: an active, clear call (see `Scanner.audioCall`). */
export type AudioCall = { id: number; key: string; talkgroup: number };

/** What the audio needs besides the store. */
export type ScannerAudioOptions = {
  /** Creates one call's decoder; `createOpusDecoder` by default. */
  createDecoder?: (options: OpusDecoderOptions) => Promise<OpusCallDecoder>;
  /** Runs page work outside the audio callback; `setTimeout(callback, 0)` by default. */
  defer?: (callback: () => void) => void;
  /** A packet that would not decode, or a decoder that failed or would not start. */
  onError?: (error: Error) => void;
};

/** Where one call's samples go: the store, and its stream while it plays. */
type CallSink = { call: AudioCall; stream: Stream | null };

/** One call's decoder and its sink. */
type CallAudio = { sink: CallSink; decoder: CallDecoder };

/** Decodes every clear call, and plays one live call at a time or one replay clip instead of it. */
export class ScannerAudio implements SampleSource {
  readonly mixer = new Mixer8k();
  readonly store: AudioStore;
  /** Whether the app's output is running; nothing is queued for playing until it is. */
  running = false;
  /** The replay clip playing, or null. */
  clip: Stream | null = null;
  /** Called (deferred) when a clip has played out or was stopped. */
  onClipEnd: (() => void) | null = null;
  readonly #createDecoder: (options: OpusDecoderOptions) => Promise<OpusCallDecoder>;
  readonly #defer: (callback: () => void) => void;
  readonly #onError: (error: Error) => void;
  readonly #calls = new Map<number, CallAudio>();
  /** Streams of ended calls whose decoder is still flushing; they finish when it is done. */
  readonly #draining = new Set<Stream>();
  #live: Stream | null = null;
  #clipEnding = false;

  constructor(store: AudioStore, options: ScannerAudioOptions = {}) {
    this.store = store;
    this.#createDecoder = options.createDecoder ?? ((decoderOptions) => createOpusDecoder(decoderOptions));
    this.#defer = options.defer ?? ((callback) => setTimeout(callback, 0));
    this.#onError = options.onError ?? (() => {});
  }

  /** Call id of the live call being played, or null. */
  get liveCallId(): number | null {
    return this.#live === null ? null : streamCallId(this.#live);
  }

  /** Decode one audio packet of `call`, in packet order. */
  packet(call: AudioCall, data: Uint8Array): void {
    let entry = this.#calls.get(call.id);
    if (entry === undefined) {
      entry = this.#newCall(call);
      this.#calls.set(call.id, entry);
    }
    entry.decoder.decode(data);
  }

  #newCall(call: AudioCall): CallAudio {
    const sink: CallSink = { call, stream: this.#live?.id === call.id ? this.#live : null };
    const onPcm = (samples: Float32Array): void => this.#pcm(sink, samples);
    const decoder = new CallDecoder(this.#createDecoder({ onPcm, onError: this.#onError }), this.#onError);
    return { sink, decoder };
  }

  #pcm(sink: CallSink, samples: Float32Array): void {
    this.store.add(sink.call.key, sink.call.talkgroup, samples);
    if (this.running) sink.stream?.push(samples);
  }

  /**
   * Call `callId` ended: its decoder flushes and closes, and a stream it
   * feeds finishes after. Call it before `finishLive`, so a flushing
   * decoder's last samples still play.
   */
  endCall(callId: number): Promise<void> {
    const entry = this.#calls.get(callId);
    if (entry === undefined) return Promise.resolve();
    this.#calls.delete(callId);
    const stream = entry.sink.stream;
    if (stream !== null) this.#draining.add(stream);
    return entry.decoder.end().then(() => {
      if (stream === null) return;
      stream.finish();
      this.#draining.delete(stream);
    });
  }

  /** End every call's decoder (the connection dropped); what is queued plays out. */
  endAll(): Promise<void> {
    return Promise.all([...this.#calls.keys()].map((callId) => this.endCall(callId))).then(() => {});
  }

  /** Close every decoder at once and stop all sound (the session stopped). */
  close(): void {
    for (const entry of this.#calls.values()) entry.decoder.close();
    this.#calls.clear();
    this.#draining.clear();
    this.#live = null;
    this.clip = null;
    this.mixer.cut();
  }

  /** Begin a live call; it plays after any call that is still playing out. */
  startLive(callId: number): void {
    if (!this.running) return; // nothing plays before the output starts; the owner re-syncs then
    if (this.#live !== null) this.stopLive();
    const stream = new Stream(callId);
    this.#live = stream;
    this.mixer.add(stream);
    const entry = this.#calls.get(callId);
    if (entry !== undefined) entry.sink.stream = stream;
  }

  /** Cut the live call off now (preemption, Continue, Listen elsewhere). */
  stopLive(): void {
    const live = this.#live;
    if (live === null) return;
    this.mixer.remove(live.id);
    this.#detach(live);
  }

  /** The live call ended: play out what is queued (once its decoder has flushed); the next call follows it. */
  finishLive(): void {
    const live = this.#live;
    if (live === null) return;
    this.#live = null;
    if (!this.#draining.has(live)) live.finish();
  }

  /** Stop feeding `stream`: it is no longer the live call's. */
  #detach(stream: Stream): void {
    if (this.#live === stream) this.#live = null;
    const entry = this.#calls.get(streamCallId(stream));
    if (entry?.sink.stream === stream) entry.sink.stream = null;
  }

  /** Play stored blocks as one clip; live audio stops until it ends. False when nothing can play. */
  playClip(blocks: readonly Float32Array[]): boolean {
    if (!this.running || blocks.length === 0) return false;
    if (this.#live !== null) this.#detach(this.#live);
    this.mixer.cut();
    const clip = new Stream("clip", 0);
    for (const block of blocks) clip.push(block);
    clip.finish();
    this.clip = clip;
    this.#clipEnding = false;
    this.mixer.add(clip);
    return true;
  }

  /** Stop a replay clip early; live audio may resume. */
  stopClip(): void {
    if (this.clip === null) return;
    this.mixer.remove("clip");
    this.#clipEnded();
  }

  #clipEnded(): void {
    if (this.clip === null) return;
    this.clip = null;
    this.#clipEnding = false;
    this.onClipEnd?.();
  }

  /** Fill `out` with the next 8 kHz samples: what the app's audio callback calls. */
  render(out: Float32Array): void {
    this.mixer.render(out);
    const clip = this.clip;
    if (clip?.done && !this.#clipEnding) {
      this.#clipEnding = true;
      // Page work stays out of the audio callback.
      this.#defer(() => {
        if (this.clip === clip) this.#clipEnded();
      });
    }
  }
}

/** The call id of a live stream (only a replay clip has another id). */
function streamCallId(stream: Stream): number {
  return typeof stream.id === "number" ? stream.id : -1;
}
