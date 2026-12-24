// The scanner's sound output: the native one, playing only while the media
// service runs. The service is what keeps the app alive with the screen
// locked, so without it there is no sound either.

import type { SampleSource } from "@trunker/client-core";
import { PeakHold } from "@trunker/scanner-web/audio/pull.ts";
import type { Output } from "@trunker/scanner-web/scanner/store.ts";

/** What the lock screen says. */
export type NowPlaying = { title: string; text: string; muted: boolean };

/** The part of the native module used here. */
export type NativeSound = {
  startPlayback(title: string, text: string, muted: boolean): Promise<void>;
  stopPlayback(why: string): void;
  startSound(): void;
  stopSound(): void;
  soundRunning(): boolean;
  setVolume(volume: number): void;
  push(samples: Float32Array): void;
};

export type PhoneOutputOptions = {
  native: NativeSound;
  source: SampleSource;
  /** What the lock screen says first. */
  nowPlaying: () => NowPlaying;
  /** `playing` changed. */
  onChange: () => void;
};

export class PhoneOutput implements Output {
  /** Shown beside Start audio: the app starts by itself, so it is off only before that or after a stop. */
  readonly offText = "Audio is off.";
  readonly peaks = new PeakHold();
  /** Whether the media service runs. */
  playing = false;
  readonly #options: PhoneOutputOptions;
  #starting: Promise<void> | null = null;
  /** As the native output starts. */
  #volume = 1;
  #muted = false;
  #interrupted = false;
  #pulled = 0;

  constructor(options: PhoneOutputOptions) {
    this.#options = options;
  }

  get running(): boolean {
    return this.playing;
  }

  /** Start the service, then the sound; rejects, silent, when either fails. */
  start(): Promise<void> {
    if (this.playing) return Promise.resolve();
    this.#starting ??= this.#start().finally(() => {
      this.#starting = null;
    });
    return this.#starting;
  }

  async #start(): Promise<void> {
    const { native, nowPlaying } = this.#options;
    const { title, text, muted } = nowPlaying();
    await native.startPlayback(title, text, muted);
    try {
      native.startSound();
    } catch (error) {
      native.stopPlayback("sound failed");
      throw error;
    }
    this.#setPlaying(true);
  }

  /** Stop the sound and the service; the log says `why`. */
  stop(why: string): void {
    this.#options.native.stopPlayback(why);
    this.stopped();
  }

  /** The service has ended: so does the sound. */
  stopped(): void {
    // First, as the native calls may fail: the user must be able to start it again.
    this.#setPlaying(false);
    this.#interrupted = false;
    this.#options.native.stopSound();
    this.#applyVolume();
  }

  /** Start the sound again if it stopped by itself while the service runs: with the screen locked nobody can press Start audio. */
  revive(): void {
    const { native } = this.#options;
    if (this.playing && !native.soundRunning()) native.startSound();
  }

  /** The sound card wants `samples` more. */
  pull(samples: number): void {
    const out = new Float32Array(samples);
    this.#options.source.render(out);
    this.#pulled += samples;
    this.peaks.add(out);
    this.#options.native.push(out);
  }

  /** Samples pulled since the last call: whether the sound card still asks. */
  takePulled(): number {
    const pulled = this.#pulled;
    this.#pulled = 0;
    return pulled;
  }

  setGain(volume: number, muted: boolean): void {
    if (volume === this.#volume && muted === this.#muted) return; // the store sets it after every change
    this.#volume = volume;
    this.#muted = muted;
    this.#applyVolume();
  }

  /** Another app has the sound for a while: silent, without touching the user's mute. */
  setInterrupted(on: boolean): void {
    this.#interrupted = on;
    this.#applyVolume();
  }

  #applyVolume(): void {
    this.#options.native.setVolume(this.#muted || this.#interrupted ? 0 : this.#volume);
  }

  #setPlaying(playing: boolean): void {
    if (playing === this.playing) return;
    this.playing = playing;
    this.#options.onChange();
  }
}
