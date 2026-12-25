// A gateway's profile store and the devices of its users, for the profile
// tests (#260): scanner sessions on fake sockets and one fake clock.
// Commands and events wait in queues until the test lets them through, so
// it chooses every order, and what a dropped connection swallows. Synthetic
// users, talkgroups and names only.

import type { Command, Event, Role, TalkgroupInfo } from "@trunker/protocol";

import { MemoryStorage, SILENCE_TIMEOUT_MS, ScannerSession, followingSettings } from "../src/index.ts";
import type { KeyValueStorage, SystemSettings } from "../src/index.ts";

import { FakeServer, FakeTimers } from "./fakes.ts";

export const T0 = Date.UTC(2026, 0, 15, 12, 0, 0);
export const SYSTEM = "Synthetic";

const entry = (talkgroup: number, category: string): TalkgroupInfo => ({ talkgroup, alpha_tag: `TG ${talkgroup}`, description: "", tag: "", category, mode: "D" });
export const TABLE = [entry(101, "Fire"), entry(102, "Fire"), entry(201, "Sheriff"), entry(202, "Sheriff"), entry(301, "Transit")];

export const settle = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

/** Pseudorandom numbers in [0, 1), the same for the same seed (mulberry32). */
export function seeded(seed: number): () => number {
  let state = seed;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
  };
}

/** `value` with its keys sorted, as the database gives JSON back. */
function sorted(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sorted);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(Object.entries(value).sort(([a], [b]) => (a < b ? -1 : 1)).map(([key, item]) => [key, sorted(item)]));
}

type Profile = { version: number; settings: unknown };

/** The gateway: a profile per user, and the devices connected. */
export class FakeGateway {
  readonly profiles = new Map<string, Profile>();
  readonly devices: Device[] = [];
  /** Every `profile_put` that came, in order. */
  readonly puts: Extract<Command, { type: "profile_put" }>[] = [];
  /** Set to answer profile commands with this instead. */
  instead: ((command: Command) => Event) | null = null;

  profile(user: string): Profile {
    return this.profiles.get(user) ?? { version: 0, settings: null };
  }

  /** The stored settings of the test's system. */
  stored(user = "user-1"): Record<string, unknown> {
    const { systems } = this.profile(user).settings as { systems: Record<string, Record<string, unknown>> };
    return systems[SYSTEM] ?? {};
  }

  /** Store settings as some other client would: the devices hear of it. */
  store(settings: unknown, user = "user-1"): void {
    const stored = { version: this.profile(user).version + 1, settings: sorted(structuredClone(settings)) };
    this.profiles.set(user, stored);
    for (const device of this.devices) if (device.user === user && device.signedIn) device.inbox.push({ type: "profile", ...stored });
  }

  /** The database is lost, or `profile` is all a backup had of `user-1`. */
  lose(profile?: Profile): void {
    this.profiles.clear();
    if (profile !== undefined) this.profiles.set("user-1", profile);
  }

  /** The names an admin gave users. */
  readonly names = new Map<string, string>();

  /** What an admin asks about other users. */
  #admin(device: Device, command: Command): Event | null {
    if (command.type === "user_name") this.names.set(command.user, command.name);
    if (command.type === "users_get" || command.type === "user_name") {
      const users = [...new Set([...this.devices.map(({ user }) => user), ...this.profiles.keys()])].filter((user) => user !== device.user);
      return { type: "users", users: users.map((user) => ({ user, ...(this.names.get(user) ? { name: this.names.get(user)! } : {}) })) };
    }
    if (command.type === "user_profile_put" && command.base_version === this.profile(command.user).version) {
      this.store(command.settings, command.user);
      return { type: "user_profile_saved", user: command.user, version: this.profile(command.user).version };
    }
    if (command.type === "user_profile_get" || command.type === "user_profile_put") return { type: "user_profile", user: command.user, ...this.profile(command.user) };
    return null;
  }

  handle(device: Device, command: Command): void {
    if (command.type.startsWith("user")) {
      const answer = device.role === "admin" ? (this.instead?.(command) ?? this.#admin(device, command)) : { type: "user_failed" as const, reason: "only an admin can do this" };
      if (answer !== null) device.inbox.push(answer);
      return;
    }
    if (command.type !== "profile_get" && command.type !== "profile_put") return;
    if (command.type === "profile_put") this.puts.push(command);
    if (this.instead !== null) return void device.inbox.push(this.instead(command));
    const profile = this.profile(device.user);
    if (command.type === "profile_get" || command.base_version !== profile.version) return void device.inbox.push({ type: "profile", ...profile });
    const stored = { version: profile.version + 1, settings: sorted(structuredClone(command.settings)) };
    this.profiles.set(device.user, stored);
    device.inbox.push({ type: "profile_saved", version: stored.version });
    for (const other of this.devices) if (other !== device && other.user === device.user && other.signedIn) other.inbox.push({ type: "profile", ...stored });
  }
}

/** One browser's storage, which tells the other tabs what a tab stored. */
export class Browser {
  readonly storage = new MemoryStorage();
  readonly tabs: Device[] = [];

  view(tab: Device): KeyValueStorage {
    const tell = (key: string) => {
      for (const other of this.tabs) if (other !== tab) other.heard.push(key);
    };
    return {
      get: (key) => this.storage.get(key),
      set: (key, value) => {
        if (this.storage.get(key) !== value) tell(key);
        this.storage.set(key, value);
      },
      remove: (key) => {
        tell(key);
        this.storage.remove(key);
      },
    };
  }
}

/** Seeds each page differently: two must not name their saves alike. */
let pages = 0;

/** One page open on the gateway. */
export class Device {
  readonly session: ScannerSession;
  readonly user: string;
  role: Role = "listener";
  readonly server = new FakeServer([{ name: SYSTEM }]);
  /** Events the gateway sent, on their way. */
  inbox: Event[] = [];
  /** Storage keys other tabs wrote, not heard of yet. */
  heard: string[] = [];
  signedIn = false;
  /** Whether the page was told that the user signed out in another tab. */
  signedOutElsewhere = false;
  readonly renumbered: [string, string][] = [];
  /** The same, in the library of another user. */
  readonly otherRenumbered: [string, string][] = [];
  readonly #gateway: FakeGateway;
  readonly #browser: Browser;
  /** The latest socket's commands already taken. */
  #taken = 0;
  /** Null once signed out. */
  #token: string | null = "token";

  constructor(gateway: FakeGateway, browser: Browser, timers: FakeTimers, options: { user?: string | null; random?: () => number } = {}) {
    this.#gateway = gateway;
    this.#browser = browser;
    this.user = options.user ?? "user-1";
    const subject = options.user === null ? {} : { subject: this.user };
    this.session = new ScannerSession({
      url: "wss://scanner.example/wire",
      storage: browser.view(this),
      now: () => T0 + timers.now,
      timers,
      random: options.random ?? seeded((pages += 1)),
      createSocket: this.server.createSocket,
      tokens: { token: async () => (this.#token === null ? null : { token: this.#token, expiresInMs: null, ...subject }) },
      onSignedOutElsewhere: () => {
        this.signedOutElsewhere = true;
      },
      onRenumbered: (ids) => this.renumbered.push(...ids),
      onOtherRenumbered: (ids) => this.otherRenumbered.push(...ids),
    });
    gateway.devices.push(this);
    browser.tabs.push(this);
    this.session.start();
  }

  get scanner() {
    return this.session.scanner;
  }

  get settings(): SystemSettings {
    return { ...followingSettings(this.scanner.settings), library: this.scanner.library };
  }

  /** The names of the scan lists, in order. */
  get lists(): string[] {
    return this.scanner.library.lists.map((list) => list.name);
  }

  /** Connect and sign in; `table` null sends no talkgroup table yet. */
  async connect(table: TalkgroupInfo[] | null = TABLE): Promise<void> {
    this.session.connection.retryNow();
    await settle();
    this.#taken = 0;
    this.server.accept();
    this.signedIn = true;
    this.server.send({ type: "signed_in", role: this.role });
    if (table !== null) this.sendTable(table);
  }

  sendTable(table: TalkgroupInfo[] = TABLE): void {
    this.server.send({ type: "talkgroups", system: SYSTEM, part: 0, parts: 1, talkgroups: table });
  }

  /** The commands the gateway has not taken yet. */
  get waiting(): Command[] {
    return this.signedIn ? this.server.commands().slice(this.#taken) : [];
  }

  /** The gateway takes the next command; false when there is none. */
  take(): boolean {
    const command = this.waiting[0];
    if (command === undefined) return false;
    this.#taken += 1;
    this.#gateway.handle(this, command);
    return true;
  }

  /** The next event arrives; false when there is none. */
  receive(): boolean {
    const event = this.inbox.shift();
    if (event !== undefined) this.server.send(event);
    return event !== undefined;
  }

  /** The tab hears of the next key another tab wrote; false when there is none. */
  hear(): boolean {
    const key = this.heard.shift();
    if (key !== undefined) this.session.storageChanged(key);
    return key !== undefined;
  }

  /** The connection breaks, with whatever was on its way. */
  drop(): void {
    this.signedIn = false;
    this.inbox = [];
    this.server.drop();
  }

  /** The user signs out. */
  signOut(): void {
    this.#token = null;
    this.session.signedOut();
    while (this.take()); // sent before the close
    this.signedIn = false;
    this.inbox = [];
  }

  /** The page is closed. */
  close(): void {
    this.session.stop();
    this.signedIn = false;
    this.inbox = [];
    for (const list of [this.#gateway.devices, this.#browser.tabs]) list.splice(list.indexOf(this), 1);
  }
}

/** Let every queue run empty. */
export function drain(devices: readonly Device[]): void {
  while (devices.map((device) => device.take() || device.receive() || device.hear()).includes(true));
}

/** Let time pass with every server alive, and everything sent arrive. */
export function pass(timers: FakeTimers, devices: readonly Device[], ms: number): void {
  drain(devices);
  for (let left = ms; left > 0; left -= SILENCE_TIMEOUT_MS / 10) {
    timers.advance(Math.min(left, SILENCE_TIMEOUT_MS / 10));
    for (const device of devices) if (device.signedIn) device.server.heartbeat();
    drain(devices);
  }
}
