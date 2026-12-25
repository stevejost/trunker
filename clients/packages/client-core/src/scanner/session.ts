// A scanner session: the vanilla page's app.js without the DOM (#252). It
// joins one WireConnection, the Scanner, the replay AudioStore and the
// ScannerAudio; loads and saves settings per system; keeps the audio on
// the scanner's current call; and runs the scanner's clock (expiries once
// a second, and the end of a Delay to the moment). Signed in to a gateway
// that keeps profiles, the user's settings follow them (../profile/,
// #260); otherwise they stay on the device. The app renders from
// `scanner` and `audio` whenever `onChange` fires, and calls the actions.

import { AUDIO_FRAME_MS } from "@trunker/protocol";
import type { AudioPacket, Event, GatewayHistory, GatewayStatus, Hello, Message } from "@trunker/protocol";

import { ScannerAudio } from "../audio/scanner-audio.ts";
import type { ScannerAudioOptions } from "../audio/scanner-audio.ts";
import { WireConnection } from "../connection.ts";
import type { Backoff, ConnectionStatus, SocketLike, SubscriptionCommand, Timers } from "../connection.ts";
import { emptyLibrary } from "../library/library.ts";
import type { Library } from "../library/library.ts";
import { LIBRARY_PREFIX, loadLibrary, saveLibrary } from "../library/storage.ts";
import { saveDeviceOnly } from "../profile/device.ts";
import type { Renumbered } from "../profile/merge.ts";
import { OtherUsers } from "../profile/others.ts";
import { followingSettings, sameLibrary } from "../profile/settings.ts";
import { ProfileSync } from "../profile/sync.ts";
import type { ProfileStatus } from "../profile/sync.ts";
import type { KeyValueStorage } from "../platform/storage.ts";
import type { TokenSource } from "../platform/tokens.ts";
import { AudioStore } from "./audio-store.ts";
import { UNNAMED_SYSTEM, helloSystem } from "./investigate.ts";
import { Scanner } from "./scanner.ts";
import type { ScannerCall } from "./scanner.ts";
import { loadSettings, saveSettings } from "./settings.ts";

/** How often expiries (avoids, Continue windows, the Delay) are checked, in ms. */
export const TICK_MS = 1_000;

/** Signing out waits this long for unsaved edits to be saved, in ms. */
export const SIGN_OUT_SAVE_MS = 5_000;

/** The user's first profile waits this long for the talkgroup table, in ms, when the device's first library needs that. */
export const TABLE_WAIT_MS = 10_000;

/** Length of "Replay last 10 s", in blocks. */
export const REPLAY_TAIL_BLOCKS = 10_000 / AUDIO_FRAME_MS;

/**
 * The scanner's audio subscription while its sound is on: every call. The scanner may switch to
 * any call at once (priority, emergency, Listen) and Replay works for any
 * clear call heard, as on web protocol v1, where every client got all audio.
 */
export const SCANNER_SUBSCRIPTION: SubscriptionCommand = { type: "subscribe_all" };

/** While its sound is off: no audio, which would be sent for nothing. */
export const SILENT_SUBSCRIPTION: SubscriptionCommand = { type: "subscribe", targets: [] };

/** What a session needs. */
export type ScannerSessionOptions = {
  /** The `/wire` URL. */
  url: string;
  /** Where settings are kept, per system. */
  storage: KeyValueStorage;
  /** Which of the hello's systems to follow; the first by default. */
  system?: string;
  /** Something changed: render. */
  onChange?: () => void;
  /** Each change of connection status. */
  onStatus?: (status: ConnectionStatus) => void;
  /** Lists and departments got new ids, by their old ones (another device had taken those). */
  onRenumbered?: (ids: Renumbered) => void;
  /** The same, in the open library of another user (see `others`). */
  onOtherRenumbered?: (ids: Renumbered) => void;
  /** An answer to `gateway_status_get`; null when the server has none for this user. */
  onGatewayStatus?: (status: GatewayStatus | null) => void;
  /** An answer to `gateway_history_get`. */
  onGatewayHistory?: (history: GatewayHistory) => void;
  /** The user signed out in another tab of this browser: sign this one out too. */
  onSignedOutElsewhere?: () => void;
  /** The local clock in epoch ms; `Date.now` by default. */
  now?: () => number;
  createSocket?: (url: string) => SocketLike;
  timers?: Timers;
  backoff?: Backoff;
  random?: () => number;
  /** Signs in to a gateway that needs it (#204); `connection.role` is then the user's. */
  tokens?: TokenSource;
  /** Decoder creation and error reporting for the audio. */
  audio?: ScannerAudioOptions;
};

const SYSTEM_TIMERS: Timers = {
  set: (callback, ms) => setTimeout(callback, ms),
  clear: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
};

/** One scanner on one connection. */
export class ScannerSession {
  readonly scanner = new Scanner();
  readonly store = new AudioStore();
  readonly audio: ScannerAudio;
  readonly connection: WireConnection;
  /** The other users of the server and their libraries, for an admin. */
  readonly others: OtherUsers;
  /** The system followed, as the last hello named it; null before any hello. */
  systemName: string | null = null;
  readonly #options: ScannerSessionOptions;
  readonly #timers: Timers;
  readonly #now: () => number;
  /** The system name events must carry: the one followed, or null to take any (an older server). */
  #eventSystem: string | null = null;
  /** The library as last loaded or stored: only a changed one is stored, so an idle tab never undoes another's edits. */
  #storedLibrary: Library | null = null;
  /** The user's profile; null without a signed-in user, whose settings then stay on the device. */
  #profile: ProfileSync | null = null;
  /** The user `#profile` is of. */
  #user: string | null = null;
  /** The user's first profile, until the table has made the device's first library, or `until` (see `#holds`). */
  #held: { event: Event; until: number } | null = null;
  /** Looks whether signing out can go on, while it waits (see `saveNow`). */
  #leaving: (() => void) | null = null;
  #tickTimer: unknown = null;
  #waitTimer: unknown = null;

  constructor(options: ScannerSessionOptions) {
    this.#options = options;
    this.#timers = options.timers ?? SYSTEM_TIMERS;
    this.#now = options.now ?? Date.now;
    this.audio = new ScannerAudio(this.store, options.audio);
    this.audio.onClipEnd = () => this.#changed();
    this.connection = new WireConnection({
      url: options.url,
      onMessage: (message) => this.#message(message),
      onStatus: (status) => this.#status(status),
      subscription: SILENT_SUBSCRIPTION,
      ...pick(options, ["createSocket", "timers", "backoff", "random", "tokens"]),
    });
    this.scanner.settings = loadSettings(options.storage, null);
    this.others = new OtherUsers({
      now: this.#now,
      random: options.random ?? Math.random,
      send: (command) => this.connection.send(command),
      onRenumbered: (ids) => options.onOtherRenumbered?.(ids),
    });
  }

  /** Connect, and start the scanner's clock. */
  start(): void {
    this.connection.start();
    this.#scheduleTick();
  }

  /** Disconnect, stop the clock and silence the audio. */
  stop(): void {
    this.connection.stop();
    this.#clearTimer(this.#tickTimer);
    this.#clearTimer(this.#waitTimer);
    this.#tickTimer = null;
    this.#waitTimer = null;
    this.audio.close();
  }

  /** Open another user's library, for an admin; null goes back to the user's own. */
  showOther(user: string | null): void {
    if (this.systemName !== null) this.others.show(user, this.systemName, [...this.scanner.talkgroups.values()]);
    this.#changed();
  }

  /** Run a user action on the scanner (given the local time), then save settings, re-sync audio and render. */
  act(action: (now: number) => void): void {
    action(this.#now());
    this.#save();
    this.#changed();
  }

  /** Where the user's library and settings are kept, and whether edits are saved. */
  get profileStatus(): ProfileStatus {
    return this.#profile?.status ?? { state: "device" };
  }

  /**
   * Save the edits not in the user's account yet: before signing out, which
   * deletes them here. False when they cannot be saved, or not in time.
   */
  saveNow(): Promise<boolean> {
    const profile = this.#profile;
    if (!profile?.active) return Promise.resolve(true);
    return new Promise((resolve) => {
      const end = (saved: boolean) => {
        this.#clearTimer(timer);
        this.#leaving = null;
        profile.hurry(false);
        resolve(saved);
      };
      const timer = this.#timers.set(() => end(!profile.unsaved), SIGN_OUT_SAVE_MS);
      this.#leaving = () => {
        const { state } = profile.status;
        if (!profile.unsaved) end(true);
        else if (!this.connection.ready || state === "failed" || state === "device") end(false);
      };
      profile.hurry(true);
      this.#leaving();
    });
  }

  /**
   * The user signed out: nothing of theirs stays on the device or the
   * screen (see `saveNow` for edits not saved yet). Then connect afresh,
   * which ends signed out.
   */
  signedOut(): void {
    this.#profile?.signedOut();
    this.#profile = null;
    this.#user = null;
    this.others.close();
    this.systemName = null;
    this.scanner.settings = loadSettings(this.#options.storage, null);
    this.scanner.setSystemLibrary(null);
    this.connection.stop();
    this.connection.start();
  }

  /** Another tab stored something under `key`: take its library if it is this system's. */
  storageChanged(key: string | null): void {
    if (this.#profile?.active) return this.#profile.storageChanged(key);
    if (this.systemName === null || key !== LIBRARY_PREFIX + this.systemName) return;
    const library = loadLibrary(this.#options.storage, this.systemName);
    if (library === null) return;
    this.scanner.changeLibrary(() => library, this.#now());
    this.#storedLibrary = library;
    this.#changed();
  }

  /** The app's audio output started or stopped (e.g. the AudioContext's state changed). */
  setAudioRunning(running: boolean): void {
    if (running !== this.audio.running) this.connection.subscribe(running ? SCANNER_SUBSCRIPTION : SILENT_SUBSCRIPTION);
    this.audio.running = running;
    this.#changed();
  }

  /** Ask the server to save `call`'s conversation (#236); the reply updates `scanner.investigation`. */
  investigate(call: ScannerCall | null): void {
    if (!call || !this.connection.ready || this.scanner.askInvestigate(call) === null) return;
    this.connection
      .investigate(call.id)
      .then(
        (reply) => this.scanner.handleInvestigateReply(reply),
        () => {
          // The connection closed first; the disconnect forgot the request.
        },
      )
      .finally(() => this.#changed());
    this.#changed();
  }

  /** Replay one recent call by key; false when there is nothing to play. */
  replayCall(key: string): boolean {
    return this.#replay(this.store.forCall(key));
  }

  /** Replay the last 10 s heard on a talkgroup; false when there is nothing to play. */
  replayTalkgroup(talkgroup: number): boolean {
    return this.#replay(this.store.lastOfTalkgroup(talkgroup, REPLAY_TAIL_BLOCKS));
  }

  #replay(blocks: Float32Array[]): boolean {
    const playing = this.audio.playClip(blocks);
    if (playing) this.#changed();
    return playing;
  }

  #message(message: Message): void {
    if (message.kind === "hello") this.#hello(message.hello);
    else if (message.kind === "event") this.#event(message.event);
    else if (message.kind === "audio") this.#audioPacket(message.audio);
  }

  #hello(hello: Hello): void {
    const system = helloSystem(hello, this.#options.system);
    this.#eventSystem = system?.name ?? this.#options.system ?? null;
    this.scanner.setInvestigate(system);
    const name = this.#eventSystem || UNNAMED_SYSTEM;
    const { user } = this.connection;
    if (name !== this.systemName || user !== this.#user) {
      this.others.close();
      this.systemName = name;
      this.scanner.settings = loadSettings(this.#options.storage, name);
      this.scanner.setSystemLibrary(loadLibrary(this.#options.storage, name));
      this.#storedLibrary = this.scanner.library;
      this.#followUser(name, user);
    } else if (this.#profile?.active === false) {
      this.#followUser(name, user); // the server may keep profiles now
    }
    this.#changed();
  }

  /** Keep `user`'s settings of system `name` in step with their profile; with no user they stay on the device. */
  #followUser(name: string, user: string | null): void {
    this.#profile?.disconnected();
    this.#profile = null;
    this.#held = null;
    this.#user = user;
    if (user === null) return;
    const { storage, url, random } = this.#options;
    const profile = new ProfileSync({
      storage, server: new URL(url).origin, user, system: name, timers: this.#timers, now: this.#now, random: random ?? Math.random,
      send: (command) => this.connection.send(command),
      show: (settings, renumbered) => {
        this.scanner.takeSettings(settings, renumbered, this.#now());
        if (renumbered.size > 0) this.#options.onRenumbered?.(renumbered);
        this.#save(); // the table's categories may have joined
      },
      onChange: () => this.#changed(),
      onSignedOutElsewhere: () => this.#options.onSignedOutElsewhere?.(),
    });
    this.#profile = profile;
    const { library, ...settings } = profile.settings;
    Object.assign(this.scanner.settings, structuredClone(settings));
    // An empty one stays to be made from the table.
    this.scanner.setSystemLibrary(sameLibrary(library, emptyLibrary()) ? null : library);
  }

  #event(event: Event): void {
    if (event.type === "talkgroups") {
      if (!this.#ours(event.system)) return;
      const first = !this.scanner.libraryReady;
      if (this.scanner.addTalkgroups(event)) {
        if (first) this.#profile?.madeLibrary(this.scanner.library);
        this.#save();
      }
      if (this.scanner.libraryReady) this.#release();
    } else if (event.type === "gateway_status") {
      return this.#options.onGatewayStatus?.(event);
    } else if (event.type === "gateway_history") {
      return this.#options.onGatewayHistory?.(event);
    } else if (event.type === "unsupported" && event.command === "gateway_status_get") {
      return this.#options.onGatewayStatus?.(null);
    } else if (event.type === "profile" || event.type === "profile_saved" || event.type === "profile_failed" || event.type === "unsupported") {
      if (event.type === "profile" && this.#holds()) {
        this.#held = { event, until: this.#held?.until ?? this.#now() + TABLE_WAIT_MS };
        return;
      }
      const active = this.#profile?.active;
      this.#profile?.handleEvent(event);
      if (active && !this.#profile?.active) this.#save(); // the device keeps them, as without signing in
    } else if (event.type === "signed_in") {
      this.others.signedIn(event.role === "admin");
    } else if (!this.others.handleEvent(event)) {
      // Call events matter; an investigate_reply is answered through
      // WireConnection.investigate, and the rest are not the scanner's.
      if (event.type === "call_start" && !this.#ours(event.system)) return;
      if (!this.scanner.handleEvent(event, this.#now())) return;
      if (event.type === "call_end") void this.audio.endCall(event.call_id);
    }
    // After a `signed_in` the role may be new.
    this.#changed();
  }

  /**
   * Whether the user's first profile must wait: the device has unticked
   * categories from before there was a library, and only the table makes the
   * library that is to move up or aside.
   */
  #holds(): boolean {
    return this.#profile?.status.state === "loading" && !this.scanner.libraryReady && this.scanner.settings.disabledLists.length > 0;
  }

  /** Take the profile that waited. */
  #release(): void {
    const held = this.#held;
    this.#held = null;
    if (held !== null) this.#profile?.handleEvent(held.event);
  }

  /** Whether an event of `system` is for this scanner: any, when the hello named none. */
  #ours(system: string): boolean {
    return this.#eventSystem === null || system === this.#eventSystem;
  }

  #audioPacket(packet: AudioPacket): void {
    const call = this.scanner.audioCall(packet.call_id);
    if (call !== null) this.audio.packet(call, packet.data);
  }

  #status(status: ConnectionStatus): void {
    if (status.state === "open") {
      this.scanner.resetCalls(); // the server replays the calls in progress
      this.#profile?.connected();
    } else if (status.state === "waiting" || status.state === "stopped" || status.state === "signed_out") {
      this.scanner.resetCalls();
      this.scanner.setInvestigate(null);
      this.#profile?.disconnected();
      this.others.disconnected();
      if (status.state === "signed_out") this.others.close();
      this.#held = null;
      void this.audio.endAll(); // what is queued plays out
    }
    this.#options.onStatus?.(status);
    if (status.state !== "connecting") this.#changed();
  }

  /** Match the audio's live call to the scanner's current call. */
  #syncAudio(): void {
    if (this.audio.clip !== null) return;
    const want = this.scanner.currentId;
    const have = this.audio.liveCallId;
    if (want === have) return;
    if (have !== null && !this.scanner.calls.has(have)) this.audio.finishLive();
    else this.audio.stopLive();
    if (want !== null) this.audio.startLive(want);
  }

  #changed(): void {
    this.#syncAudio();
    this.#scheduleWaitEnd();
    this.#leaving?.();
    this.#options.onChange?.();
  }

  #save(): void {
    if (this.#options.tokens !== undefined && this.systemName === null) return; // whose they are is not known yet
    if (this.#profile?.active) {
      this.#profile.edited({ ...followingSettings(this.scanner.settings), library: this.scanner.library });
      saveDeviceOnly(this.#options.storage, this.systemName, this.scanner.settings);
      return;
    }
    saveSettings(this.#options.storage, this.systemName, this.scanner.settings);
    const { library, libraryReady } = this.scanner;
    if (this.systemName === null || !libraryReady || library === this.#storedLibrary) return;
    if (saveLibrary(this.#options.storage, this.systemName, library)) this.#storedLibrary = library;
  }

  #tick(): void {
    if (this.scanner.tick(this.#now())) this.#save();
    if (this.#held !== null && this.#held.until <= this.#now()) this.#release();
    this.#changed();
    this.#scheduleTick();
  }

  #scheduleTick(): void {
    this.#clearTimer(this.#tickTimer);
    this.#tickTimer = this.#timers.set(() => this.#tick(), TICK_MS);
  }

  /** Re-select the moment a Delay runs out, rather than on the next tick. */
  #scheduleWaitEnd(): void {
    this.#clearTimer(this.#waitTimer);
    this.#waitTimer = null;
    const wait = this.scanner.wait;
    if (wait === null || this.scanner.current() !== null) return;
    const delay = Math.max(0, wait.until - this.#now());
    this.#waitTimer = this.#timers.set(() => this.act((now) => this.scanner.tick(now)), delay);
  }

  #clearTimer(handle: unknown): void {
    if (handle !== null) this.#timers.clear(handle);
  }
}

/** The entries of `source` named in `keys` that are set: for optional options under exactOptionalPropertyTypes. */
function pick<T extends object, K extends keyof T>(source: T, keys: readonly K[]): Partial<Pick<T, K>> {
  const out: Partial<Pick<T, K>> = {};
  for (const key of keys) if (source[key] !== undefined) out[key] = source[key];
  return out;
}
