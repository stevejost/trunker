// What a user's profile holds (#260), and the settings JSON it travels in.
// The gateway stores the JSON without reading it, so its shape is ours:
//
//   { version, saves, systems: { <system name>: { library, priorities,
//     avoids, continueSeconds, delaySeconds } } }
//
// Volume, mute and what is collapsed stay on the device. A client keeps the
// fields it does not know, beside these and in each system's entry, and
// never writes over a version it does not know: a change that an older
// client would break needs a new PROFILE_VERSION.

import { automaticDepartment, emptyLibrary } from "../library/library.ts";
import type { Department, Library } from "../library/library.ts";
import { fields, libraryFrom, strings } from "../library/storage.ts";
import type { Fields } from "../library/storage.ts";
import { defaultSettings, settingsFrom } from "../scanner/settings.ts";
import type { ScannerSettings } from "../scanner/settings.ts";

/** The settings JSON's version. */
export const PROFILE_VERSION = 1;

/** How many past saves the settings name (see `writeProfile`). */
const SAVES_KEPT = 20;

/** The settings of one system that follow the user. */
export type SystemSettings = Pick<ScannerSettings, "priorities" | "avoids" | "continueSeconds" | "delaySeconds"> & { library: Library };

/** The part of the scanner's settings that follows the user, copied: the scanner changes its own in place. */
export function followingSettings(settings: ScannerSettings): Omit<SystemSettings, "library"> {
  const { priorities, avoids, continueSeconds, delaySeconds } = settings;
  return { priorities: { ...priorities }, avoids: { ...avoids }, continueSeconds, delaySeconds };
}

/** The settings of a system the user has not touched. */
export function untouchedSettings(): SystemSettings {
  return { ...followingSettings(defaultSettings()), library: emptyLibrary() };
}

/** One system's settings from parsed JSON; null when its library is one this client cannot read. */
export function systemSettingsFrom(value: unknown): SystemSettings | null {
  const stored = fields(value);
  const library = stored["library"] === undefined ? emptyLibrary() : libraryFrom(stored["library"]);
  return library === null ? null : { ...followingSettings(settingsFrom(stored)), library };
}

/** A profile's settings JSON, read as far as this client understands it. */
export type ProfileDocument = {
  /** All of it, to write back what is not ours. */
  raw: Fields;
  /** The ids of the last saves, newest first. */
  saves: string[];
};

/** Read a profile's settings, null for none stored. Returns null when a newer client (or something else) wrote them. */
export function readProfile(settings: unknown): ProfileDocument | null {
  if (settings === null) return { raw: {}, saves: [] };
  const raw = fields(settings);
  return raw["version"] === PROFILE_VERSION ? { raw, saves: strings(raw["saves"]) } : null;
}

/** One system's settings in a profile; null when its library is one this client cannot read. */
export function systemIn(profile: ProfileDocument, system: string): SystemSettings | null {
  return systemSettingsFrom(fields(profile.raw["systems"])[system]);
}

/**
 * The profile with one system's settings replaced. `save` names this save:
 * a client that never heard whether its save was stored finds out from the
 * next profile it reads.
 */
export function writeProfile(profile: ProfileDocument, system: string, settings: SystemSettings, save: string): ProfileDocument {
  const systems = fields(profile.raw["systems"]);
  const saves = [save, ...profile.saves.filter((other) => other !== save)].slice(0, SAVES_KEPT);
  return {
    raw: { ...profile.raw, version: PROFILE_VERSION, saves, systems: { ...systems, [system]: { ...fields(systems[system]), ...settings } } },
    saves,
  };
}

/** Whether two values hold the same; the order of an object's keys does not count, and the database changes it. */
export function same(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (typeof a !== "object" || typeof b !== "object" || a === null || b === null || Array.isArray(a) !== Array.isArray(b)) return false;
  const keys = Object.keys(a);
  return keys.length === Object.keys(b).length && keys.every((key) => Object.hasOwn(b, key) && same((a as Fields)[key], (b as Fields)[key]));
}

/** Whether two settings differ in nothing the user chose; the id counter is not a choice. */
export function sameSettings(a: SystemSettings, b: SystemSettings): boolean {
  if (a === b) return true;
  return same({ ...a, library: null }, { ...b, library: null }) && sameLibrary(a.library, b.library);
}

/** Whether two libraries differ in nothing the user chose. */
export function sameLibrary(a: Library, b: Library): boolean {
  return a === b || same({ ...a, nextId: 0 }, { ...b, nextId: 0 });
}

/** `settings` without the avoids that have run out: running out is not an edit. */
export function withoutExpired(settings: SystemSettings, now: number): SystemSettings {
  const avoids = Object.entries(settings.avoids).filter(([, expiry]) => expiry === null || expiry > now);
  return { ...settings, avoids: Object.fromEntries(avoids) };
}

/** Whether a department is just as its category made it. */
export function isAutomatic(department: Department): boolean {
  return same(department, automaticDepartment(department.id));
}

/** Whether nobody arranged a library: empty, or as the talkgroup table made it. */
export function isUntouched(library: Library): boolean {
  const names = library.departments.map((department) => department.id);
  return (
    library.everything &&
    library.lists.length === 0 &&
    Object.keys(library.moved).length === 0 &&
    library.departments.every(isAutomatic) &&
    same(names, names.toSorted((a, b) => a.localeCompare(b)))
  );
}
