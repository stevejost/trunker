// An admin's view of the other users of a gateway: who there is, and one
// user's library to edit. Their settings are held by a Scanner of its own,
// which plays nothing: what shows and edits a library works on either.
//
// Edits are saved as another device of that user would save them: into the
// stored profile, by version, merged when it changed meanwhile, and named
// in it (`saves`), so that their own devices merge them too.

import type { Command, Event, TalkgroupInfo, UserInfo } from "@trunker/protocol";

import { emptyLibrary } from "../library/library.ts";
import { Scanner } from "../scanner/scanner.ts";
import { mergeSettings, withAutomatic } from "./merge.ts";
import type { Renumbered } from "./merge.ts";
import { followingSettings, readProfile, sameLibrary, sameSettings, systemIn, writeProfile } from "./settings.ts";
import type { ProfileDocument, SystemSettings } from "./settings.ts";

/** Where one user's library stands. */
export type OtherState =
  /** Asked for; nothing to show yet. */
  | { at: "loading" }
  /** As stored, when last read. */
  | { at: "ready" }
  | { at: "saving" }
  /** Not read, or not saved; `reason` says why, in words for the user. */
  | { at: "failed"; reason: string };

/** One other user's library. */
export class OtherLibrary {
  readonly user: string;
  readonly scanner = new Scanner();
  state: OtherState = { at: "loading" };
  /** What the edits started from, as stored in `version`; null until it is read. */
  stored: { version: number; profile: ProfileDocument; settings: SystemSettings } | null = null;
  /** The save under way, or one whose outcome is not known: its id, and what it saved. */
  sent: { id: string; settings: SystemSettings } | null = null;

  constructor(user: string) {
    this.user = user;
  }

  get settings(): SystemSettings {
    return { ...followingSettings(this.scanner.settings), library: this.scanner.library };
  }

  /** Whether there are edits that are not known to be stored. */
  get unsaved(): boolean {
    return this.stored !== null && !sameSettings(this.settings, this.stored.settings);
  }
}

export type OtherUsersOptions = {
  now: () => number;
  random: () => number;
  /** Send a command; false when there is no connection. */
  send: (command: Command) => boolean;
  /** Ids in the open library that changed as it merged. */
  onRenumbered: (ids: Renumbered) => void;
};

/** The other users, for an admin. */
export class OtherUsers {
  readonly #options: OtherUsersOptions;
  /** Everyone else; null when the user is no admin, or the server too old to say. */
  users: readonly UserInfo[] | null = null;
  /** The library that is open. */
  open: OtherLibrary | null = null;
  /** Why the last naming failed; null when it did not. */
  nameProblem: string | null = null;
  #system = "";
  #table: readonly TalkgroupInfo[] = [];
  /** What was asked, oldest first: a `user_failed` does not say what failed. */
  #asked: ("users" | "name" | "profile")[] = [];

  constructor(options: OtherUsersOptions) {
    this.#options = options;
  }

  /** The user signed in, as an admin or not. */
  signedIn(admin: boolean): void {
    if (!admin) return this.close();
    if (this.users === null) this.#ask("users", { type: "users_get" });
    // The connection was lost: what is stored now tells what became of a save.
    if (this.open !== null && this.open.state.at !== "ready" && !this.#asked.includes("profile")) this.#read(this.open);
  }

  /** The connection is gone, and with it every answer. The open library stays: it may have edits. */
  disconnected(): void {
    this.#asked = [];
    if (this.open?.state.at === "saving") this.open.state = { at: "failed", reason: "the connection was lost" };
  }

  /** The user signed out, or may not do this any more. */
  close(): void {
    this.users = null;
    this.open = null;
  }

  /** Open the library of `user` in `system`, whose talkgroup table is `table`; null closes it. */
  show(user: string | null, system: string, table: readonly TalkgroupInfo[]): void {
    this.open = null;
    if (user === null) return;
    this.#system = system;
    this.#table = table;
    this.open = new OtherLibrary(user);
    this.#read(this.open);
  }

  /** Name a user; empty for no name. */
  name(user: string, name: string): void {
    this.nameProblem = this.#ask("name", { type: "user_name", user, name }) ? null : "there is no connection";
  }

  /** Save the edits made to the open library. */
  save(): void {
    const { open } = this;
    if (open === null || open.stored === null || open.state.at === "saving") return;
    // A save whose outcome is not known is looked for first.
    if (open.sent !== null) return this.#read(open);
    if (open.unsaved) this.#put(open);
    else open.state = { at: "ready" };
  }

  /** Take one event; false when it is not about the other users. */
  handleEvent(event: Event): boolean {
    if (event.type === "users") {
      this.#asked.shift();
      this.users = event.users;
    } else if (event.type === "user_failed") {
      this.#failed(event.reason);
    } else if (event.type === "user_profile") {
      this.#asked.shift();
      // Opened twice, it is read twice: the last answer counts.
      if (this.open?.user === event.user && !this.#asked.includes("profile")) this.#stored(this.open, event.version, event.settings);
    } else if (event.type === "user_profile_saved") {
      this.#asked.shift();
      if (this.open?.user === event.user) this.#saved(this.open, event.version);
    } else {
      return false;
    }
    return true;
  }

  #ask(what: "users" | "name" | "profile", command: Command): boolean {
    const sent = this.#options.send(command);
    if (sent) this.#asked.push(what);
    return sent;
  }

  #read(open: OtherLibrary): void {
    open.state = this.#ask("profile", { type: "user_profile_get", user: open.user }) ? { at: open.stored === null ? "loading" : "saving" } : { at: "failed", reason: "there is no connection" };
  }

  #put(open: OtherLibrary): void {
    if (open.stored === null) return;
    const { version, profile } = open.stored;
    // Not of a device's kind: theirs start with the device's own tag.
    const id = `admin-${this.#options.random().toString(36).slice(2, 12)}`;
    const { raw } = writeProfile(profile, this.#system, open.settings, id);
    try {
      if (this.#ask("profile", { type: "user_profile_put", user: open.user, base_version: version, settings: raw })) {
        open.sent = { id, settings: open.settings };
        open.state = { at: "saving" };
      } else open.state = { at: "failed", reason: "there is no connection" };
    } catch {
      open.state = { at: "failed", reason: "there is too much to save" }; // for one frame
    }
  }

  /** What is stored: to show, or to merge the edits into. */
  #stored(open: OtherLibrary, version: number, settings: unknown): void {
    const profile = readProfile(settings);
    const theirs = profile === null ? null : systemIn(profile, this.#system);
    if (profile === null || theirs === null) {
      open.state = { at: "failed", reason: "a newer version of this app saved it, so reload the page to update it" };
      return;
    }
    const { scanner } = open;
    if (open.stored === null) {
      const { library, ...rest } = theirs;
      Object.assign(scanner.settings, structuredClone(rest));
      // An empty one is made from the table, as on their own devices.
      scanner.setSystemLibrary(sameLibrary(library, emptyLibrary()) ? null : library);
      scanner.setTalkgroups(this.#table);
      open.stored = { version, profile, settings: { ...theirs, library: withAutomatic(library, scanner.library) } };
      open.state = { at: "ready" };
      return;
    }
    // Of a save that was stored after all, what is there now has the edits.
    const base = open.sent !== null && profile.saves.includes(open.sent.id) ? open.sent.settings : open.stored.settings;
    const merged = mergeSettings(base, open.settings, theirs, this.#options.now());
    open.sent = null;
    open.stored = { version, profile, settings: merged.saved };
    scanner.takeSettings(merged.settings, merged.renumbered, this.#options.now());
    if (merged.renumbered.size > 0) this.#options.onRenumbered(merged.renumbered);
    if (open.unsaved) this.#put(open);
    else open.state = { at: "ready" };
  }

  #saved(open: OtherLibrary, version: number): void {
    const { stored, sent } = open;
    if (stored === null || sent === null) return;
    open.stored = { version, settings: sent.settings, profile: writeProfile(stored.profile, this.#system, sent.settings, sent.id) };
    open.sent = null;
    open.state = { at: "ready" };
  }

  #failed(reason: string): void {
    const what = this.#asked.shift();
    if (what === "name") this.nameProblem = reason;
    else if (what === "profile" && this.open !== null) this.open.state = { at: "failed", reason };
  }
}
