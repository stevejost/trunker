// The background audio test: the web app's own scanner store, with the
// phone's decoder, sound and media service under it.

import { AppState } from "react-native";

import { MemoryStorage } from "@trunker/client-core";
import type { SampleSource } from "@trunker/client-core";
import { PeakHold } from "@trunker/scanner-web/audio/pull.ts";
import { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import type { Output } from "@trunker/scanner-web/scanner/store.ts";
import { nowPlaying } from "@trunker/scanner-web/scanner/view.ts";

import { native } from "../modules/trunker-audio";
import { createNativeOpusDecoder } from "./opus.ts";

/** How often the app reports itself for the log, in ms. */
const BEAT_MS = 5_000;

/** What the screen shows of how the test goes. */
export const stats = { packetsFailed: 0, underruns: 0, worstLateMs: 0, reconnects: 0 };

/** The sound card, pulling from `source`. */
class NativeOutput implements Output {
  readonly offText = "Audio is off.";
  readonly peaks = new PeakHold();
  /** Whether the media service runs; the sound does not without it. */
  playing = false;
  /** Samples pulled since the last beat. */
  pulled = 0;
  #volume = 1;
  #muted = false;
  #interrupted = false;

  constructor(source: SampleSource) {
    native.addListener("pull", ({ samples }) => {
      const out = new Float32Array(samples);
      source.render(out);
      this.pulled += samples;
      this.peaks.add(out);
      native.push(out);
    });
  }

  get running(): boolean {
    return this.playing;
  }

  async start(): Promise<void> {
    if (this.playing) return;
    const now = shown();
    await native.startPlayback(now.title, now.text, now.muted);
    native.startSound();
    this.playing = true;
  }

  stopped(): void {
    this.playing = false;
    native.stopSound();
  }

  setGain(volume: number, muted: boolean): void {
    this.#volume = volume;
    this.#muted = muted;
    this.#apply();
  }

  setInterrupted(on: boolean): void {
    this.#interrupted = on;
    this.#apply();
  }

  #apply(): void {
    native.setVolume(this.#muted || this.#interrupted ? 0 : this.#volume);
  }
}

const url = process.env["EXPO_PUBLIC_WIRE_URL"];
if (!url) throw new Error("Build with EXPO_PUBLIC_WIRE_URL set to a server's /wire address");

let output!: NativeOutput;
export const store = new ScannerStore({
  url,
  storage: new MemoryStorage(),
  output: (made) => (output = new NativeOutput(made.session.audio)),
  session: {
    audio: {
      createDecoder: (options) => createNativeOpusDecoder(native, options),
      onError: () => (stats.packetsFailed += 1),
    },
  },
});

/** What the lock screen says: never a unit ID, as anyone can read it. */
function shown(): { title: string; text: string; muted: boolean } {
  const { scanner, systemName } = store.session;
  const { muted } = scanner.settings;
  if (store.status.state !== "open") return { title: "Reconnecting", text: systemName ?? "", muted };
  const { state, title, dept } = nowPlaying(scanner, store.now(), store.clipLabel);
  return { title, text: state === "idle" ? (systemName ?? "") : dept, muted };
}

export function stop(): void {
  native.stopPlayback("stop button");
  output.stopped();
  store.outputChanged();
}

let lastShown = "";
let lastState = "";
store.subscribe(() => {
  const { state } = store.status;
  if (state === "waiting" && lastState !== "waiting") stats.reconnects += 1;
  lastState = state;
  if (!output.playing) return void (lastShown = "");
  const now = shown();
  const text = JSON.stringify(now);
  if (text === lastShown) return;
  lastShown = text;
  native.updatePlayback(now.title, now.text, now.muted);
});

native.addListener("control", ({ play }) => {
  if (store.session.scanner.settings.muted === play) store.toggleMuted();
});
native.addListener("interrupted", ({ on }) => output.setInterrupted(on));
native.addListener("network", () => store.reconnect());
native.addListener("stopped", () => {
  output.stopped();
  store.outputChanged();
});
AppState.addEventListener("change", (state) => {
  if (state === "active") store.retryNow();
});

let due = performance.now() + BEAT_MS;
setInterval(() => {
  const now = performance.now();
  const late = Math.max(0, Math.round(now - due));
  due = now + BEAT_MS;
  if (output.playing) stats.worstLateMs = Math.max(stats.worstLateMs, late);
  stats.underruns += native.beat(late, AppState.currentState ?? "unknown", store.status.state, stats.reconnects, output.pulled);
  output.pulled = 0;
}, BEAT_MS);

store.start();
