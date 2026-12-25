// The web app's own scanner store, with the phone's decoder, sound, media
// service and disk under it.

import { AppState } from "react-native";

import type { TokenSource } from "@trunker/client-core";
import { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import { native } from "../modules/trunker-audio";
import { BEAT_MS, Heart } from "./diagnostics.ts";
import { AutoPlay, Lifecycle, nowPlayingText } from "./lifecycle.ts";
import { followUser } from "./monitoring.ts";
import { createNativeOpusDecoder } from "./opus.ts";
import { PhoneOutput } from "./output.ts";
import type { PhoneStorage } from "./storage.ts";

/**
 * A scanner for the wire at `url`, signed in with `tokens` if given; it
 * connects at `start`. Once per run of the app: the native module has one
 * sound output, and what is joined here is never taken apart.
 */
export function createScanner(url: string, storage: PhoneStorage, tokens?: TokenSource): ScannerStore {
  let output!: PhoneOutput;
  const store = new ScannerStore({
    url,
    storage,
    output: (made) =>
      (output = new PhoneOutput({
        native,
        source: made.session.audio,
        nowPlaying: () => nowPlayingText(made),
        onChange: () => made.outputChanged(),
      })),
    session: { audio: { createDecoder: (options) => createNativeOpusDecoder(native, options) } },
    ...(tokens === undefined ? {} : { tokens }),
  });
  join(store, output);
  followUser(store);
  return store;
}

/** Connect the scanner to what the phone tells it, and report how the app does. */
function join(store: ScannerStore, output: PhoneOutput): void {
  const lifecycle = new Lifecycle(store, output, native);
  const heart = new Heart(() => performance.now());
  const autoPlay = new AutoPlay(store, () => AppState.currentState === "active");
  store.subscribe(() => {
    heart.wire(store.status.state);
    lifecycle.changed();
    autoPlay.changed();
  });
  setInterval(() => {
    native.beat(heart.beat(), AppState.currentState ?? "unknown", store.status.state, heart.reconnects, output.takePulled());
    try {
      output.revive();
    } catch {
      // Tried again at the next beat.
    }
  }, BEAT_MS);
  native.addListener("pull", ({ samples }) => output.pull(samples));
  native.addListener("control", ({ play: on }) => lifecycle.control(on));
  native.addListener("interrupted", ({ on }) => output.setInterrupted(on));
  native.addListener("stopped", ({ why }) => {
    lifecycle.serviceStopped();
    autoPlay.serviceStopped(why);
  });
  native.addListener("network", () => lifecycle.networkChanged());
  AppState.addEventListener("change", (state) => {
    if (state === "inactive") return; // iOS: under a notification or the app switcher, still in sight
    lifecycle.setVisible(state === "active");
    autoPlay.changed();
  });
}
