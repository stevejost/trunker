// The scanner's sound output in the app: the web app's AudioOutput,
// playing only while the native media service runs. The service is what
// keeps the page alive with the screen locked (PlaybackService.java), so
// without it there is no sound either.

import type { SampleSource } from "@trunker/client-core";
import type { AudioOutput } from "@trunker/scanner-web/audio/output.ts";
import type { Output } from "@trunker/scanner-web/scanner/store.ts";

import type { NowPlaying, StopReason, TrunkerNative } from "./native.ts";

/** The part of AudioOutput used here. */
export type SoundOutput = Output & Pick<AudioOutput, "stop" | "state">;

export type BackgroundOutputOptions = {
  source: CountingSource;
  /** The sound card, pulling from `source`. */
  sound: SoundOutput;
  service: Pick<TrunkerNative, "startPlayback" | "stopPlayback">;
  /** What the notification says first. */
  nowPlaying: () => NowPlaying;
  /** `playing` changed. */
  onChange: () => void;
};

export class BackgroundOutput implements Output {
  /** Shown beside Start audio: the app starts by itself, so it is off only before that or after a stop. */
  readonly offText = "Audio is off.";
  /** Whether the media service runs. */
  playing = false;
  /** What the sound card pulls from. */
  readonly source: CountingSource;
  readonly #sound: SoundOutput;
  readonly #service: Pick<TrunkerNative, "startPlayback" | "stopPlayback">;
  readonly #nowPlaying: () => NowPlaying;
  readonly #onChange: () => void;
  #volume = 0;
  #muted = false;
  #interrupted = false;

  constructor(options: BackgroundOutputOptions) {
    this.source = options.source;
    this.#sound = options.sound;
    this.#service = options.service;
    this.#nowPlaying = options.nowPlaying;
    this.#onChange = options.onChange;
  }

  get running(): boolean {
    return this.playing && this.#sound.running;
  }

  get peaks() {
    return this.#sound.peaks;
  }

  /** The AudioContext's state, for diagnostics; "none" before the first start. */
  get state(): string {
    return this.#sound.state ?? "none";
  }

  /** Start the service, then the sound; rejects, silent, when either fails. */
  async start(): Promise<void> {
    await this.#service.startPlayback(this.#nowPlaying());
    this.#setPlaying(true);
    try {
      await this.#sound.start();
    } catch (error) {
      await this.stop("sound failed");
      throw error;
    }
  }

  /** Stop the sound and the service; the log says `why`. */
  async stop(why: StopReason): Promise<void> {
    await this.#service.stopPlayback({ why });
    await this.stopped();
  }

  /** The service has ended: so does the sound. */
  async stopped(): Promise<void> {
    this.#interrupted = false;
    this.#setPlaying(false);
    this.#applyGain();
    await this.#sound.stop();
  }

  /** Start the sound again if it stopped by itself while the service runs: with the screen locked nobody can press Start audio. */
  async revive(): Promise<void> {
    if (this.playing && !this.#interrupted && !this.#sound.running) await this.#sound.start();
  }

  setGain(volume: number, muted: boolean): void {
    this.#volume = volume;
    this.#muted = muted;
    this.#applyGain();
  }

  /** Another app has the sound for a while: silent, without touching the user's mute. */
  setInterrupted(on: boolean): void {
    this.#interrupted = on;
    this.#applyGain();
    if (!on) void this.revive().catch(() => {}); // iOS stops the sound itself; tried again at the next beat
  }

  #applyGain(): void {
    this.#sound.setGain(this.#volume, this.#muted || this.#interrupted);
  }

  #setPlaying(playing: boolean): void {
    if (playing === this.playing) return;
    this.playing = playing;
    this.#onChange();
  }
}

/** A sample source that counts what is pulled from it: whether the sound card still asks. */
export class CountingSource implements SampleSource {
  readonly #source: SampleSource;
  #count = 0;

  constructor(source: SampleSource) {
    this.#source = source;
  }

  render(out: Float32Array): void {
    this.#count += out.length;
    this.#source.render(out);
  }

  /** Samples pulled since the last call. */
  take(): number {
    const count = this.#count;
    this.#count = 0;
    return count;
  }
}
