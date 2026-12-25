// The scanner screen's store: one ScannerSession (client-core) and the
// audio output, behind React's useSyncExternalStore. The session's state
// is mutable, so the snapshot is a version number that changes on every
// change; components read the session when they render. No React and no
// DOM, so the tests drive it with a fake socket and a fake output.

import { ScannerSession } from "@trunker/client-core";
import type { ConnectionStatus, KeyValueStorage, ScannerCall, ScannerSessionOptions, TokenSource } from "@trunker/client-core";

import type { PeakHold } from "../audio/pull.ts";
import type { Picked } from "../library/view.ts";
import { Layout } from "./layout.ts";
import type { Section } from "./layout.ts";
import { CallSlots } from "./slots.ts";

/** What the store needs from the sound card (AudioOutput in the browser). */
export interface Output {
  readonly running: boolean;
  /** The level of what was rendered, for the meter. */
  readonly peaks: PeakHold;
  /** What to say while it is off; by default, that browsers need a click. */
  readonly offText?: string;
  start(): Promise<void>;
  /** Stop it, where the user can; a log may say `why`. */
  stop?(why: string): void;
  setGain(volume: number, muted: boolean): void;
}

/** What a store needs. */
export type ScannerStoreOptions = {
  url: string;
  storage: KeyValueStorage;
  /** The output, given the session's sample source and a callback for its state changes. */
  output: (store: ScannerStore) => Output;
  now?: () => number;
  /** Passed to the session: sockets, timers, decoders (for tests). */
  session?: Partial<Pick<ScannerSessionOptions, "createSocket" | "timers" | "random" | "audio">>;
  /** Signs in to a gateway that needs it (#204). */
  tokens?: TokenSource;
  /** The user signed out in another tab of this browser. */
  onSignedOutElsewhere?: () => void;
};

/** The scanner as the screen sees it. */
export class ScannerStore {
  readonly session: ScannerSession;
  readonly output: Output;
  /** Which panels are collapsed. */
  readonly layout: Layout;
  /** Each active call's place in Active now. */
  readonly slots = new CallSlots();
  /** The connection's latest status. */
  status: ConnectionStatus = { state: "stopped" };
  /** When a waiting connection retries, in epoch ms; null unless waiting. */
  retryAt: number | null = null;
  /** What a replay clip plays ("last 10 s of Sheriff Dispatch"), while one plays. */
  clipLabel: string | null = null;
  /** What the Library screen edits; null until the user picks. */
  picked: Picked | null = null;
  /** Why audio could not start, in words; null when it did or was not tried. */
  audioError: string | null = null;
  readonly #now: () => number;
  readonly #listeners = new Set<() => void>();
  #version = 0;

  constructor(options: ScannerStoreOptions) {
    this.#now = options.now ?? Date.now;
    this.layout = new Layout(options.storage);
    this.session = new ScannerSession({
      url: options.url,
      storage: options.storage,
      now: this.#now,
      onChange: () => this.#changed(),
      onStatus: (status) => this.#status(status),
      onRenumbered: (ids) => {
        // Keep editing the same thing, not what now has its old id.
        if (this.picked === null || this.picked.kind === "everything") return;
        this.picked = { ...this.picked, id: ids.get(this.picked.id) ?? this.picked.id };
      },
      ...(options.tokens === undefined ? {} : { tokens: options.tokens }),
      ...(options.onSignedOutElsewhere === undefined ? {} : { onSignedOutElsewhere: options.onSignedOutElsewhere }),
      ...options.session,
    });
    this.output = options.output(this);
    this.#syncGain();
  }

  /** The local clock, in epoch ms. */
  now(): number {
    return this.#now();
  }

  /** Whether the connection is open, so what the scanner holds is current. */
  get connected(): boolean {
    return this.status.state === "open";
  }

  /** React's subscribe: `listener` runs after every change. */
  readonly subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  /** React's snapshot: changes whenever anything shown may have. */
  readonly getSnapshot = (): number => this.#version;

  /** Connect and start the scanner's clock. */
  start(): void {
    this.session.start();
  }

  /** Disconnect and silence. */
  stop(): void {
    this.session.stop();
  }

  /** Run a user action on the scanner; settings are saved and the screen redrawn. */
  act(action: (now: number) => void): void {
    this.session.act(action);
  }

  /** Start the audio output: call from a click (browsers need a gesture). */
  async startAudio(): Promise<void> {
    try {
      await this.output.start();
      this.audioError = null;
    } catch (error) {
      this.audioError = error instanceof Error ? error.message : String(error);
    }
    this.outputChanged();
  }

  /** The user's Stop: silent until they start the audio again, which must then be heard. */
  stopAudio(): void {
    if (this.session.scanner.settings.muted) this.toggleMuted();
    this.output.stop?.("stop button");
  }

  /** The output started or stopped: the session plays only while it runs. */
  outputChanged(): void {
    this.session.setAudioRunning(this.output.running);
  }

  /** Pick what the Library screen edits. */
  readonly pick = (picked: Picked | null): void => {
    this.picked = picked;
    this.#changed();
  };

  /** Set the volume, 0 to 1. */
  setVolume(volume: number): void {
    this.act(() => {
      this.session.scanner.settings.volume = Math.min(1, Math.max(0, volume));
    });
  }

  /** Mute or unmute all audio. */
  toggleMuted(): void {
    this.act(() => {
      this.session.scanner.settings.muted = !this.session.scanner.settings.muted;
    });
  }

  /** Open or collapse a panel, or the left column. */
  setOpen(section: Section, open: boolean): void {
    this.layout.setOpen(section, open);
    this.#changed();
  }

  /** Replay the last 10 s of the talkgroup Hold would take; false when there is nothing to play. */
  replayLast(): boolean {
    const talkgroup = this.session.scanner.holdCandidate();
    if (talkgroup === null) return false;
    return this.#replay(this.session.replayTalkgroup(talkgroup), `the last 10 s of ${this.session.scanner.label(talkgroup)}`);
  }

  /** Replay one recent call from its start; false when its audio is gone. */
  replayCall(key: string, label: string): boolean {
    return this.#replay(this.session.replayCall(key), label);
  }

  /** Stop a replay early; live audio resumes. */
  stopReplay(): void {
    this.session.audio.stopClip();
  }

  /** Whether a recent call's audio is still kept. */
  canReplay(key: string): boolean {
    return this.output.running && this.session.store.has(key);
  }

  /** Ask the server to save `call`'s conversation (#236). */
  investigate(call: ScannerCall | null): void {
    this.session.investigate(call);
  }

  /** Reconnect now if waiting to: the page came back to the foreground. */
  retryNow(): void {
    this.session.connection.retryNow();
  }

  /** Drop the connection and open another: the phone moved to another network, where the old one is dead. */
  reconnect(): void {
    this.session.connection.stop();
    this.session.connection.start();
  }

  /** The user signed out: it ends at the sign-in panel, with nothing of theirs left here. */
  signedOut(): void {
    this.session.signedOut();
  }

  #replay(playing: boolean, label: string): boolean {
    if (playing) {
      this.clipLabel = label;
      this.#changed();
    }
    return playing;
  }

  #status(status: ConnectionStatus): void {
    this.status = status;
    this.retryAt = status.state === "waiting" ? this.#now() + status.retryInMs : null;
    this.#changed();
  }

  #syncGain(): void {
    const { volume, muted } = this.session.scanner.settings;
    this.output.setGain(volume, muted);
  }

  #changed(): void {
    if (this.session.audio.clip === null) this.clipLabel = null;
    // Settings load when the hello names the system: the gain follows them.
    this.#syncGain();
    // Without a connection the session holds no calls, which does not mean
    // they ended: the places wait for the replay on reconnect.
    if (this.connected) this.slots.update(this.session.scanner.activeCalls(), this.#now());
    this.#version += 1;
    for (const listener of this.#listeners) listener();
  }
}
