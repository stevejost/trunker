// The scanner's sound card: one AudioContext playing ScannerAudio's single
// 8 kHz stream (#253). An AudioWorklet in a secure context, else a
// ScriptProcessorNode (plain http on the LAN, where AudioWorklet does not
// exist); both pull `render`. The context runs at 8 kHz when the browser
// allows it, else client-core's Resampler converts and two lowpasses at
// 3.6 kHz remove the images it leaves above 4 kHz, as the vanilla page's
// audio.js does. The context starts on a user gesture.

import { Resampler } from "@trunker/client-core";
import type { SampleSource } from "@trunker/client-core";
import { AUDIO_SAMPLE_RATE_HZ } from "@trunker/protocol";

import { PULL_PROCESSOR, PULL_PROCESSOR_SOURCE, PeakHold, pullSizes } from "./pull.ts";

/** ScriptProcessor block at 8 kHz (64 ms) and at a device rate (~43-46 ms), as audio.js. */
const PROCESSOR_SAMPLES_8K = 512;
const PROCESSOR_SAMPLES_DEVICE = 2048;

/** Lowpass corner after the fallback resampler: P25 voice stops below 4 kHz. */
const ANTI_IMAGE_HZ = 3600;

/** Lowpasses in series after the resampler. */
const ANTI_IMAGE_STAGES = 2;

/** Volume ramp time constant, in seconds. */
const GAIN_RAMP_S = 0.02;

/** How the output pulls its samples. */
export type OutputBackend = "worklet" | "script-processor";

/** Plays one SampleSource through Web Audio. */
export class AudioOutput {
  /** The peak level rendered since the meter last looked. */
  readonly peaks = new PeakHold();
  readonly #source: SampleSource;
  readonly #onState: () => void;
  #context: AudioContext | null = null;
  #master: GainNode | null = null;
  /** Kept referenced: a ScriptProcessorNode that is garbage collected goes silent. */
  #node: AudioNode | null = null;
  #backend: OutputBackend | null = null;
  #gain = 0;

  /** `onState` runs whenever the context starts, suspends or closes. */
  constructor(source: SampleSource, onState: () => void) {
    this.#source = source;
    this.#onState = onState;
  }

  /** True once the context runs (it needs a user gesture first). */
  get running(): boolean {
    return this.#context?.state === "running";
  }

  /** The context's state, for diagnostics; null before the first start. */
  get state(): string | null {
    return this.#context?.state ?? null;
  }

  /** How samples are pulled, once started. */
  get backend(): OutputBackend | null {
    return this.#backend;
  }

  /** The context's rate in hertz, once started. */
  get sampleRate(): number | null {
    return this.#context?.sampleRate ?? null;
  }

  /** Create or resume the context; call from a click handler. Throws when Web Audio is missing. */
  async start(): Promise<void> {
    if (this.#context === null) await this.#create();
    await this.#context?.resume();
    this.#onState();
  }

  /** Suspend the context: silence, and nothing is pulled, until the next `start`. */
  async stop(): Promise<void> {
    await this.#context?.suspend();
    this.#onState();
  }

  /** Output gain: `volume` (0 to 1), or silence when `muted`. Ramped, so it never clicks. */
  setGain(volume: number, muted: boolean): void {
    const gain = muted ? 0 : volume;
    if (gain === this.#gain) return;
    this.#gain = gain;
    this.#applyGain();
  }

  async #create(): Promise<void> {
    const Context = globalThis.AudioContext as typeof AudioContext | undefined;
    if (Context === undefined) throw new Error("Web Audio is not available in this browser");
    let context: AudioContext;
    try {
      context = new Context({ sampleRate: AUDIO_SAMPLE_RATE_HZ });
    } catch {
      context = new Context(); // this browser refuses 8 kHz: resample here
    }
    try {
      await this.#connect(context);
    } catch (error) {
      void context.close();
      throw error;
    }
    context.addEventListener("statechange", () => this.#onState());
    this.#context = context;
    this.#applyGain();
  }

  /** source -> [anti-image lowpasses, when resampling] -> master gain -> speakers. */
  async #connect(context: AudioContext): Promise<void> {
    const native = context.sampleRate === AUDIO_SAMPLE_RATE_HZ;
    const source: SampleSource = native ? this.#source : new Resampler(this.#source, context.sampleRate);
    const render = (out: Float32Array): void => {
      source.render(out);
      this.peaks.add(out);
    };
    const node = window.isSecureContext && "audioWorklet" in context ? await workletNode(context, render) : null;
    if (node !== null) {
      this.#node = node;
      this.#backend = "worklet";
    } else {
      const processor = context.createScriptProcessor(native ? PROCESSOR_SAMPLES_8K : PROCESSOR_SAMPLES_DEVICE, 1, 1);
      processor.onaudioprocess = (event) => render(event.outputBuffer.getChannelData(0));
      this.#node = processor;
      this.#backend = "script-processor";
    }
    this.#master = context.createGain();
    this.#master.gain.value = this.#gain;
    let tail: AudioNode = this.#node;
    if (!native) {
      for (let stage = 0; stage < ANTI_IMAGE_STAGES; stage += 1) {
        const lowpass = context.createBiquadFilter();
        lowpass.type = "lowpass";
        lowpass.frequency.value = ANTI_IMAGE_HZ;
        tail.connect(lowpass);
        tail = lowpass;
      }
    }
    tail.connect(this.#master);
    this.#master.connect(context.destination);
  }

  #applyGain(): void {
    if (this.#master === null || this.#context === null) return;
    this.#master.gain.setTargetAtTime(this.#gain, this.#context.currentTime, GAIN_RAMP_S);
  }
}

/** An AudioWorkletNode that asks the page for samples; null when the worklet will not load. */
async function workletNode(context: AudioContext, render: (out: Float32Array) => void): Promise<AudioWorkletNode | null> {
  const url = URL.createObjectURL(new Blob([PULL_PROCESSOR_SOURCE], { type: "text/javascript" }));
  try {
    await context.audioWorklet.addModule(url);
  } catch {
    return null; // fall back to the ScriptProcessor
  } finally {
    URL.revokeObjectURL(url);
  }
  const node = new AudioWorkletNode(context, PULL_PROCESSOR, {
    numberOfInputs: 0,
    numberOfOutputs: 1,
    outputChannelCount: [1],
    processorOptions: pullSizes(context.sampleRate),
  });
  node.port.onmessage = (event: MessageEvent<number>) => {
    const out = new Float32Array(event.data);
    render(out);
    node.port.postMessage(out, [out.buffer]);
  };
  return node;
}
