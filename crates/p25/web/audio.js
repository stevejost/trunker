// PCM playback with Web Audio. Each 20 ms block of 8 kHz samples becomes an
// AudioBuffer (the browser resamples) scheduled back to back behind a small
// jitter buffer. Works on plain http: no WebCodecs, no secure-context APIs.

import { SAMPLE_RATE } from './scanner.js';

/** Blocks queued before a call starts playing (6 x 20 ms = 120 ms). */
const PREBUFFER_BLOCKS = 6;
/** Delay between scheduling and the first block playing, in seconds. */
const START_LEAD_S = 0.03;
/** If the next block would start sooner than this, the schedule is behind. */
const MIN_LEAD_S = 0.005;
/** Volume ramp time constant, in seconds (avoids clicks). */
const GAIN_RAMP_S = 0.02;

function toFloat(blocks) {
  const length = blocks.reduce((sum, b) => sum + b.length, 0);
  const out = new Float32Array(length);
  let at = 0;
  for (const block of blocks) {
    for (let i = 0; i < block.length; i += 1) out[at + i] = block[i] / 32768;
    at += block.length;
  }
  return out;
}

/** Plays one live call at a time, or one replay clip instead of it. */
export class AudioPlayer {
  constructor() {
    this.ctx = null;
    this.master = null;
    this.volume = 0.8;
    this.muted = false;
    this.live = null;
    this.clip = null;
    this.tailEnd = 0;
    this.onClipEnd = null;
    this.onStateChange = null;
  }

  /** True once the AudioContext runs (it needs a user gesture first). */
  get running() {
    return this.ctx !== null && this.ctx.state === 'running';
  }

  /** Call id of the live call being played, or null. */
  get liveCallId() {
    return this.live ? this.live.callId : null;
  }

  /** Create or resume the AudioContext; call from a click handler. */
  async start() {
    if (!this.ctx) {
      const Context = globalThis.AudioContext || globalThis.webkitAudioContext;
      if (!Context) throw new Error('Web Audio is not available in this browser');
      this.ctx = new Context();
      this.master = this.ctx.createGain();
      this.master.connect(this.ctx.destination);
      this.ctx.addEventListener('statechange', () => this.onStateChange?.());
      this.applyGain();
    }
    await this.ctx.resume();
    return this.running;
  }

  setVolume(volume) {
    this.volume = volume;
    this.applyGain();
  }

  setMuted(muted) {
    this.muted = muted;
    this.applyGain();
  }

  applyGain() {
    if (!this.master) return;
    const target = this.muted ? 0 : this.volume;
    this.master.gain.setTargetAtTime(target, this.ctx.currentTime, GAIN_RAMP_S);
  }

  buffer(blocks) {
    const samples = toFloat(blocks);
    const buffer = this.ctx.createBuffer(1, Math.max(1, samples.length), SAMPLE_RATE);
    buffer.copyToChannel(samples, 0);
    return buffer;
  }

  /** Begin a live session for a call; audio starts after the jitter buffer fills. */
  startLive(callId) {
    this.stopLive();
    if (!this.ctx) return;
    const gain = this.ctx.createGain();
    gain.connect(this.master);
    this.live = { callId, gain, queue: [], started: false, nextTime: 0, last: null };
  }

  /** Cut the live call off now (preemption, Continue, Listen elsewhere). */
  stopLive() {
    if (!this.live) return;
    this.live.gain.disconnect();
    this.live = null;
    this.tailEnd = 0;
  }

  /** The live call ended: play out what is queued, and let the next call follow it. */
  finishLive() {
    const live = this.live;
    if (!live) return;
    if (!live.started && live.queue.length > 0) this.flush(live);
    this.tailEnd = live.started ? live.nextTime : 0;
    this.live = null;
    // Release the call's gain node once its last block has played.
    if (live.last) live.last.onended = () => live.gain.disconnect();
    else live.gain.disconnect();
  }

  /** One 20 ms block of Int16 samples for a call. Ignored unless it is the live call. */
  pushLive(callId, samples) {
    const live = this.live;
    if (!live || live.callId !== callId || !this.running) return;
    if (live.started && live.nextTime < this.ctx.currentTime + MIN_LEAD_S) {
      live.started = false; // fell behind: buffer again, then resync
    }
    if (live.started) {
      this.schedule(live, samples);
      return;
    }
    live.queue.push(samples);
    if (live.queue.length >= PREBUFFER_BLOCKS) this.flush(live);
  }

  flush(live) {
    live.started = true;
    live.nextTime = Math.max(this.ctx.currentTime + START_LEAD_S, this.tailEnd);
    for (const samples of live.queue) this.schedule(live, samples);
    live.queue = [];
  }

  schedule(live, samples) {
    const source = this.ctx.createBufferSource();
    source.buffer = this.buffer([samples]);
    source.connect(live.gain);
    source.start(live.nextTime);
    live.nextTime += source.buffer.duration;
    live.last = source;
  }

  /** Play stored blocks as one clip; live audio pauses until it ends. */
  playClip(blocks) {
    if (!this.running || blocks.length === 0) return false;
    this.endClip();
    this.stopLive();
    const source = this.ctx.createBufferSource();
    source.buffer = this.buffer(blocks);
    source.connect(this.master);
    const clip = { source };
    source.onended = () => {
      if (this.clip !== clip) return;
      this.clip = null;
      this.onClipEnd?.();
    };
    this.clip = clip;
    source.start(this.ctx.currentTime + START_LEAD_S);
    return true;
  }

  /** Stop a replay clip early; live audio may resume. */
  stopClip() {
    if (this.endClip()) this.onClipEnd?.();
  }

  endClip() {
    const clip = this.clip;
    if (!clip) return false;
    this.clip = null;
    clip.source.onended = null;
    clip.source.stop();
    clip.source.disconnect();
    return true;
  }
}
