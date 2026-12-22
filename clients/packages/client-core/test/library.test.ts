// The library model (#255): what each edit does to departments and to what
// the scan lists play, the first library, storage, and the scanner's use
// of it. Synthetic talkgroups only.

import assert from "node:assert/strict";
import { test } from "node:test";

import type { Event, TalkgroupInfo } from "@trunker/protocol";

import {
  exportLibrary,
  importLibrary,
  LIBRARY_PREFIX,
  MemoryStorage,
  OTHER_DEPARTMENT,
  Scanner,
  addCategories,
  addDepartment,
  addList,
  canRemoveDepartment,
  copyList,
  defaultSettings,
  departmentOf,
  emptyLibrary,
  firstLibrary,
  listPlays,
  loadLibrary,
  mergeDepartment,
  moveTalkgroups,
  parseLibrary,
  removeDepartment,
  removeList,
  reorderDepartment,
  reorderList,
  saveLibrary,
  splitDepartment,
  updateDepartment,
  updateList,
} from "../src/index.ts";
import type { Library } from "../src/index.ts";

const entry = (talkgroup: number, alpha_tag: string, category: string, tag = ""): TalkgroupInfo => ({ talkgroup, alpha_tag, description: "", tag, category, mode: "D" });

const TABLE = [
  entry(101, "Dispatch A", "Regional Fire", "Fire Dispatch"),
  entry(102, "Tac A", "Regional Fire", "Fire-Tac"),
  entry(103, "Dispatch B", "Regional Fire", "Fire Dispatch"),
  entry(201, "Sheriff 1", "Sheriff", "Law Dispatch"),
  entry(301, "Hospital 1", "Hospitals"),
];
const INFO = new Map(TABLE.map((info) => [info.talkgroup, info]));

/** What list `id` plays, 999 standing for a talkgroup not in the table. */
function plays(library: Library, id: string): number[] {
  const list = library.lists.find((other) => other.id === id);
  assert.ok(list);
  return [...INFO.keys(), 999].filter((talkgroup) => listPlays(library, list, talkgroup, INFO.get(talkgroup)));
}

const members = (library: Library, id: string) => [...INFO.keys()].filter((talkgroup) => departmentOf(library, talkgroup, INFO.get(talkgroup)) === id);

/** A library over TABLE with one list, on, of `departments`. */
function withList(departments: string[]): { library: Library; id: string } {
  const { library, id } = addList(addCategories(emptyLibrary(), TABLE), "Local");
  return { library: updateList(library, id, { departments, enabled: true }), id };
}

test("the first library plays what played before: everything, or the departments left ticked", () => {
  const all = firstLibrary(TABLE, []);
  assert.deepEqual(all.departments.map((department) => department.name), ["Hospitals", "Regional Fire", "Sheriff"]);
  assert.equal(all.everything, true);
  assert.deepEqual(all.lists, []);

  const some = firstLibrary(TABLE, ["Hospitals", OTHER_DEPARTMENT]);
  assert.equal(some.everything, false);
  assert.equal(some.lists[0]?.enabled, true);
  assert.deepEqual(plays(some, some.lists[0]!.id), [101, 102, 103, 201]);
  const other = firstLibrary(TABLE, ["Regional Fire"]);
  assert.deepEqual(plays(other, other.lists[0]!.id), [201, 301, 999], "Other was left ticked");
});

test("a list is departments, narrowed by type only when one is picked, minus the unticked", () => {
  const { library, id } = withList(["Regional Fire", "Hospitals"]);
  assert.deepEqual(plays(library, id), [101, 102, 103, 301], "no type picked: every type, even none");
  assert.deepEqual(plays(updateList(library, id, { types: ["Fire Dispatch"] }), id), [101, 103]);
  assert.deepEqual(plays(updateList(library, id, { out: [103] }), id), [101, 102, 301]);
});

test("split: the new department joins the lists that used the original, after it", () => {
  const { library, id } = withList(["Regional Fire"]);
  const before = plays(library, id);
  const { library: split, id: city } = splitDepartment(library, "Regional Fire", [103], "City Fire");
  assert.deepEqual(split.departments.map((department) => department.name), ["Hospitals", "Regional Fire", "City Fire", "Sheriff"]);
  assert.deepEqual(members(split, city), [103]);
  assert.deepEqual(members(split, "Regional Fire"), [101, 102]);
  assert.deepEqual(plays(split, id), before, "nothing goes quiet");
  const without = updateList(split, id, { departments: ["Regional Fire"] });
  assert.deepEqual(plays(without, id), [101, 102], "and the city can now be left out");
  assert.deepEqual(library.moved, {}, "the original is untouched");
});

test("move: lists follow the department; an unknown target changes nothing", () => {
  const { library, id } = withList(["Sheriff"]);
  assert.deepEqual(plays(moveTalkgroups(library, [101, 999], "Sheriff"), id), [101, 201, 999]);
  assert.equal(moveTalkgroups(library, [101], "nowhere"), library);
});

test("merge: talkgroups, later ones of the category too, and lists go to the other", () => {
  const { library, id } = withList(["Regional Fire", "Sheriff"]);
  const split = splitDepartment(library, "Regional Fire", [103], "City Fire");
  const merged = mergeDepartment(split.library, "Regional Fire", "Sheriff");
  assert.deepEqual(members(merged, "Sheriff"), [101, 102, 201]);
  assert.equal(departmentOf(merged, 104, entry(104, "New", "Regional Fire")), "Sheriff");
  assert.deepEqual(merged.lists[0]?.departments, ["Sheriff", split.id], "named once");
  assert.deepEqual(plays(merged, id), [101, 102, 103, 201]);
  const back = mergeDepartment(merged, split.id, "Sheriff");
  assert.deepEqual(back.moved, { 103: "Sheriff" });
  assert.equal(mergeDepartment(merged, "Sheriff", "Sheriff"), merged);
  assert.equal(addCategories(merged, TABLE), merged, "a merged category does not come back");
});

test("remove: only a department nothing can be in; it leaves the lists", () => {
  const added = addDepartment(withList([]).library, "Empty");
  const used = updateList(added.library, added.library.lists[0]!.id, { departments: [added.id, "Sheriff"] });
  assert.equal(canRemoveDepartment(used, "Sheriff"), false);
  assert.equal(removeDepartment(used, "Sheriff"), used);
  const removed = removeDepartment(used, added.id);
  assert.deepEqual(removed.lists[0]?.departments, ["Sheriff"]);
  const filled = moveTalkgroups(used, [101], added.id);
  assert.equal(removeDepartment(filled, added.id), filled);
});

test("rename, reorder, copy and remove", () => {
  const { library, id } = withList(["Sheriff"]);
  assert.equal(updateDepartment(library, "Sheriff", { name: "County Sheriff" }).departments[2]?.name, "County Sheriff");
  assert.deepEqual(reorderDepartment(library, "Sheriff", -1).departments.map((department) => department.id), ["Hospitals", "Sheriff", "Regional Fire"]);
  assert.deepEqual(reorderDepartment(library, "Hospitals", -1).departments, library.departments, "already first");
  const { library: copied, id: copy } = copyList(library, id);
  assert.notEqual(copy, id);
  assert.deepEqual(copied.lists.map(({ name, enabled }) => [name, enabled]), [["Local", true], ["Local (copy)", false]]);
  assert.deepEqual(plays(copied, copy), plays(copied, id));
  assert.deepEqual(reorderList(copied, copy, -1).lists.map((list) => list.id), [copy, id]);
  assert.deepEqual(removeList(copied, id).lists.map((list) => list.id), [copy]);
});

test("a new category gets a department in no list", () => {
  const { library, id } = withList(["Sheriff"]);
  const next = addCategories(library, [...TABLE, entry(401, "Transit 1", "Transit")]);
  assert.equal(next.departments.at(-1)?.name, "Transit");
  assert.deepEqual(plays(next, id), plays(library, id));
});

test("storage: round trip per system, garbage tolerated, ids never reused", () => {
  const storage = new MemoryStorage();
  const { library } = splitDepartment(withList(["Regional Fire"]).library, "Regional Fire", [103], "City Fire");
  assert.equal(saveLibrary(storage, "Synthetic", library), true);
  assert.deepEqual(loadLibrary(storage, "Synthetic"), library);
  assert.equal(loadLibrary(storage, "Elsewhere"), null);
  assert.equal(LIBRARY_PREFIX, "trunker.library.v1.");
  for (const text of [null, "nope", "null", "[]", JSON.stringify({ version: 2 })]) assert.equal(parseLibrary(text), null, String(text));
  const odd = parseLibrary(JSON.stringify({ version: 1, departments: [{ id: "#7", name: "A", service: "magic" }, 3], moved: { 5: "gone", 6: "#7" }, lists: [{ id: "#9", name: "L", out: ["x", 4] }, {}], nextId: 2 }));
  assert.deepEqual(odd, {
    version: 1, departments: [{ id: "#7", name: "A", categories: [], service: null }], moved: { 6: "#7" },
    lists: [{ id: "#9", name: "L", enabled: false, departments: [], types: [], out: [4] }], everything: false, nextId: 10,
  });
});

test("the scanner plays the union of the lists that are on, less Never listen", () => {
  const T0 = Date.UTC(2026, 0, 15, 12);
  const scanner = new Scanner({ ...defaultSettings(), delaySeconds: 0 });
  scanner.setTalkgroups(TABLE);
  const start = (call_id: number, talkgroup: number) =>
    scanner.handleEvent({ type: "call_start", call_id, system: "S", talkgroup, source: null, frequency_hz: 1, slot: null, timestamp_ms: T0 } as Event, T0);
  const { library, id: local } = withList(["Sheriff"]);
  const { library: both, id: wide } = addList(library, "Wide");
  scanner.changeLibrary(() => ({ ...updateList(both, wide, { departments: ["Regional Fire"] }), everything: false }), T0);
  start(1, 101);
  assert.equal(scanner.currentId, null, "Wide is off");
  scanner.setListEnabled(wide, true, T0);
  assert.equal(scanner.currentId, 1);
  assert.equal(scanner.listPlaying(101)?.name, "Wide");
  assert.equal(scanner.listPlaying(201)?.id, local, "and Local still plays");
  start(2, 999);
  scanner.setListEnabled(wide, false, T0);
  assert.equal(scanner.currentId, null, "999 is in no list");
  scanner.setEverything(true, T0);
  assert.equal(scanner.currentId, 1);
  scanner.avoid(101, "always", T0);
  assert.equal(scanner.currentId, 2, "Never listen holds under Everything");
  scanner.setListEnabled(wide, false, T0);
  assert.equal(scanner.library.everything, true, "turning a list off leaves Everything on");
  scanner.setListEnabled(wide, true, T0);
  assert.equal(scanner.library.everything, false, "turning one on takes over from it");
  assert.equal(scanner.currentId, null);
});

test("a hold on a department ends when that department is merged away", () => {
  const T0 = Date.UTC(2026, 0, 15, 12);
  const scanner = new Scanner({ ...defaultSettings(), delaySeconds: 0 });
  scanner.setTalkgroups(TABLE);
  scanner.handleEvent({ type: "call_start", call_id: 1, system: "S", talkgroup: 101, source: null, frequency_hz: 1, slot: null, timestamp_ms: T0 } as Event, T0);
  assert.ok(scanner.setMode("dept", T0));
  scanner.changeLibrary((library) => updateDepartment(library, "Regional Fire", { name: "Metro" }), T0);
  assert.equal(scanner.holdDeptName(), "Metro", "a rename keeps it");
  scanner.changeLibrary((library) => mergeDepartment(library, "Regional Fire", "Sheriff"), T0);
  assert.equal(scanner.mode, "scan");
});

test("another system starts without the last one's hold and table", () => {
  const scanner = new Scanner();
  scanner.setTalkgroups(TABLE);
  scanner.lastTalkgroups = [101];
  assert.ok(scanner.setMode("dept", 0));
  scanner.setSystemLibrary(null);
  assert.equal(scanner.mode, "scan");
  assert.equal(scanner.talkgroups.size, 0);
  assert.equal(scanner.libraryReady, false);
});

test("an exported library imports again, for its own system only", () => {
  const { library } = addList(firstLibrary(TABLE, []), "Local");
  assert.deepEqual(importLibrary(exportLibrary("Synthetic", library), "Synthetic"), { library });
  const copied = JSON.stringify({ [`${LIBRARY_PREFIX}Synthetic`]: JSON.stringify(library) });
  assert.deepEqual(importLibrary(copied, "Synthetic"), { library }, "a copy of the storage entry");
  assert.match((importLibrary(copied, "Other") as { problem: string }).problem, /for Synthetic.*on Other/);
  for (const bad of ["", "nonsense", "null", "[]", "{}", '{"system":"Synthetic"}', `{"${LIBRARY_PREFIX}Synthetic":7}`]) {
    assert.ok("problem" in importLibrary(bad, "Synthetic"), bad);
  }
});
