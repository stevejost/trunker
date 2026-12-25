// The Library screen's view (#255): its talkgroup rows, the filter, and
// what a scan list says it plays. No React and no DOM.

import { departmentOf, typeOf } from "@trunker/client-core";
import type { Library, ProfileStatus, ScanList, Scanner } from "@trunker/client-core";
import type { UserInfo } from "@trunker/protocol";

import { isNever } from "../scanner/view.ts";
import type { LibraryDraft } from "./draft.ts";

/** What the Library's middle column edits. */
export type Picked = { kind: "everything" } | { kind: "list" | "department"; id: string };

/** Where the library is saved, and what keeps edits from being saved, or null. `here` is what the app runs in. */
export function backupText(status: ProfileStatus, here = "browser"): { about: string; problem: string | null } {
  if (status.state === "device") {
    return { about: `Your library is saved in this ${here} only. Export it to keep a copy or move it to another device. Never listen is not included.`, problem: null };
  }
  const about = "Your library, priorities, avoids and times are saved to your account, for every device you sign in on. Export the library to keep a copy; Never listen is not in the file.";
  switch (status.state) {
    case "loading":
      return { about, problem: `Your account has not answered yet. Changes are kept in this ${here} until it does.` };
    case "unsaved":
      return { about, problem: "Changes are not saved to your account yet." };
    case "failed":
      return { about, problem: `Changes could not be saved to your account: ${status.reason}.` };
    case "saved":
      return { about, problem: null };
  }
}

/** A talkgroup as the Library lists it. */
export type TalkgroupRow = {
  talkgroup: number;
  name: string;
  description: string;
  /** Its department's id. */
  department: string;
  /** Its type, or empty. */
  type: string;
  never: boolean;
};

/** What to call another user: the name an admin gave them, or the end of their id, as the sign-in provider lists it. */
export function userLabel({ user, name }: UserInfo): string {
  return name ?? `Unnamed (…${user.slice(-6)})`;
}

/** Every talkgroup of the table, and any other the user placed, by number; with the edits of `draft`, if any. */
export function talkgroupRows(scanner: Scanner, draft: Pick<LibraryDraft, "library" | "never"> | null = null): TalkgroupRow[] {
  const library = draft?.library ?? scanner.library;
  const numbers = new Set([...scanner.talkgroups.keys(), ...Object.keys(library.moved).map(Number)]);
  return [...numbers]
    .sort((a, b) => a - b)
    .map((talkgroup) => {
      const info = scanner.talkgroups.get(talkgroup);
      return {
        talkgroup,
        name: scanner.label(talkgroup),
        description: info?.description.trim() ?? "",
        department: departmentOf(library, talkgroup, info),
        type: typeOf(info),
        never: draft?.never.get(talkgroup) ?? isNever(scanner, talkgroup),
      };
    });
}

/** Shortest term looked up in descriptions, whose small words would match everything. */
const MIN_DESCRIPTION_TERM = 3;

/**
 * The rows matching every word of `text`, each the start of a word of the
 * name, number or type: "tac b" finds "FD TAC B7" and not "FD TAC A6".
 * Longer words are looked up in the description too.
 */
export function filterRows(rows: readonly TalkgroupRow[], text: string): TalkgroupRow[] {
  const terms = words(text);
  return rows.filter((row) => {
    const short = words(`${row.name} ${row.talkgroup} ${row.type}`);
    const long = words(row.description);
    const starts = (list: string[], term: string) => list.some((word) => word.startsWith(term));
    return terms.every((term) => starts(short, term) || (term.length >= MIN_DESCRIPTION_TERM && starts(long, term)));
  });
}

const words = (text: string): string[] => text.toLowerCase().split(/[^\p{L}\p{N}]+/u).filter((word) => word !== "");

/** The types the table uses, in name order; empty when it gives none. */
export function tableTypes(rows: readonly TalkgroupRow[]): string[] {
  return [...new Set(rows.map((row) => row.type).filter((type) => type !== ""))].sort((a, b) => a.localeCompare(b));
}

/** The rows a list covers, its unticked and Never listen talkgroups included, in department order. */
export function listRows(library: Library, list: ScanList, rows: readonly TalkgroupRow[]): TalkgroupRow[] {
  const order = new Map(library.departments.map((department, index) => [department.id, index]));
  return rows
    .filter((row) => list.departments.includes(row.department) && (list.types.length === 0 || list.types.includes(row.type)))
    .sort((a, b) => (order.get(a.department) ?? order.size) - (order.get(b.department) ?? order.size) || a.talkgroup - b.talkgroup);
}

/** "Plays 118 talkgroups from 2 departments, leaving out 3 you unticked." */
export function listSentence(list: ScanList, matched: readonly TalkgroupRow[]): string {
  if (list.departments.length === 0) return "Pick the departments you want to hear.";
  const out = matched.filter((row) => list.out.includes(row.talkgroup)).length;
  const never = matched.filter((row) => row.never && !list.out.includes(row.talkgroup)).length;
  const left = [out > 0 ? `${out} you unticked` : "", never > 0 ? `${never} on Never listen` : ""].filter((part) => part !== "");
  const plays = matched.length - out - never;
  return `Plays ${count(plays, "talkgroup")} from ${count(list.departments.length, "department")}${left.length > 0 ? `, leaving out ${left.join(" and ")}` : ""}.`;
}

/** "1 talkgroup", "3 talkgroups". */
export function count(number: number, noun: string): string {
  return `${number} ${noun}${number === 1 ? "" : "s"}`;
}

/** `items` with `item` added, or removed when it is there. */
export function toggled<T>(items: readonly T[], item: T): T[] {
  return items.includes(item) ? items.filter((other) => other !== item) : [...items, item];
}

/** `numbers` with the talkgroups of `rows` added (`on`) or removed: Select all and Select none. */
export function withRows(numbers: Iterable<number>, rows: readonly TalkgroupRow[], on: boolean): number[] {
  const next = new Set(numbers);
  for (const { talkgroup } of rows) {
    if (on) next.add(talkgroup);
    else next.delete(talkgroup);
  }
  return [...next];
}

/** What Select all and Select none are called: with a filter they act on what it shows. */
export function selectLabels(shown: number, filter: string): { all: string; none: string } {
  if (filter.trim() === "") return { all: "Select all", none: "Select none" };
  return { all: `Select ${shown} shown`, none: `Unselect ${shown} shown` };
}
