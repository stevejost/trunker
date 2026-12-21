// Playout as one continuous 8 kHz stream, ported from the vanilla page's
// crates/p25/web/audio.js (#252).
//
// Blocks are never played as separate AudioBuffers: the browser resamples
// each buffer on its own, so every 20 ms block edge gets a small
// discontinuity, an audible 50 Hz click. Instead one output node (an
// AudioWorklet in a secure context, a ScriptProcessor on plain http; that
// wiring is the app's) pulls samples from a queue with `render`. Where the
// AudioContext runs at 8 kHz the browser resamples the one stream
// continuously; elsewhere `Resampler` converts, keeping its phase.

import { AUDIO_SAMPLE_RATE_HZ } from "@trunker/protocol";

/** Milliseconds in one second. */
const MS_PER_SECOND = 1_000;

/** Samples kept queued as a jitter buffer before a call starts playing (120 ms). */
export const PREBUFFER_SAMPLES = (AUDIO_SAMPLE_RATE_HZ * 120) / MS_PER_SECOND;

/** Most a live stream may queue (prebuffer + 500 ms); beyond it the oldest audio is dropped. */
export const MAX_QUEUED_SAMPLES = PREBUFFER_SAMPLES + AUDIO_SAMPLE_RATE_HZ / 2;

/** Fade length at every start, stop and underrun (2 ms), so nothing clicks. */
export const FADE_SAMPLES = (AUDIO_SAMPLE_RATE_HZ * 2) / MS_PER_SECOND;

/** Samples the resampler pulls from its source at a time. */
const RESAMPLER_SOURCE_SAMPLES = 256;

/** What a stream carries: a call id, or `"clip"` for a replay. */
export type StreamId = number | "clip";

/** Anything that fills a buffer of 8 kHz samples on demand. */
export interface SampleSource {
  render(out: Float32Array): void;
}

/** One stream of samples at 8 kHz: a FIFO with a jitter buffer and a fade-in. */
export class Stream {
  readonly id: StreamId;
  readonly prebuffer: number;
  chunks: Float32Array[] = [];
  offset = 0;
  queued = 0;
  playing = false;
  finished = false;
  fadeIn = 0;

  constructor(id: StreamId, prebuffer: number = PREBUFFER_SAMPLES) {
    this.id = id;
    this.prebuffer = prebuffer;
  }

  push(samples: Float32Array): void {
    if (this.finished || samples.length === 0) return;
    this.chunks.push(samples);
    this.queued += samples.length;
    // Input faster than real time (a burst, unpaced file input) must not
    // grow the latency without bound: drop the oldest whole chunks.
    while (this.queued > MAX_QUEUED_SAMPLES && this.chunks.length > 1) {
      this.queued -= (this.chunks[0]?.length ?? 0) - this.offset;
      this.chunks.shift();
      this.offset = 0;
    }
  }

  /** No more samples will come: play out what is queued without waiting. */
  finish(): void {
    this.finished = true;
  }

  /** True once everything has been played and no more will come. */
  get done(): boolean {
    return this.finished && this.queued === 0;
  }

  /**
   * Fill `out` from `at`; returns how many samples were written. Stops short
   * when the queue runs dry (an underrun) or while it is still prebuffering.
   */
  read(out: Float32Array, at: number): number {
    if (!this.playing) {
      // Start only when the jitter buffer is still full after this render
      // takes its share, so the full prebuffer covers network delay.
      if (this.queued < this.prebuffer + (out.length - at) && !this.finished) return 0;
      this.playing = this.queued > 0;
      this.fadeIn = FADE_SAMPLES;
    }
    let written = 0;
    while (at + written < out.length && this.queued > 0) {
      written += this.#copyChunk(out, at + written);
    }
    if (this.queued === 0 && !this.finished) this.playing = false; // underrun: buffer again
    return written;
  }

  /** Copy from the head chunk into `out` at `at`, fading in; returns the count. */
  #copyChunk(out: Float32Array, at: number): number {
    const chunk = this.chunks[0];
    if (chunk === undefined) return 0;
    const n = Math.min(chunk.length - this.offset, out.length - at);
    for (let i = 0; i < n; i += 1) {
      let value = chunk[this.offset + i] ?? 0;
      if (this.fadeIn > 0) {
        value *= 1 - this.fadeIn / FADE_SAMPLES;
        this.fadeIn -= 1;
      }
      out[at + i] = value;
    }
    this.offset += n;
    this.queued -= n;
    if (this.offset === chunk.length) {
      this.chunks.shift();
      this.offset = 0;
    }
    return n;
  }
}

/**
 * The single output at 8 kHz: plays a queue of streams back to back (a call
 * that ended plays out, then the next one), and fades to zero across any gap
 * or cut so the waveform never jumps.
 */
export class Mixer8k implements SampleSource {
  streams: Stream[] = [];
  last = 0;
  fadeOut = 0;

  /** Append a stream; it plays after the ones before it finish. */
  add(stream: Stream): void {
    this.streams.push(stream);
  }

  /** Drop every stream now (with a short fade from the last sample). */
  cut(): void {
    this.streams = [];
    this.startFadeOut();
  }

  /** Drop one stream by id (with a fade if it was the one sounding). */
  remove(id: StreamId): void {
    const sounding = this.streams[0]?.id === id;
    this.streams = this.streams.filter((stream) => stream.id !== id);
    if (sounding) this.startFadeOut();
  }

  startFadeOut(): void {
    // A fade already under way continues from where it has got to.
    if (this.fadeOut > 0) this.last *= this.fadeOut / FADE_SAMPLES;
    this.fadeOut = this.last === 0 ? 0 : FADE_SAMPLES;
  }

  /**
   * Fill `out` completely: first any fade left from a cut, then stream
   * samples, then (if the streams run out) a fade to zero and silence.
   */
  render(out: Float32Array): void {
    let at = this.fade(out, 0);
    while (at < out.length) {
      const head = this.streams[0];
      if (head === undefined) break;
      const n = head.read(out, at);
      if (n > 0) {
        at += n;
        this.last = out[at - 1] ?? 0;
      }
      if (head.done) {
        this.streams.shift();
        // Fade the ended call out before the next one fades in.
        if (n > 0) {
          this.startFadeOut();
          at = this.fade(out, at);
        }
        continue;
      }
      if (n === 0 || !head.playing) break;
    }
    if (at < out.length) {
      this.startFadeOut();
      at = this.fade(out, at);
      out.fill(0, at);
    }
  }

  /** Write the pending fade from the last sample toward zero; returns the new position. */
  fade(out: Float32Array, at: number): number {
    if (this.fadeOut === 0) return at;
    let position = at;
    while (this.fadeOut > 0 && position < out.length) {
      this.fadeOut -= 1;
      out[position] = this.last * (this.fadeOut / FADE_SAMPLES);
      position += 1;
    }
    if (this.fadeOut === 0) this.last = 0; // the fade reached zero
    return position;
  }
}

/**
 * Linear-interpolating resampler from 8 kHz to the device rate, keeping its
 * position across calls so block edges do not show. Only for an
 * AudioContext that refuses to run at 8 kHz; the app follows it with a
 * lowpass at about 3.6 kHz to remove the images above 4 kHz.
 */
export class Resampler implements SampleSource {
  readonly source: SampleSource;
  readonly step: number;
  pos = 1;
  prev = 0;
  next = 0;
  readonly buffer = new Float32Array(RESAMPLER_SOURCE_SAMPLES);
  bufferAt = RESAMPLER_SOURCE_SAMPLES;

  /** `outputRate` in hertz. */
  constructor(source: SampleSource, outputRate: number) {
    this.source = source;
    this.step = AUDIO_SAMPLE_RATE_HZ / outputRate;
  }

  nextSample(): number {
    if (this.bufferAt === this.buffer.length) {
      this.source.render(this.buffer);
      this.bufferAt = 0;
    }
    const value = this.buffer[this.bufferAt] ?? 0;
    this.bufferAt += 1;
    return value;
  }

  render(out: Float32Array): void {
    for (let i = 0; i < out.length; i += 1) {
      while (this.pos >= 1) {
        this.prev = this.next;
        this.next = this.nextSample();
        this.pos -= 1;
      }
      out[i] = this.prev + (this.next - this.prev) * this.pos;
      this.pos += this.step;
    }
  }
}
