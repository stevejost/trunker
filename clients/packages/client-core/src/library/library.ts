// The user's library (#255): departments (who talks) and scan lists (what
// the user wants to hear). It is an overlay on the talkgroup table, keyed
// by talkgroup number: it holds only what the user changed, so a new table
// keeps the user's work. Every operation is a pure function from one
// library to the next. Never listen is not here: it is an avoid with no
// end (settings.ts), which every list obeys.

import type { TalkgroupInfo } from "@trunker/protocol";

/**
 * The department of talkgroups that have none: not in the table, or in it
 * without a category. It always exists, and cannot be edited.
 */
export const OTHER_DEPARTMENT = "Other";

/** The stored format's version. */
export const LIBRARY_VERSION = 1;

/** The kind of service a department is, for its colour and badge. */
export type DepartmentService = "law" | "fire" | "ems" | "other";
export const DEPARTMENT_SERVICES: readonly DepartmentService[] = ["law", "fire", "ems", "other"];

/** Who talks: starts as one category of the talkgroup table. */
export type Department = {
  /** Never changes and is never shown: the category it started from, or "#n". */
  id: string;
  name: string;
  /** The table categories whose talkgroups are here unless moved; several after a merge, none after a split. */
  categories: string[];
  /** Set by the user; null follows each talkgroup's type. */
  service: DepartmentService | null;
};

/** What the user wants to hear: departments, narrowed to types, minus talkgroups unticked by hand. */
export type ScanList = {
  id: string;
  name: string;
  enabled: boolean;
  /** Department ids. */
  departments: string[];
  /** Talkgroup types (the table's Tag); empty means every type. */
  types: string[];
  /** Talkgroups left out of this list. */
  out: number[];
};

/** Everything the user arranged for one system. */
export type Library = {
  version: typeof LIBRARY_VERSION;
  /** In the user's order. */
  departments: Department[];
  /** Department id by talkgroup, for talkgroups the user moved. */
  moved: Record<string, string>;
  /** In the user's order. */
  lists: ScanList[];
  /** The Everything list: every call, talkgroups without a department included. */
  everything: boolean;
  /** Numbers the ids of departments and lists the user makes. */
  nextId: number;
};

/** A library with nothing arranged, which plays everything. */
export function emptyLibrary(): Library {
  return { version: LIBRARY_VERSION, departments: [], moved: {}, lists: [], everything: true, nextId: 1 };
}

const categoryOf = (info: TalkgroupInfo | undefined): string => info?.category.trim() ?? "";

/** A talkgroup's type: its Tag in the table, or empty. */
export const typeOf = (info: TalkgroupInfo | undefined): string => info?.tag.trim() ?? "";

/** The department id of a talkgroup: where the user moved it, else its category's, else Other. */
export function departmentOf(library: Library, talkgroup: number, info: TalkgroupInfo | undefined): string {
  const moved = library.moved[talkgroup];
  if (moved !== undefined) return moved;
  const category = categoryOf(info);
  if (category === "") return OTHER_DEPARTMENT;
  return library.departments.find((department) => department.categories.includes(category))?.id ?? OTHER_DEPARTMENT;
}

/** The name of a department. */
export function departmentName(library: Library, id: string): string {
  return library.departments.find((department) => department.id === id)?.name ?? OTHER_DEPARTMENT;
}

/** Whether `list` covers a talkgroup, before its unticked talkgroups are left out. */
export function listMatches(library: Library, list: ScanList, talkgroup: number, info: TalkgroupInfo | undefined): boolean {
  if (!list.departments.includes(departmentOf(library, talkgroup, info))) return false;
  return list.types.length === 0 || list.types.includes(typeOf(info));
}

/** Whether `list` plays a talkgroup. */
export function listPlays(library: Library, list: ScanList, talkgroup: number, info: TalkgroupInfo | undefined): boolean {
  return !list.out.includes(talkgroup) && listMatches(library, list, talkgroup, info);
}

/**
 * Add a department for each category of `table` that has none, in name
 * order. Returns `library` itself when there is nothing to add. A new
 * department is in no scan list: only Everything plays it until the user
 * places it.
 */
export function addCategories(library: Library, table: Iterable<TalkgroupInfo>): Library {
  return addCategoryNames(library, Array.from(table, categoryOf));
}

/** `addCategories` for the categories' names. */
export function addCategoryNames(library: Library, categories: readonly string[]): Library {
  const known = new Set(["", OTHER_DEPARTMENT, ...library.departments.flatMap((department) => department.categories)]);
  const fresh = [...new Set(categories)].filter((category) => !known.has(category));
  if (fresh.length === 0) return library;
  const added = fresh.sort((a, b) => a.localeCompare(b)).map(automaticDepartment);
  return { ...library, departments: [...library.departments, ...added] };
}

/** The department a category gets by itself. */
export function automaticDepartment(category: string): Department {
  return { id: category, name: category, categories: [category], service: null };
}

/**
 * The first library of a system: a department per category, playing what
 * the scanner played before there was a library. `unticked` are the
 * departments the user had turned off; with none, everything plays.
 */
export function firstLibrary(table: Iterable<TalkgroupInfo>, unticked: readonly string[]): Library {
  const library = addCategories(emptyLibrary(), table);
  if (unticked.length === 0) return library;
  const on = [...library.departments.map((department) => department.id), OTHER_DEPARTMENT].filter((id) => !unticked.includes(id));
  const { library: made, id } = addList(library, "My scan list");
  return { ...updateList(made, id, { departments: on, enabled: true }), everything: false };
}

// Scan lists

/** Add an empty scan list, off until the user turns it on. */
export function addList(library: Library, name: string): { library: Library; id: string } {
  const id = `#${library.nextId}`;
  const list: ScanList = { id, name, enabled: false, departments: [], types: [], out: [] };
  return { library: { ...library, lists: [...library.lists, list], nextId: library.nextId + 1 }, id };
}

/** Add a copy of a scan list after it, off: the start of a wider or narrower one. */
export function copyList(library: Library, from: string): { library: Library; id: string } {
  const at = library.lists.findIndex((list) => list.id === from);
  const source = library.lists[at];
  if (source === undefined) return { library, id: from };
  const id = `#${library.nextId}`;
  const lists = library.lists.toSpliced(at + 1, 0, { ...source, id, name: `${source.name} (copy)`, enabled: false });
  return { library: { ...library, lists, nextId: library.nextId + 1 }, id };
}

/**
 * Move talkgroups out of a scan list into a new one, placed after it: the
 * same types and on or off as the original, which leaves them out.
 * `covered` is everything the original covers, with its department.
 */
export function splitList(library: Library, from: string, talkgroups: readonly number[], covered: readonly { talkgroup: number; department: string }[], name: string): { library: Library; id: string } {
  const copied = copyList(library, from);
  const source = library.lists.find((list) => list.id === from);
  if (source === undefined || talkgroups.length === 0) return { library, id: from };
  const taken = new Set(talkgroups);
  const used = new Set(covered.filter((row) => taken.has(row.talkgroup)).map((row) => row.department));
  const departments = source.departments.filter((id) => used.has(id));
  const out = covered.filter((row) => used.has(row.department) && !taken.has(row.talkgroup)).map((row) => row.talkgroup);
  const made = updateList(copied.library, copied.id, { name, enabled: source.enabled, departments, out });
  return { library: updateList(made, from, { out: [...new Set([...source.out, ...talkgroups])] }), id: copied.id };
}

export function updateList(library: Library, id: string, change: Partial<Omit<ScanList, "id">>): Library {
  return { ...library, lists: library.lists.map((list) => (list.id === id ? { ...list, ...change } : list)) };
}

export function removeList(library: Library, id: string): Library {
  return { ...library, lists: library.lists.filter((list) => list.id !== id) };
}

/** Move a scan list up (-1) or down (1) in the user's order. */
export function reorderList(library: Library, id: string, by: -1 | 1): Library {
  return { ...library, lists: reordered(library.lists, id, by) };
}

/** Turn a scan list on or off; on, it takes over from Everything. */
export function enableList(library: Library, id: string, enabled: boolean): Library {
  return { ...updateList(library, id, { enabled }), everything: library.everything && !enabled };
}

// Departments

/** Add a department with no talkgroups. */
export function addDepartment(library: Library, name: string): { library: Library; id: string } {
  const id = `#${library.nextId}`;
  const department: Department = { id, name, categories: [], service: null };
  return { library: { ...library, departments: [...library.departments, department], nextId: library.nextId + 1 }, id };
}

export function updateDepartment(library: Library, id: string, change: Partial<Pick<Department, "name" | "service">>): Library {
  return { ...library, departments: library.departments.map((department) => (department.id === id ? { ...department, ...change } : department)) };
}

/** Move a department up (-1) or down (1) in the user's order. */
export function reorderDepartment(library: Library, id: string, by: -1 | 1): Library {
  return { ...library, departments: reordered(library.departments, id, by) };
}

/** Move talkgroups to another department. Scan lists follow the department. */
export function moveTalkgroups(library: Library, talkgroups: readonly number[], to: string): Library {
  if (!library.departments.some((department) => department.id === to)) return library;
  const moved = { ...library.moved };
  for (const talkgroup of talkgroups) moved[talkgroup] = to;
  return { ...library, moved };
}

/**
 * Split talkgroups off into a new department, placed after the one they
 * leave. It joins every scan list that used the original, so nothing the
 * user listens to goes quiet.
 */
export function splitDepartment(library: Library, from: string, talkgroups: readonly number[], name: string): { library: Library; id: string } {
  const added = addDepartment(library, name);
  const at = library.departments.findIndex((department) => department.id === from);
  const service = library.departments[at]?.service ?? null;
  const department: Department = { id: added.id, name, categories: [], service };
  const split: Library = {
    ...added.library,
    departments: library.departments.toSpliced(at < 0 ? library.departments.length : at + 1, 0, department),
    lists: library.lists.map((list) => (list.departments.includes(from) ? { ...list, departments: [...list.departments, added.id] } : list)),
  };
  return { library: moveTalkgroups(split, talkgroups, added.id), id: added.id };
}

/**
 * Merge a department into another: its talkgroups and categories go there,
 * and every scan list that used it uses the other instead.
 */
export function mergeDepartment(library: Library, from: string, into: string): Library {
  const source = library.departments.find((department) => department.id === from);
  if (source === undefined || from === into || !library.departments.some((department) => department.id === into)) return library;
  return {
    ...library,
    departments: library.departments
      .filter((department) => department.id !== from)
      .map((department) => (department.id === into ? { ...department, categories: [...department.categories, ...source.categories] } : department)),
    moved: Object.fromEntries(Object.entries(library.moved).map(([talkgroup, id]) => [talkgroup, id === from ? into : id])),
    lists: library.lists.map((list) =>
      list.departments.includes(from) ? { ...list, departments: [...new Set(list.departments.map((id) => (id === from ? into : id)))] } : list,
    ),
  };
}

/** Whether a department can be removed: it has no category, and no talkgroup was moved into it. Others are merged. */
export function canRemoveDepartment(library: Library, id: string): boolean {
  const department = library.departments.find((other) => other.id === id);
  return department !== undefined && department.categories.length === 0 && !Object.values(library.moved).includes(id);
}

/** Remove an empty department; `library` itself when it cannot be. */
export function removeDepartment(library: Library, id: string): Library {
  if (!canRemoveDepartment(library, id)) return library;
  return {
    ...library,
    departments: library.departments.filter((department) => department.id !== id),
    lists: library.lists.map((list) => ({ ...list, departments: list.departments.filter((other) => other !== id) })),
  };
}

function reordered<T extends { id: string }>(items: readonly T[], id: string, by: -1 | 1): T[] {
  const out = [...items];
  const from = out.findIndex((item) => item.id === id);
  const other = out[from + by];
  const item = out[from];
  if (item === undefined || other === undefined) return out;
  out[from] = other;
  out[from + by] = item;
  return out;
}
