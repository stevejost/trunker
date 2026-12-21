// PCM playback with Web Audio as one continuous stream.
//
// Blocks are not played as separate AudioBuffers: the browser resamples each
// buffer on its own, so every 20 ms block edge gets a small discontinuity, an
// audible 50 Hz click. Instead a single ScriptProcessorNode pulls samples from
// a queue. The context runs at 8 kHz when the browser allows it (no
// resampling here; the browser resamples the one stream continuously), else a
// stateful resampler converts. AudioWorklet would be the modern choice, but it
// needs a secure context and this page is served over plain http on the LAN.
//
// Android freezes a background tab that is not playing media, and Web Audio
// alone does not count: only an <audio> element does. Given one, the player
// sends its output into the element through a MediaStream instead of straight
// to the speakers, so the phone treats the page as a media player and keeps it
// running with the screen off (#247).

import { SAMPLE_RATE } from './scanner.js';

/** Samples kept queued as a jitter buffer before a call starts playing (120 ms). */
export const PREBUFFER_SAMPLES = (SAMPLE_RATE * 120) / 1000;
/** Most a live stream may queue (prebuffer + 500 ms); beyond it the oldest audio is dropped. */
export const MAX_QUEUED_SAMPLES = PREBUFFER_SAMPLES + SAMPLE_RATE / 2;
/** Fade length at every start, stop and underrun (2 ms), so nothing clicks. */
export const FADE_SAMPLES = (SAMPLE_RATE * 2) / 1000;
/** ScriptProcessor block at 8 kHz (64 ms) and at a device rate (~43-46 ms). */
const PROCESSOR_SAMPLES_8K = 512;
const PROCESSOR_SAMPLES_DEVICE = 2048;
/** Lowpass corner after the fallback resampler: P25 voice stops below 4 kHz. */
const ANTI_IMAGE_HZ = 3600;
/** Volume ramp time constant, in seconds. */
const GAIN_RAMP_S = 0.02;

/** Int16 samples as floats in [-1, 1). */
export function toFloat(samples) {
  const out = new Float32Array(samples.length);
  for (let i = 0; i < samples.length; i += 1) out[i] = samples[i] / 32768;
  return out;
}

/**
 * One stream of samples at 8 kHz: a FIFO with a jitter buffer and fades.
 * `id` tags what the stream carries (a call id, or 'clip').
 */
export class Stream {
  constructor(id, prebuffer = PREBUFFER_SAMPLES) {
    this.id = id;
    this.prebuffer = prebuffer;
    this.chunks = [];
    this.offset = 0;
    this.queued = 0;
    this.playing = false;
    this.finished = false;
    this.fadeIn = 0;
  }

  push(samples) {
    if (this.finished || samples.length === 0) return;
    this.chunks.push(samples);
    this.queued += samples.length;
    // Input faster than real time (a burst, unpaced file input) must not
    // grow the latency without bound: drop the oldest whole chunks.
    while (this.queued > MAX_QUEUED_SAMPLES && this.chunks.length > 1) {
      this.queued -= this.chunks[0].length - this.offset;
      this.chunks.shift();
      this.offset = 0;
    }
  }

  /** No more samples will come: play out what is queued without waiting. */
  finish() {
    this.finished = true;
  }

  /** True once everything has been played and no more will come. */
  get done() {
    return this.finished && this.queued === 0;
  }

  /**
   * Fill `out` from `at`; returns how many samples were written. Stops short
   * when the queue runs dry (an underrun) or while it is still prebuffering.
   */
  read(out, at) {
    if (!this.playing) {
      // Start only when the jitter buffer is still full after this render
      // takes its share, so the full prebuffer covers network delay.
      if (this.queued < this.prebuffer + (out.length - at) && !this.finished) return 0;
      this.playing = this.queued > 0;
      this.fadeIn = FADE_SAMPLES;
    }
    let written = 0;
    while (at + written < out.length && this.queued > 0) {
      const chunk = this.chunks[0];
      const n = Math.min(chunk.length - this.offset, out.length - at - written);
      for (let i = 0; i < n; i += 1) {
        let value = chunk[this.offset + i];
        if (this.fadeIn > 0) {
          value *= 1 - this.fadeIn / FADE_SAMPLES;
          this.fadeIn -= 1;
        }
        out[at + written + i] = value;
      }
      written += n;
      this.offset += n;
      this.queued -= n;
      if (this.offset === chunk.length) {
        this.chunks.shift();
        this.offset = 0;
      }
    }
    if (this.queued === 0 && !this.finished) this.playing = false; // underrun: buffer again
    return written;
  }
}

/**
 * The single output at 8 kHz: plays a queue of streams back to back (a call
 * that ended plays out, then the next one), and fades to zero across any gap
 * or cut so the waveform never jumps.
 */
export class Mixer8k {
  constructor() {
    this.streams = [];
    this.last = 0;
    this.fadeOut = 0;
  }

  /** Append a stream; it plays after the ones before it finish. */
  add(stream) {
    this.streams.push(stream);
  }

  /** Drop every stream now (with a short fade from the last sample). */
  cut() {
    this.streams = [];
    this.startFadeOut();
  }

  /** Drop one stream by id (with a fade if it was the one sounding). */
  remove(id) {
    const sounding = this.streams[0]?.id === id;
    this.streams = this.streams.filter((s) => s.id !== id);
    if (sounding) this.startFadeOut();
  }

  startFadeOut() {
    // A fade already under way continues from where it has got to.
    if (this.fadeOut > 0) this.last *= this.fadeOut / FADE_SAMPLES;
    this.fadeOut = this.last === 0 ? 0 : FADE_SAMPLES;
  }

  /**
   * Fill `out` completely: first any fade left from a cut, then stream
   * samples, then (if the streams run out) a fade to zero and silence.
   */
  render(out) {
    let at = this.fade(out, 0);
    while (at < out.length && this.streams.length > 0) {
      const head = this.streams[0];
      const n = head.read(out, at);
      if (n > 0) {
        at += n;
        this.last = out[at - 1];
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
  fade(out, at) {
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
 * position across calls so block edges do not show. Only used when the
 * browser refuses an 8 kHz AudioContext.
 */
export class Resampler {
  constructor(mixer, outputRate) {
    this.mixer = mixer;
    this.step = SAMPLE_RATE / outputRate;
    this.pos = 1;
    this.prev = 0;
    this.next = 0;
    this.source = new Float32Array(256);
    this.sourceAt = this.source.length;
  }

  nextSample() {
    if (this.sourceAt === this.source.length) {
      this.mixer.render(this.source);
      this.sourceAt = 0;
    }
    const value = this.source[this.sourceAt];
    this.sourceAt += 1;
    return value;
  }

  render(out) {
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

/** Plays one live call at a time, or one replay clip instead of it. */
export class AudioPlayer {
  /** `mediaElement`: an <audio> element to play through, or null for the speakers. */
  constructor(mediaElement = null) {
    this.mediaElement = mediaElement;
    this.ctx = null;
    this.master = null;
    this.node = null;
    this.mixer = new Mixer8k();
    this.volume = 0.8;
    this.muted = false;
    this.live = null;
    this.clip = null;
    this.onClipEnd = null;
    this.onStateChange = null;
  }

  /** True once the AudioContext runs (it needs a user gesture first). */
  get running() {
    return this.ctx !== null && this.ctx.state === 'running';
  }

  /** Call id of the live call being played, or null. */
  get liveCallId() {
    return this.live ? this.live.id : null;
  }

  /** Create or resume the AudioContext; call from a click handler. */
  async start() {
    if (!this.ctx) this.ctx = this.createContext();
    await this.ctx.resume();
    await this.playElement();
    return this.running;
  }

  /**
   * Start the media element (it needs the same click). If the browser refuses,
   * play to the speakers directly rather than stay silent.
   */
  async playElement() {
    if (!this.mediaElement) return;
    try {
      await this.mediaElement.play();
    } catch {
      this.mediaElement = null;
      this.master.disconnect();
      this.master.connect(this.ctx.destination);
    }
  }

  createContext() {
    const Context = globalThis.AudioContext || globalThis.webkitAudioContext;
    if (!Context) throw new Error('Web Audio is not available in this browser');
    let ctx;
    try {
      ctx = new Context({ sampleRate: SAMPLE_RATE });
    } catch {
      ctx = new Context(); // this browser refuses 8 kHz: resample here
    }
    try {
      this.connectGraph(ctx);
    } catch (error) {
      ctx.close();
      throw error;
    }
    ctx.addEventListener('statechange', () => this.onStateChange?.());
    this.ctx = ctx;
    this.applyGain();
    return ctx;
  }

  /** processor -> [anti-image lowpass, when resampling] -> master gain -> speakers. */
  connectGraph(ctx) {
    const native = ctx.sampleRate === SAMPLE_RATE;
    const size = native ? PROCESSOR_SAMPLES_8K : PROCESSOR_SAMPLES_DEVICE;
    const source = native ? this.mixer : new Resampler(this.mixer, ctx.sampleRate);
    // Kept on `this`: a ScriptProcessorNode that is garbage collected goes silent.
    this.node = ctx.createScriptProcessor(size, 1, 1);
    this.node.onaudioprocess = (event) => {
      source.render(event.outputBuffer.getChannelData(0));
      if (this.clip?.done && !this.clip.ending) {
        this.clip.ending = true;
        setTimeout(() => this.clipEnded(), 0); // page work stays out of the audio callback
      }
    };
    this.master = ctx.createGain();
    let tail = this.node;
    if (!native) {
      // Linear interpolation leaves images above 4 kHz; two lowpasses remove them.
      for (let i = 0; i < 2; i += 1) {
        const lowpass = ctx.createBiquadFilter();
        lowpass.type = 'lowpass';
        lowpass.frequency.value = ANTI_IMAGE_HZ;
        tail.connect(lowpass);
        tail = lowpass;
      }
    }
    tail.connect(this.master);
    if (this.mediaElement) {
      const output = ctx.createMediaStreamDestination();
      this.master.connect(output);
      this.mediaElement.srcObject = output.stream;
    } else {
      this.master.connect(ctx.destination);
    }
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

  /** Begin a live call; it plays after any call that is still playing out. */
  startLive(callId) {
    if (!this.ctx) return; // nothing plays before Start audio; the page re-syncs then
    if (this.live) this.mixer.remove(this.live.id);
    this.live = new Stream(callId);
    this.mixer.add(this.live);
  }

  /** Cut the live call off now (preemption, Continue, Listen elsewhere). */
  stopLive() {
    if (!this.live) return;
    this.mixer.remove(this.live.id);
    this.live = null;
  }

  /** The live call ended: play out what is queued; the next call follows it. */
  finishLive() {
    if (!this.live) return;
    this.live.finish();
    this.live = null;
  }

  /** One 20 ms block of Int16 samples for a call. Ignored unless it is the live call. */
  pushLive(callId, samples) {
    if (!this.live || this.live.id !== callId || !this.running) return;
    this.live.push(toFloat(samples));
  }

  /** Play stored blocks as one clip; live audio stops until it ends. */
  playClip(blocks) {
    if (!this.running || blocks.length === 0) return false;
    this.live = null;
    this.mixer.cut();
    const clip = new Stream('clip', 0);
    for (const block of blocks) clip.push(toFloat(block));
    clip.finish();
    this.clip = clip;
    this.mixer.add(clip);
    return true;
  }

  /** Stop a replay clip early; live audio may resume. */
  stopClip() {
    if (!this.clip) return;
    this.mixer.remove('clip');
    this.clipEnded();
  }

  clipEnded() {
    if (!this.clip) return;
    this.clip = null;
    this.onClipEnd?.();
  }
}
