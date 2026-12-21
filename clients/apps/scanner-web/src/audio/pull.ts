// What the audio output needs that does not touch Web Audio: the
// AudioWorklet processor's source, its buffer sizes, and the level the
// meter shows. The worklet runs on the audio thread, which cannot reach
// ScannerAudio, so it keeps a short queue and asks the page for more as it
// drains; the page answers each request with `ScannerAudio.render` (through
// a Resampler off 8 kHz). One continuous stream either way, as the
// ScriptProcessor path pulls the same `render`.

/** Name the processor registers under. */
export const PULL_PROCESSOR = "trunker-pull";

/** Samples per request, in seconds of output: small enough to keep latency down. */
export const PULL_CHUNK_SECONDS = 0.025;

/** Output the worklet keeps queued or asked for, in seconds: covers the page's jitter. */
export const PULL_TARGET_SECONDS = 0.1;

/** A Web Audio render quantum, in frames. */
const RENDER_QUANTUM = 128;

/** Chunk and target, in frames at `sampleRate`, rounded up to whole render quanta. */
export function pullSizes(sampleRate: number): { chunk: number; target: number } {
  const quanta = (seconds: number): number => Math.max(1, Math.ceil((sampleRate * seconds) / RENDER_QUANTUM)) * RENDER_QUANTUM;
  return { chunk: quanta(PULL_CHUNK_SECONDS), target: quanta(PULL_TARGET_SECONDS) };
}

/**
 * The processor, as module source for `audioWorklet.addModule` (a Blob
 * URL, so the build needs no worklet bundling). It posts a frame count when
 * it wants more, and plays the Float32Arrays posted back in order; if the
 * page falls behind, it plays silence rather than stall.
 */
export const PULL_PROCESSOR_SOURCE = `
class PullProcessor extends AudioWorkletProcessor {
  constructor(options) {
    super();
    this.chunk = options.processorOptions.chunk;
    this.target = options.processorOptions.target;
    this.queue = [];
    this.offset = 0;
    this.queued = 0;
    this.requested = 0;
    this.port.onmessage = (event) => {
      const samples = event.data;
      this.requested = Math.max(0, this.requested - samples.length);
      this.queue.push(samples);
      this.queued += samples.length;
    };
    this.ask();
  }
  ask() {
    while (this.queued + this.requested < this.target) {
      this.port.postMessage(this.chunk);
      this.requested += this.chunk;
    }
  }
  process(inputs, outputs) {
    const out = outputs[0][0];
    let at = 0;
    while (at < out.length && this.queue.length > 0) {
      const head = this.queue[0];
      const n = Math.min(head.length - this.offset, out.length - at);
      out.set(head.subarray(this.offset, this.offset + n), at);
      at += n;
      this.offset += n;
      this.queued -= n;
      if (this.offset === head.length) {
        this.queue.shift();
        this.offset = 0;
      }
    }
    out.fill(0, at);
    this.ask();
    return true;
  }
}
registerProcessor(${JSON.stringify(PULL_PROCESSOR)}, PullProcessor);
`;

/** The loudest absolute sample in `samples`, 0 to 1. */
export function peakOf(samples: Float32Array): number {
  let peak = 0;
  for (const value of samples) peak = Math.max(peak, Math.abs(value));
  return Math.min(1, peak);
}

/** Keeps the peak of what was rendered since the meter last looked. */
export class PeakHold {
  #peak = 0;

  /** Note a rendered block. */
  add(samples: Float32Array): void {
    this.#peak = Math.max(this.#peak, peakOf(samples));
  }

  /** The peak since the last call, then start again from silence. */
  take(): number {
    const peak = this.#peak;
    this.#peak = 0;
    return peak;
  }
}

/** Bars in the Now playing meter, as on the board. */
export const METER_BARS = 24;

/** Tallest and shortest meter bar, in pixels (the board's 40 px meter, 4 px at rest). */
export const METER_MAX_PX = 40;
export const METER_MIN_PX = 4;

/** A bar's height for a peak level: square-root scaled, so quiet speech still shows. */
export function barHeight(peak: number): number {
  return Math.round(METER_MIN_PX + (METER_MAX_PX - METER_MIN_PX) * Math.sqrt(Math.min(1, Math.max(0, peak))));
}
