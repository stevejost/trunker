// Keeping one system's settings the same on every device a user signs in on
// (#260), by the contract in docs/plans/2026-12-20-scanner-clients-design.md,
// "Profiles over the wire". It asks for the profile on each connection,
// saves edits a moment after the last one, one save at a time, and merges
// what other devices saved (merge.ts).
//
// The device's copy in storage holds the unsaved edits, so they outlive the
// page. It belongs to one user on one server, and all of that user's tabs
// share it: every change starts from what is stored now, so tabs neither
// undo nor repeat each other's work.

import type { Command, Event } from "@trunker/protocol";

import { DEFAULT_BACKOFF, backoffDelay } from "../connection.ts";
import type { Backoff, Timers } from "../connection.ts";
import { emptyLibrary } from "../library/library.ts";
import { fields, strings } from "../library/storage.ts";
import type { Fields } from "../library/storage.ts";
import type { KeyValueStorage } from "../platform/storage.ts";
import { asideText, clearDevice, deviceSettings, isChosen, putAside } from "./device.ts";
import { mergeSettings, withAutomatic } from "./merge.ts";
import type { Renumbered } from "./merge.ts";
import { isUntouched, readProfile, same, sameSettings, systemIn, systemSettingsFrom, untouchedSettings, withoutExpired, writeProfile } from "./settings.ts";
import type { ProfileDocument, SystemSettings } from "./settings.ts";

/** Prefix of the storage key of a user's copies; the server and the user follow it. */
export const PROFILE_PREFIX = "trunker.profile.v1.";

/** An edit is saved this long after the last one, in ms: a name is typed letter by letter. */
export const SAVE_DELAY_MS = 1_500;

/** Another tab's edit is saved this long after it was heard of, in ms, should that tab be gone. */
export const OTHER_TAB_DELAY_MS = 10_000;

/** Waits after a `profile_failed` that may be tried again: 5 s, doubling to 5 minutes. */
export const RETRY_BACKOFF: Backoff = { ...DEFAULT_BACKOFF, initialMs: 5_000, maxMs: 300_000 };

/** How many saves with an unknown outcome are remembered. */
const SENT_KEPT = 8;

/** Why settings a newer client wrote are left alone, in words for the user. */
const NEWER = "a newer version of this app saved them, so reload the page to update it";

/** Why settings too large for the wire are not sent, in words for the user. */
const TOO_LARGE = "there is too much to save";

/** Where the user's settings are kept, for the screen. */
export type ProfileStatus =
  /** In this browser only: no signing in, or a server that keeps no profiles. */
  | { state: "device" }
  /** Nothing has come from the user's account yet. */
  | { state: "loading" }
  | { state: "saved" }
  /** Edits are not in the account yet, but will be. */
  | { state: "unsaved" }
  /** Edits are not in the account, and will not be without the user; `reason` says why. */
  | { state: "failed"; reason: string };

/** The device's copy of one system's settings. */
type Copy = {
  /** The profile's version `base` is from. */
  version: number;
  /** The settings as last known to be stored; null before the first profile. */
  base: SystemSettings | null;
  /** The settings with the edits made here. */
  mine: SystemSettings;
  /** Saves sent whose outcome is not known. */
  sent: { id: string; settings: SystemSettings }[];
  /** What the device had before the first sign-in, until it is saved to the profile. */
  before: string | null;
  /** Every new id something in `mine` got, by its old one, oldest first: for tabs that still show the old. */
  renumbered: [string, string][];
};

/** What a sync needs. */
export type ProfileSyncOptions = {
  storage: KeyValueStorage;
  /** The server's address and the user's subject there: whose copy this is. */
  server: string;
  user: string;
  system: string;
  timers: Timers;
  now: () => number;
  random: () => number;
  /** Send a command; false when there is no connection. */
  send: (command: Command) => boolean;
  /** Take settings that changed elsewhere; `renumbered` are ids that changed on the way. */
  show: (settings: SystemSettings, renumbered: Renumbered) => void;
  /** `status` may have changed. */
  onChange: () => void;
};

/** One user's settings of one system, in step with their profile. */
export class ProfileSync {
  readonly #options: ProfileSyncOptions;
  readonly #key: string;
  /** The stored text last read or written, and this system's copy in it. */
  #text: string | null = null;
  #copy: Copy;
  /** What the device had when this began. */
  readonly #device: SystemSettings;
  /** The settings the scanner has, and how many of the copy's new ids they include. */
  #shown: SystemSettings;
  #followed: number;
  /** The newest version heard of on this connection, and that profile when it can be read. */
  #heard: number | null = null;
  #profile: ProfileDocument | null = null;
  /** How many commands were sent on this connection: no more answers can come. */
  #commands = 0;
  /** A version older than the copy's, how often it came, and how often it may be old news (see `#isStale`). */
  #doubt: { version: number; times: number; limit: number } | null = null;
  #saving: { settings: SystemSettings; profile: ProfileDocument } | null = null;
  #saveTimer: unknown = null;
  #retryTimer: unknown = null;
  #failures = 0;
  /** Why saving stopped, until the next edit or connection. */
  #failure: string | null = null;
  #supported = true;
  #unsaved = false;

  constructor(options: ProfileSyncOptions) {
    this.#options = options;
    this.#key = PROFILE_PREFIX + JSON.stringify([options.server, options.user]);
    this.#device = deviceSettings(options.storage, options.system);
    this.#copy = { version: 0, base: null, mine: this.#device, sent: [], before: null, renumbered: [] };
    this.#copy = this.#read();
    this.#shown = this.#copy.mine;
    this.#followed = this.#copy.renumbered.length;
    this.#unsaved = isUnsaved(this.#copy, options.now());
  }

  /** The user's settings, as this device has them. */
  get settings(): SystemSettings {
    return this.#shown;
  }

  /** Whether the user's settings are kept here: false once the server turned out to keep no profiles for a user with no copy. */
  get active(): boolean {
    return this.#supported || this.#copy.base !== null;
  }

  get status(): ProfileStatus {
    if (!this.#supported) return { state: "device" };
    if (this.#failure !== null) return { state: "failed", reason: this.#failure };
    if (this.#copy.base === null) return { state: "loading" };
    return { state: this.#unsaved ? "unsaved" : "saved" };
  }

  /** The user is signed in on a new connection. */
  connected(): void {
    this.disconnected();
    this.#supported = true;
    this.#failure = null;
    this.#ask();
  }

  /** The connection is gone; edits are kept until the next. */
  disconnected(): void {
    this.#clearTimers();
    this.#heard = null;
    this.#profile = null;
    this.#commands = 0;
    this.#doubt = null;
    this.#saving = null;
  }

  /** The scanner's settings may have changed. */
  edited(settings: SystemSettings): void {
    if (sameSettings(settings, this.#shown)) return;
    const copy = this.#read();
    if (same(copy.mine, this.#shown)) {
      this.#shown = settings;
      this.#write({ ...copy, mine: settings });
    } else {
      // Another tab's edits, or ids it used up, which this one has not shown yet.
      const merged = mergeSettings(this.#shown, settings, copy.mine, this.#options.now(), this.#newIds());
      this.#shown = settings;
      this.#write({ ...copy, mine: merged.settings });
      this.#show(merged.settings, merged.renumbered);
    }
    if (this.#failure !== NEWER) this.#failure = null;
    this.#saveIn(SAVE_DELAY_MS);
  }

  /** Another tab stored something under `key`: follow it when it is this user's copy. */
  storageChanged(key: string | null): void {
    if (key !== this.#key) return;
    this.#show(this.#read().mine, this.#newIds());
    this.#unsaved = isUnsaved(this.#copy, this.#options.now());
    if (this.#unsaved && this.#saveTimer === null) this.#saveIn(OTHER_TAB_DELAY_MS);
    this.#options.onChange();
  }

  /** Take one event of the server; others than a profile's are ignored. */
  handleEvent(event: Event): void {
    if (event.type === "profile") this.#stored(event.version, event.settings);
    else if (event.type === "profile_saved") this.#saved(event.version);
    else if (event.type === "profile_failed") this.#failed(event.reason, event.retry);
    else if (event.type === "unsupported" && (event.command === "profile_get" || event.command === "profile_put")) this.#unsupported();
    else return;
    this.#options.onChange();
  }

  /**
   * The user signs out: send what is not saved while the connection is
   * still there, then remove their copy from the device. What the device
   * had before them goes aside if it never reached the profile.
   */
  signedOut(): void {
    this.#save();
    this.disconnected();
    for (const [system, value] of Object.entries(this.#readAll())) {
      const { before } = fields(value);
      if (typeof before === "string") putAside(this.#options.storage, system, before);
    }
    try {
      this.#options.storage.remove(this.#key);
    } catch {
      // Storage blocked: nothing was kept.
    }
  }

  #ask(): void {
    this.#commands += 1;
    this.#options.send({ type: "profile_get" });
  }

  /** The stored profile, in answer to a command or pushed after another device's save. */
  #stored(version: number, stored: unknown): void {
    const copy = this.#read();
    if (this.#isStale(version, copy)) return;
    this.#heard = version;
    // Whatever was being saved was refused, or is in this: `sent` tells.
    this.#saving = null;
    this.#profile = readProfile(stored);
    const theirs = this.#profile === null ? null : systemIn(this.#profile, this.#options.system);
    if (this.#profile === null || theirs === null) {
      this.#profile = null;
      this.#failure = NEWER;
      return;
    }
    if (this.#failure === NEWER) this.#failure = null;
    if (copy.base === null) {
      this.#claim(copy, theirs, version);
    } else {
      const known = this.#profile.saves;
      const own = copy.sent.filter(({ id }) => known.includes(id)).sort((a, b) => known.indexOf(a.id) - known.indexOf(b.id))[0];
      const { settings, saved, renumbered } = mergeSettings(own?.settings ?? copy.base, copy.mine, theirs, this.#options.now());
      // A new version decides every save sent; the same one says nothing.
      const sent = version === copy.version ? copy.sent : [];
      this.#write({ version, base: saved, mine: settings, sent, before: own === undefined ? copy.before : null, renumbered: [...copy.renumbered, ...renumbered] });
      this.#show(settings, this.#newIds());
    }
    this.#saveIn(SAVE_DELAY_MS);
  }

  /**
   * Whether to leave a profile alone: one no newer than the last heard. One
   * older than the copy means that another tab is ahead, whose version this
   * one will hear too, or that the server's database was restored from a
   * backup. So ask again until an answer to that must be among those that
   * came: the others are at most one per command sent before, and one push.
   */
  #isStale(version: number, copy: Copy): boolean {
    if (version < copy.version) {
      if (this.#doubt?.version !== version) this.#doubt = { version, times: 0, limit: this.#commands + 1 };
      this.#doubt.times += 1;
      if (this.#doubt.times > this.#doubt.limit) return false;
      this.#heard = version;
      this.#ask();
      return true;
    }
    return this.#heard !== null && version <= this.#heard;
  }

  /**
   * The first profile this device sees for the user. What the device had
   * moves into a profile without a library. A library in the profile wins,
   * and the device's settings go aside, except for edits made since signing
   * in, which are the user's like any other.
   */
  #claim(copy: Copy, theirs: SystemSettings, version: number): void {
    const { storage, system, now } = this.#options;
    const device = deviceSettings(storage, system);
    let base = untouchedSettings();
    let mine = isUntouched(copy.mine.library) ? { ...copy.mine, library: withAutomatic(emptyLibrary(), copy.mine.library) } : copy.mine;
    let before: string | null = null;
    if (isChosen(device)) {
      const text = asideText(system, { ...device, library: mine.library });
      if (isUntouched(theirs.library)) {
        before = text;
      } else {
        putAside(storage, system, text);
        const keepsLibrary = isUntouched(device.library);
        base = { ...device, library: keepsLibrary ? base.library : theirs.library };
        mine = { ...mine, library: keepsLibrary ? mine.library : theirs.library };
      }
    }
    const { settings, saved, renumbered } = mergeSettings(base, mine, theirs, now());
    if (this.#write({ version, base: saved, mine: settings, sent: [], before, renumbered: [...copy.renumbered, ...renumbered] })) clearDevice(storage, system);
    this.#show(settings, this.#newIds());
  }

  #saved(version: number): void {
    const saving = this.#saving;
    if (saving === null || (this.#heard !== null && version <= this.#heard)) return;
    this.#saving = null;
    this.#heard = version;
    this.#profile = saving.profile;
    this.#failures = 0;
    const copy = this.#read();
    // Another tab may have heard of this save, or of a later one, first.
    if (version > copy.version) this.#write({ ...copy, version, base: saving.settings, sent: [], before: null });
    this.#saveIn(SAVE_DELAY_MS);
  }

  #failed(reason: string, retry: boolean): void {
    this.#saving = null;
    this.#clearTimers();
    if (!retry) {
      this.#failure = reason;
      return;
    }
    this.#failures += 1;
    // Nothing says whether a save was stored, so ask first.
    this.#retryTimer = this.#options.timers.set(() => {
      this.#retryTimer = null;
      this.#heard = null;
      this.#ask();
    }, backoffDelay(this.#failures, RETRY_BACKOFF, this.#options.random));
  }

  #unsupported(): void {
    this.disconnected();
    this.#supported = false;
    const copy = this.#read();
    if (copy.base !== null) return;
    // As without signing in: the edits go under the device's own keys,
    // where another tab may have put its own by now.
    const { storage, system, now } = this.#options;
    const { settings, renumbered } = mergeSettings(this.#device, copy.mine, deviceSettings(storage, system), now());
    this.#forget();
    this.#show(settings, renumbered);
  }

  /** Save the edits `ms` from now; a wait after a failure is not cut short. */
  #saveIn(ms: number): void {
    if (this.#saveTimer !== null) this.#options.timers.clear(this.#saveTimer);
    this.#saveTimer = null;
    if (!this.#unsaved || this.#failure !== null || this.#retryTimer !== null) return;
    this.#saveTimer = this.#options.timers.set(() => {
      this.#saveTimer = null;
      this.#save();
    }, ms);
  }

  /** Send the edits, unless a save is under way or this tab is behind: what ends either starts it again. */
  #save(): void {
    const { now, random, send, system } = this.#options;
    if (this.#heard === null) return this.#ask();
    const copy = this.#read();
    if (this.#profile === null || this.#saving !== null || this.#heard !== copy.version) return;
    if (copy.base === null || !isUnsaved(copy, now())) return;
    this.#commands += 1;
    const settings = withoutExpired(copy.mine, now());
    const id = copy.sent.find((other) => sameSettings(other.settings, settings))?.id ?? random().toString(36).slice(2, 12);
    const profile = writeProfile(this.#profile, system, settings, id);
    this.#write({ ...copy, sent: [...copy.sent.filter((other) => other.id !== id), { id, settings }].slice(-SENT_KEPT) });
    try {
      if (send({ type: "profile_put", base_version: copy.version, settings: profile.raw })) this.#saving = { settings, profile };
    } catch {
      this.#failure = TOO_LARGE; // for one frame
      this.#options.onChange();
    }
  }

  /** The new ids, since what the scanner shows, by the old ones. */
  #newIds(): Renumbered {
    const ids = new Map<string, string>();
    for (const [from, to] of this.#copy.renumbered.slice(this.#followed)) {
      for (const [first, last] of ids) if (last === from) ids.set(first, to);
      ids.set(from, to);
    }
    return ids;
  }

  /** Give the scanner `settings`, unless it has them. */
  #show(settings: SystemSettings, renumbered: Renumbered): void {
    const shown = this.#shown;
    this.#shown = settings;
    this.#followed = this.#copy.renumbered.length;
    // Exactly the same: the scanner needs the id counter too.
    if (renumbered.size > 0 || !same(settings, shown)) this.#options.show(settings, renumbered);
  }

  /** This system's copy as stored now, which another tab may have changed; the tab's own when there is none. */
  #read(): Copy {
    let text: string | null;
    try {
      text = this.#options.storage.get(this.#key);
    } catch {
      return this.#copy;
    }
    if (text === this.#text) return this.#copy;
    const copy = parseCopy(parseJson(text)[this.#options.system]);
    if (copy !== null) {
      this.#text = text;
      this.#copy = copy;
    }
    return this.#copy;
  }

  /** The stored copies of all systems. */
  #readAll(): Fields {
    try {
      return parseJson(this.#options.storage.get(this.#key));
    } catch {
      return {};
    }
  }

  /** Keep `copy`; false when storage refused (it lasts for this visit only). */
  #write(copy: Copy): boolean {
    const base = copy.base === null ? null : { ...copy.base, library: withAutomatic(copy.base.library, copy.mine.library) };
    this.#copy = { ...copy, base };
    this.#unsaved = isUnsaved(this.#copy, this.#options.now());
    return this.#store({ ...this.#readAll(), [this.#options.system]: this.#copy });
  }

  #forget(): void {
    const { [this.#options.system]: _forgotten, ...others } = this.#readAll();
    this.#store(others);
  }

  #store(copies: Fields): boolean {
    const text = JSON.stringify(copies);
    try {
      if (Object.keys(copies).length === 0) this.#options.storage.remove(this.#key);
      else this.#options.storage.set(this.#key, text);
    } catch {
      return false;
    }
    this.#text = text;
    return true;
  }

  #clearTimers(): void {
    for (const timer of [this.#saveTimer, this.#retryTimer]) if (timer !== null) this.#options.timers.clear(timer);
    this.#saveTimer = null;
    this.#retryTimer = null;
  }
}

/** Whether a copy has edits that are not in the profile. */
function isUnsaved(copy: Copy, now: number): boolean {
  return copy.base !== null && !sameSettings(withoutExpired(copy.mine, now), withoutExpired(copy.base, now));
}

function parseJson(text: string | null): Fields {
  try {
    return fields(JSON.parse(text ?? "null"));
  } catch {
    return {};
  }
}

/** A stored copy; null when there is none that can be read. */
function parseCopy(value: unknown): Copy | null {
  if (value === undefined) return null;
  const { version, base, mine, sent, before, renumbered } = fields(value);
  const settings = systemSettingsFrom(mine);
  const from = base === null ? null : systemSettingsFrom(base);
  if (settings === null || !Number.isSafeInteger(version) || (base !== null && from === null)) return null;
  const saves = (Array.isArray(sent) ? sent : []).flatMap((save) => {
    const { id, settings } = fields(save);
    const read = systemSettingsFrom(settings);
    return typeof id === "string" && read !== null ? [{ id, settings: read }] : [];
  });
  const ids = (Array.isArray(renumbered) ? renumbered : []).map(strings).filter((pair): pair is [string, string] => pair.length === 2);
  return { version: version as number, base: from, mine: settings, sent: saves, before: typeof before === "string" ? before : null, renumbered: ids };
}
