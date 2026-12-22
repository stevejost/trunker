// What this browser keeps under its own keys, without a profile: the
// library and the settings from before there was one, or from a server that
// keeps none. At the first sign-in they move into the user's profile, or
// aside when the profile has a library already (#260).

import { emptyLibrary } from "../library/library.ts";
import { LIBRARY_PREFIX, loadLibrary } from "../library/storage.ts";
import type { KeyValueStorage } from "../platform/storage.ts";
import { defaultSettings, loadSettings, saveSettings, settingsKey } from "../scanner/settings.ts";
import type { ScannerSettings } from "../scanner/settings.ts";
import { followingSettings, isUntouched, sameSettings, untouchedSettings } from "./settings.ts";
import type { SystemSettings } from "./settings.ts";

/** Prefix of the key of what was put aside; the system name follows it, then ".2" and so on when that is taken. */
export const ASIDE_PREFIX = "trunker.before-sign-in.v1.";

/** The device's own settings of a system; untouched ones when there are none. */
export function deviceSettings(storage: KeyValueStorage, system: string): SystemSettings {
  return { ...followingSettings(loadSettings(storage, system)), library: loadLibrary(storage, system) ?? emptyLibrary() };
}

/** Categories unticked before there was a library, while no library was made of them yet. */
export function untickedBefore(storage: KeyValueStorage, system: string): string[] {
  return loadLibrary(storage, system) === null ? loadSettings(storage, system).disabledLists : [];
}

/** Whether the user chose anything in `settings`. */
export function isChosen(settings: SystemSettings): boolean {
  return !isUntouched(settings.library) || !sameSettings({ ...settings, library: emptyLibrary() }, untouchedSettings());
}

/** Store the settings that never leave the device, without touching the others under the same key. */
export function saveDeviceOnly(storage: KeyValueStorage, system: string | null, { volume, muted }: ScannerSettings): void {
  saveSettings(storage, system, { ...loadSettings(storage, system), volume, muted });
}

/** Take the device's own settings of a system away: they are the user's now. */
export function clearDevice(storage: KeyValueStorage, system: string): void {
  try {
    storage.remove(LIBRARY_PREFIX + system);
  } catch {
    // Storage blocked: there was nothing to read either.
  }
  const { volume, muted } = loadSettings(storage, system);
  saveSettings(storage, system, { ...defaultSettings(), volume, muted });
}

/** Settings as `importLibrary` reads them: a copy of the browser's storage entries. */
export function asideText(system: string, { library, ...settings }: SystemSettings & { disabledLists: string[] }): string {
  return JSON.stringify({ [LIBRARY_PREFIX + system]: JSON.stringify(library), [settingsKey(system)]: JSON.stringify(settings) });
}

/** Keep `text` under a key of its own, which nothing reads again and nothing deletes; false when storage refused. */
export function putAside(storage: KeyValueStorage, system: string, text: string): boolean {
  try {
    let key = ASIDE_PREFIX + system;
    for (let copy = 2; storage.get(key) !== null; copy += 1) key = `${ASIDE_PREFIX}${system}.${copy}`;
    storage.set(key, text);
    return true;
  } catch {
    return false;
  }
}
