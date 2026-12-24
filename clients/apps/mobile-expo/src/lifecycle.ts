// When the scanner runs in the app, and what the lock screen says. It runs
// while someone can see it or hear it: hidden and silent, Android would
// freeze it soon anyway, and a phone in a pocket should not hold a
// connection for nothing.

import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import { nowPlaying } from "@trunker/scanner-web/scanner/view.ts";

import type { NowPlaying, PhoneOutput } from "./output.ts";

/** The part of the native module used here. */
type Phone = {
  updatePlayback(title: string, text: string, muted: boolean): void;
  /** Keep JavaScript's timers going for `ms`, though hidden: React Native stops them otherwise. Ends by itself. */
  holdTimers(ms: number): void;
};

/** Why the media service stopped when the user swiped the app away (PlaybackService.java). */
const SWIPED_AWAY = "swiped away";

/** Enough for `saveNow`, which gives up sooner, in ms. */
const SAVE_MS = 10_000;

/**
 * The notification's two lines. Never a unit ID, which NowView.meta holds:
 * a lock screen is for anyone to read.
 */
export function nowPlayingText(store: ScannerStore): NowPlaying {
  const { scanner, systemName } = store.session;
  const { muted } = scanner.settings;
  if (store.status.state !== "open") return { title: "Reconnecting", text: systemName ?? "", muted };
  const { state, title, dept } = nowPlaying(scanner, store.now(), store.clipLabel);
  return { title, text: state === "idle" ? (systemName ?? "") : dept, muted };
}

/**
 * Start the audio by itself, once `store` is connected and `seen`: Android
 * lets the media service start only then. Once each time the user opens the
 * app and once per sign-in, so that Stop on the lock screen stays stopped.
 */
export class AutoPlay {
  readonly #store: ScannerStore;
  readonly #seen: () => boolean;
  #started = false;

  constructor(store: ScannerStore, seen: () => boolean) {
    this.#store = store;
    this.#seen = seen;
  }

  /** Something in the store changed, or the app came into sight. */
  readonly changed = (): void => {
    const { state } = this.#store.status;
    if (state === "signed_out") this.#started = false;
    if (this.#started || state !== "open" || !this.#seen()) return;
    this.#started = true;
    void this.#store.startAudio();
  };

  /** The media service ended by itself. The app may outlive being swiped away: the user then opens it anew. */
  serviceStopped(why: string): void {
    if (why === SWIPED_AWAY) this.#started = false;
  }
}

export class Lifecycle {
  readonly #store: ScannerStore;
  readonly #output: PhoneOutput;
  readonly #native: Phone;
  #visible = true;
  #running = true;
  /** Saving the last edits before the scanner stops. */
  #leaving = false;
  /** The last NowPlaying sent, as JSON. */
  #shown = "";

  /** `store` has been started, by an app the user sees. */
  constructor(store: ScannerStore, output: PhoneOutput, native: Phone) {
    this.#store = store;
    this.#output = output;
    this.#native = native;
  }

  /** The app came to the front or left it. */
  setVisible(visible: boolean): void {
    this.#visible = visible;
    this.#follow();
    if (visible) this.#store.retryNow();
  }

  /** Run the scanner, or not, as it should now. */
  #follow(): void {
    const run = this.#visible || this.#output.playing;
    // Signed out, it waits for the user either way; a restart would only
    // hide the panel that says why.
    if (run === this.#running || this.#store.status.state === "signed_out") return;
    if (!run) return void this.#leave();
    this.#running = true;
    this.#store.start();
  }

  /**
   * Stop the scanner once the user's last edits are in their account, or
   * cannot be now (bounded by `saveNow`), unless it should run again by then.
   */
  async #leave(): Promise<void> {
    if (this.#leaving) return;
    this.#leaving = true;
    this.#native.holdTimers(SAVE_MS);
    await this.#store.session.saveNow();
    this.#leaving = false;
    if (this.#visible || this.#output.playing || this.#store.status.state === "signed_out") return;
    this.#running = false;
    this.#store.stop();
  }

  /** Something in the store changed, or the media service started or ended. */
  changed(): void {
    this.#follow();
    if (!this.#output.playing) {
      this.#shown = ""; // the next service has shown nothing yet
      return;
    }
    if (this.#store.status.state === "signed_out") {
      this.#output.stop("signed out"); // nothing will play until the user signs in
      return;
    }
    const now = nowPlayingText(this.#store);
    const shown = JSON.stringify(now);
    if (shown === this.#shown) return;
    this.#shown = shown;
    this.#native.updatePlayback(now.title, now.text, now.muted);
  }

  /** Play and Pause are the app's mute. */
  control(play: boolean): void {
    this.#setMuted(!play);
  }

  /** The service ended by itself: paused for long, or Stop. The next Start audio must be heard. */
  serviceStopped(): void {
    this.#setMuted(false);
    this.#output.stopped();
  }

  /** The phone moved to another network: the old connection is dead, though nothing says so for half a minute. */
  networkChanged(): void {
    const { state } = this.#store.status;
    if (state !== "stopped" && state !== "signed_out") this.#store.reconnect();
  }

  #setMuted(muted: boolean): void {
    if (this.#store.session.scanner.settings.muted !== muted) this.#store.toggleMuted();
  }
}
