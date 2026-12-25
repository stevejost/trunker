// Merging one system's settings when two devices changed them (#260):
// `mine` has this device's unsaved edits, `theirs` is the stored profile,
// and `base` is what both started from. A pure function, item by item: a
// priority, an avoid, a time, a talkgroup's place, each field of a
// department or a scan list, each department a list has, each talkgroup
// left out of it, and the order of the lists and of the departments.
//
// The rule: an item only one side changed takes that change. When both
// changed the same item, the edit saved last wins, which is `mine`; but a
// deletion always loses to an edit.
//
// - Ids the user's edits made ("#n") may be taken in `theirs`: those of
//   `mine` get new ones everywhere they are used.
// - A department the table made by itself is nobody's edit.
// - What one side placed in a department the other merged away goes where
//   that went. A department still used otherwise comes back.

import { OTHER_DEPARTMENT, addCategoryNames, automaticDepartment } from "../library/library.ts";
import type { Department, Library, ScanList } from "../library/library.ts";
import { isAutomatic, same, sameLibrary, withoutExpired } from "./settings.ts";
import type { SystemSettings } from "./settings.ts";

/** New ids by old, for what shows or holds an item by its id. */
export type Renumbered = ReadonlyMap<string, string>;

/** Settings merged, and the ids of `mine` that changed on the way. */
export type Merged = {
  settings: SystemSettings;
  /** `theirs`, with the departments that `mine` got from its talkgroup table: what is saved, less what is no edit. */
  saved: SystemSettings;
  renumbered: Renumbered;
};

/**
 * Merge the edits from `base` to `mine` into `theirs`. `renamed` are ids of
 * `base` that `theirs` has under new ones already. `shared` says that every
 * id `theirs` made since `base` was made by `mine`, and names the same thing.
 */
export function mergeSettings(base: SystemSettings, mine: SystemSettings, theirs: SystemSettings, now: number, renamed: Renumbered = new Map(), shared = false): Merged {
  const [b, m, t] = [withoutExpired(base, now), withoutExpired(mine, now), withoutExpired(theirs, now)];
  const made = shared ? new Map<string, string>() : newNumbers(b.library, m.library, t.library);
  // Those of `mine` first: applied one after the other, no id changes twice.
  const renumbered = new Map([...made, ...[...renamed].filter(([from]) => !made.has(from))]);
  const own = renumber(m.library, renumbered);
  const saved = { ...t, library: withAutomatic(t.library, own) };
  const settings: SystemSettings = {
    library: mergeLibrary(renumber(b.library, renamed), own, saved.library),
    priorities: mergeRecord(b.priorities, m.priorities, t.priorities),
    avoids: mergeRecord(b.avoids, m.avoids, t.avoids),
    continueSeconds: pick(b.continueSeconds, m.continueSeconds, t.continueSeconds),
    delaySeconds: pick(b.delaySeconds, m.delaySeconds, t.delaySeconds),
  };
  return { settings, saved, renumbered };
}

/** `mergeSettings` for the library alone. */
export function mergeLibraries(base: Library, mine: Library, theirs: Library, renamed: Renumbered = new Map()): { library: Library; renumbered: Renumbered } {
  const only = (library: Library): SystemSettings => ({ library, priorities: {}, avoids: {}, continueSeconds: 0, delaySeconds: 0 });
  const { settings, renumbered } = mergeSettings(only(base), only(mine), only(theirs), 0, renamed);
  return { library: settings.library, renumbered };
}

/**
 * `mergeSettings` when `base` and `mine` never came from `theirs`, so that
 * the same "#n" names different things: those of `mine` all get new ones.
 */
export function mergeApart(base: SystemSettings, mine: SystemSettings, theirs: SystemSettings, now: number): Merged {
  const by = theirs.library.nextId - 1;
  const ids = new Map<string, string>();
  // From the last: applied one after the other, no id changes twice.
  if (by > 0) for (let number = mine.library.nextId - 1; number > 0; number -= 1) ids.set(`#${number}`, `#${number + by}`);
  const apart = (settings: SystemSettings) => ({ ...settings, library: renumber(settings.library, ids) });
  return { ...mergeSettings(apart(base), apart(mine), theirs, now), renumbered: ids };
}

/**
 * What a profile should hold after the server lost saves: everything in
 * `kept`, which a device last knew to be stored, and in `theirs`, which the
 * server has now. What only one has stays; where they differ, `kept` is the
 * newer. A list or department is the same one when id and name are.
 */
export function restoreLost(kept: SystemSettings, theirs: SystemSettings, now: number): Merged {
  const inBoth = <T>(a: Record<string, T>, b: Record<string, T>) => Object.fromEntries(Object.entries(a).filter(([key]) => Object.hasOwn(b, key)));
  const alike = <T extends { id: string; name: string }>(a: readonly T[], b: readonly T[]) =>
    a.filter(({ id, name }) => b.some((other) => other.id === id && (other.name === name || numberOf(id) === null)));
  const [t, k] = [theirs.library, kept.library];
  const common: SystemSettings = {
    ...theirs,
    priorities: inBoth(theirs.priorities, kept.priorities),
    avoids: inBoth(theirs.avoids, kept.avoids),
    library: { ...t, departments: alike(t.departments, k.departments), lists: alike(t.lists, k.lists), moved: inBoth(t.moved, k.moved) },
  };
  return mergeSettings(common, kept, theirs, now);
}

/** `library` with the departments `other` got from its talkgroup table, for categories `library` does not know. */
export function withAutomatic(library: Library, other: Library): Library {
  return addCategoryNames(library, other.departments.filter(isAutomatic).map((department) => department.id));
}

/** One item by the rule; undefined is an item that is not there. */
function pick<T>(base: T, mine: T, theirs: T): T {
  if (same(mine, base)) return theirs;
  if (same(theirs, base)) return mine;
  return mine === undefined ? theirs : mine;
}

function mergeRecord<T>(base: Record<string, T>, mine: Record<string, T>, theirs: Record<string, T>): Record<string, T> {
  const out: Record<string, T> = {};
  for (const key of Object.keys({ ...theirs, ...mine })) {
    const value = pick(base[key], mine[key], theirs[key]);
    if (value !== undefined) out[key] = value;
  }
  return out;
}

/** The number of an id the user's edits made, or null for a category's. */
function numberOf(id: string): number | null {
  return /^#\d+$/.test(id) ? Number(id.slice(1)) : null;
}

/**
 * New numbers for the ids `mine` made that `theirs` has handed out: also for
 * what `mine` made and deleted, which another tab may show and still edit.
 */
function newNumbers(base: Library, mine: Library, theirs: Library): Renumbered {
  const known = new Set([...base.departments, ...base.lists].map(({ id }) => id));
  const made = new Set([...mine.departments, ...mine.lists].filter(({ id }) => !known.has(id)).map(({ id }) => numberOf(id) ?? Infinity));
  for (let number = base.nextId; number < Math.min(mine.nextId, theirs.nextId); number += 1) made.add(number);
  const first = Math.max(mine.nextId, theirs.nextId);
  const taken = [...made].filter((number) => number < theirs.nextId).sort((a, b) => a - b);
  return new Map(taken.map((number, index) => [`#${number}`, `#${first + index}`]));
}

/** `library` with new ids for some lists and departments, everywhere they are used. */
function renumber(library: Library, ids: Renumbered): Library {
  if (ids.size === 0) return library;
  const now = (id: string) => ids.get(id) ?? id;
  return {
    ...library,
    departments: library.departments.map((department) => ({ ...department, id: now(department.id) })),
    moved: Object.fromEntries(Object.entries(library.moved).map(([talkgroup, id]) => [talkgroup, now(id)])),
    lists: library.lists.map((list) => ({ ...list, id: now(list.id), departments: list.departments.map(now) })),
    nextId: Math.max(library.nextId, ...[...ids.values()].map((id) => (numberOf(id) ?? 0) + 1)),
  };
}

/** A library with what the merge looks up in it. */
type Side = {
  library: Library;
  departments: ReadonlyMap<string, Department>;
  lists: ReadonlyMap<string, ScanList>;
  /** Department id by category. */
  places: ReadonlyMap<string, string>;
};

function side(library: Library): Side {
  return {
    library,
    departments: new Map(library.departments.map((department) => [department.id, department])),
    lists: new Map(library.lists.map((list) => [list.id, list])),
    places: new Map(library.departments.flatMap(({ id, categories }) => categories.map((category): [string, string] => [category, id]))),
  };
}

/** Whether a library has a department to put things in. */
const has = (side: Side, id: string): boolean => id === OTHER_DEPARTMENT || side.departments.has(id);

/** The department as both sides started from it: a category's exists before any table names it. */
function startOf(base: Side, id: string): Department | undefined {
  return base.departments.get(id) ?? (numberOf(id) === null ? automaticDepartment(id) : undefined);
}

function mergeLibrary(base: Library, mine: Library, theirs: Library): Library {
  const nextId = Math.max(mine.nextId, theirs.nextId);
  if (sameLibrary(mine, base)) return { ...theirs, nextId };
  if (sameLibrary(theirs, base)) return { ...mine, nextId };
  const [b, m, t] = [side(base), side(mine), side(theirs)];
  const place = (id: string): string => {
    const gone = !has(m, id) ? m : !has(t, id) ? t : null;
    return (gone === null ? null : heir(b, gone, id)) ?? id;
  };

  const moved = Object.fromEntries(Object.entries(mergeRecord(base.moved, mine.moved, theirs.moved)).map(([talkgroup, id]) => [talkgroup, place(id)]));
  const categories = new Map<string, string>();
  for (const category of new Set([...t.places.keys(), ...m.places.keys()])) {
    const start = b.places.get(category) ?? category;
    categories.set(category, place(pick(start, m.places.get(category) ?? start, t.places.get(category) ?? start)));
  }
  const used = new Set([...Object.values(moved), ...categories.values()]);

  const lists = new Map<string, ScanList>();
  for (const id of new Set([...t.lists.keys(), ...m.lists.keys()])) {
    const list = pickList(b, m, t, id);
    if (list === null) continue;
    const before = b.lists.get(id)?.departments ?? [];
    const departments = list.departments.map((department) => (before.includes(department) ? department : place(department)));
    for (const department of departments) if (!before.includes(department)) used.add(department);
    lists.set(id, { ...list, departments: [...new Set(departments)] });
  }

  const departments = new Map<string, Department>();
  for (const id of new Set([...t.departments.keys(), ...m.departments.keys()])) {
    const department = pickDepartment(b, m, t, id, used.has(id));
    if (department === null) continue;
    departments.set(id, { ...department, categories: [...categories].filter(([, place]) => place === id).map(([category]) => category) });
  }
  const there = (id: string) => id === OTHER_DEPARTMENT || departments.has(id);
  return {
    version: theirs.version,
    departments: ordered(base.departments, mine.departments, theirs.departments, departments),
    moved,
    lists: ordered(base.lists, mine.lists, theirs.lists, lists).map((list) => ({
      ...list,
      departments: [...new Set(list.departments.map((id) => (there(id) ? id : place(id))))].filter(there),
    })),
    everything: pick(base.everything, mine.everything, theirs.everything),
    nextId,
  };
}

/** Where everything in department `id` went when `gone` merged it away; null when it did not go to one place. */
function heir(base: Side, gone: Side, id: string): string | null {
  const categories = startOf(base, id)?.categories ?? [];
  const talkgroups = Object.keys(base.library.moved).filter((talkgroup) => base.library.moved[talkgroup] === id);
  const places = new Set([...categories.map((category) => gone.places.get(category)), ...talkgroups.map((talkgroup) => gone.library.moved[talkgroup])]);
  const [place] = places;
  return places.size === 1 && place !== undefined ? place : null;
}

/** A department by the rule, its categories aside; null when it is deleted. `used` says something merged is in it. */
function pickDepartment(base: Side, mine: Side, theirs: Side, id: string, used: boolean): Department | null {
  const start = startOf(base, id);
  const [m, t] = [mine.departments.get(id) ?? start, theirs.departments.get(id) ?? start];
  if (m === undefined || t === undefined) return m ?? t ?? null; // one side made it
  const department = { ...t, name: pick(start?.name, m.name, t.name) ?? t.name, service: pick(start?.service, m.service, t.service) ?? null };
  const deleted = !mine.departments.has(id) || !theirs.departments.has(id);
  const edited = department.name !== start?.name || department.service !== start.service;
  return deleted && !used && !edited ? null : department;
}

/** A scan list by the rule; null when it is deleted. Its departments may be some that are not there any more. */
function pickList(base: Side, mine: Side, theirs: Side, id: string): ScanList | null {
  const [b, m, t] = [base.lists.get(id), mine.lists.get(id), theirs.lists.get(id)];
  if (m === undefined || t === undefined) return pick(b, m, t) ?? null;
  // A department that went with its own deletion was not taken off the list.
  const departmentsOf = (side: Side, list: ScanList) => [...list.departments, ...(b?.departments ?? []).filter((department) => !has(side, department))];
  return {
    id,
    name: pick(b?.name, m.name, t.name) ?? t.name,
    enabled: pick(b?.enabled, m.enabled, t.enabled) ?? t.enabled,
    departments: mergeMembers(b?.departments ?? [], departmentsOf(mine, m), departmentsOf(theirs, t)),
    types: pick(b?.types, m.types, t.types) ?? t.types, // whole: none of them means every type
    out: mergeMembers(b?.out ?? [], m.out, t.out),
  };
}

/** Merge two sets member by member, in their order. */
function mergeMembers<T>(base: readonly T[], mine: readonly T[], theirs: readonly T[]): T[] {
  return [...new Set([...theirs, ...mine])].filter((member) => pick(base.includes(member), mine.includes(member), theirs.includes(member)));
}

/**
 * `items` in the user's order: `mine` when that reordered what both have,
 * else `theirs`. An item only the other side has goes after the one it
 * followed there.
 */
function ordered<T extends { id: string }>(base: readonly T[], mine: readonly T[], theirs: readonly T[], items: ReadonlyMap<string, T>): T[] {
  const [b, m, t] = [base, mine, theirs].map((side) => side.map((item) => item.id)) as [string[], string[], string[]];
  const reordered = !same(b.filter((id) => m.includes(id)), m.filter((id) => b.includes(id)));
  const [first, second] = reordered ? [m, t] : [t, m];
  const order = [...first];
  second.forEach((id, index) => {
    if (order.includes(id)) return;
    const before = second.slice(0, index).findLast((other) => order.includes(other));
    order.splice(before === undefined ? 0 : order.indexOf(before) + 1, 0, id);
  });
  return order.flatMap((id) => items.get(id) ?? []);
}
