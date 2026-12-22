// Where a system's library is stored on the device without a profile
// (#260; see ../profile/), and how stored JSON is read back.

import type { KeyValueStorage } from "../platform/storage.ts";
import { DEPARTMENT_SERVICES, LIBRARY_VERSION, OTHER_DEPARTMENT, emptyLibrary } from "./library.ts";
import type { Department, Library, ScanList } from "./library.ts";

/** Prefix of the storage key; the system name follows it. */
export const LIBRARY_PREFIX = "trunker.library.v1.";

/** A JSON object whose fields are not known yet. */
export type Fields = Record<string, unknown>;

/** `value` as a JSON object; an empty one when it is not. */
export const fields = (value: unknown): Fields => (value !== null && typeof value === "object" ? (value as Fields) : {});
const array = (value: unknown): unknown[] => (Array.isArray(value) ? value : []);
/** The strings of a JSON array; none when it is not one. */
export const strings = (value: unknown): string[] => array(value).filter((item) => typeof item === "string");
const isTalkgroup = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;

function parseDepartment(value: unknown): Department[] {
  const { id, name, categories, service } = fields(value);
  if (typeof id !== "string" || typeof name !== "string") return [];
  return [{ id, name, categories: strings(categories), service: DEPARTMENT_SERVICES.find((known) => known === service) ?? null }];
}

function parseList(value: unknown): ScanList[] {
  const { id, name, enabled, departments, types, out } = fields(value);
  if (typeof id !== "string" || typeof name !== "string") return [];
  return [{ id, name, enabled: enabled === true, departments: strings(departments), types: strings(types), out: array(out).filter(isTalkgroup) }];
}

/** A library from stored JSON text; null when there is none that can be read. Malformed entries are dropped. */
export function parseLibrary(text: string | null): Library | null {
  try {
    return libraryFrom(JSON.parse(text ?? "null"));
  } catch {
    return null;
  }
}

/** A library from parsed JSON; null when it cannot be read. Malformed entries, and ids of departments that are not there, are dropped. */
export function libraryFrom(value: unknown): Library | null {
  const stored = fields(value);
  if (stored["version"] !== LIBRARY_VERSION) return null;
  const departments = array(stored["departments"]).flatMap(parseDepartment);
  const known = new Set(departments.map((department) => department.id));
  const moved = Object.entries(fields(stored["moved"])).filter((entry): entry is [string, string] => typeof entry[1] === "string" && known.has(entry[1]));
  const lists = array(stored["lists"])
    .flatMap(parseList)
    .map((list) => ({ ...list, departments: list.departments.filter((id) => known.has(id) || id === OTHER_DEPARTMENT) }));
  // Never hand out an id in use, whatever the stored counter says.
  const used = [...departments, ...lists].map(({ id }) => (/^#\d+$/.test(id) ? Number(id.slice(1)) : 0));
  const counter = isTalkgroup(stored["nextId"]) ? stored["nextId"] : 1;
  return {
    ...emptyLibrary(),
    departments,
    moved: Object.fromEntries(moved),
    lists,
    everything: stored["everything"] === true,
    nextId: Math.max(counter, 1, ...used.map((id) => id + 1)),
  };
}

/** A system's stored library; null when there is none or storage is blocked. */
export function loadLibrary(storage: KeyValueStorage, systemName: string): Library | null {
  try {
    return parseLibrary(storage.get(LIBRARY_PREFIX + systemName));
  } catch {
    return null;
  }
}

/** Store a system's library; false when storage refused (it lasts for this visit only). */
export function saveLibrary(storage: KeyValueStorage, systemName: string, library: Library): boolean {
  try {
    storage.set(LIBRARY_PREFIX + systemName, JSON.stringify(library));
    return true;
  } catch {
    return false;
  }
}

/** A system's library as the text of an export file. */
export function exportLibrary(systemName: string, library: Library): string {
  return `${JSON.stringify({ system: systemName, ...library }, null, 2)}\n`;
}

/** What reading an export file gave: a library, or why not in words for the user. */
export type ImportedLibrary = { library: Library } | { problem: string };

/**
 * Read an export file for `systemName`. Also takes a copy of the browser's
 * own storage entry, `{"trunker.library.v1.<system>": "<library>"}`.
 */
export function importLibrary(text: string, systemName: string): ImportedLibrary {
  let file: Fields;
  try {
    file = fields(JSON.parse(text));
  } catch {
    return { problem: "That file is not a library export." };
  }
  const entry = Object.entries(file).find(([key]) => key.startsWith(LIBRARY_PREFIX));
  const system = entry === undefined ? file["system"] : entry[0].slice(LIBRARY_PREFIX.length);
  const library = parseLibrary(entry === undefined ? text : typeof entry[1] === "string" ? entry[1] : null);
  if (library === null || typeof system !== "string") return { problem: "That file is not a library export." };
  if (system !== systemName) return { problem: `That library is for ${system}, and this scanner is on ${systemName}.` };
  return { library };
}
