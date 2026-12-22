// The three-way merge of a user's settings (#260), item by item.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  OTHER_DEPARTMENT, addDepartment, addList, departmentOf, firstLibrary, listPlays, mergeDepartment, mergeSettings, moveTalkgroups,
  removeDepartment, removeList, reorderDepartment, reorderList, sameSettings, splitDepartment, untouchedSettings, updateDepartment, updateList,
} from "../src/index.ts";
import type { Library, SystemSettings } from "../src/index.ts";

import { T0, TABLE } from "./profile-rig.ts";

const info = (talkgroup: number) => TABLE.find((entry) => entry.talkgroup === talkgroup);

/** Two lists on the table's departments: Local (#1: Sheriff) and Wide (#2: Fire, Sheriff). */
const BASE: Library = (() => {
  const local = addList(firstLibrary(TABLE, []), "Local");
  const wide = addList(updateList(local.library, local.id, { departments: ["Sheriff"] }), "Wide");
  return updateList(wide.library, wide.id, { departments: ["Fire", "Sheriff"] });
})();

const settings = (library: Library, change: Partial<SystemSettings> = {}): SystemSettings => ({ ...untouchedSettings(), library, ...change });

function merge(mine: (library: Library) => Library, theirs: (library: Library) => Library, base = BASE) {
  const merged = mergeSettings(settings(base), settings(mine(base)), settings(theirs(base)), T0);
  return { library: merged.settings.library, renumbered: merged.renumbered };
}

const listNames = (library: Library) => library.lists.map((list) => list.name);
const departmentNames = (library: Library) => library.departments.map((department) => department.name);
const place = (library: Library, talkgroup: number) => departmentOf(library, talkgroup, info(talkgroup));
const plays = (library: Library, name: string) => {
  const list = library.lists.find((other) => other.name === name);
  assert.ok(list, name);
  return TABLE.map((entry) => entry.talkgroup).filter((talkgroup) => listPlays(library, list, talkgroup, info(talkgroup)));
};

describe("merging settings", () => {
  it("takes the side that changed when the other did not", () => {
    const edit = (library: Library) => splitDepartment(library, "Fire", [102], "City Fire").library;
    assert.deepEqual(merge(edit, (library) => library).library, edit(BASE));
    assert.deepEqual(merge((library) => library, edit).library, edit(BASE));
  });

  it("keeps priorities, avoids and times changed on either side", () => {
    const base = settings(BASE, { priorities: { 101: 1, 102: 1 }, avoids: { 201: null } });
    const mine = { ...base, priorities: { 101: 2, 102: 1 } as const, avoids: {}, delaySeconds: 7 };
    const theirs = { ...base, priorities: { 101: 1, 301: 2 } as const, avoids: { 201: null, 202: T0 + 1000 }, continueSeconds: 9 };
    const merged = mergeSettings(base, mine, theirs, T0).settings;
    assert.deepEqual(merged.priorities, { 101: 2, 301: 2 });
    assert.deepEqual(merged.avoids, { 202: T0 + 1000 });
    assert.deepEqual([merged.delaySeconds, merged.continueSeconds], [7, 9]);
  });

  it("changed on both sides: the unsaved edit wins, and a deletion loses to an edit", () => {
    const base = settings(BASE, { priorities: { 101: 1, 102: 1, 201: 1 } });
    const mine = { ...base, priorities: { 101: 2, 201: 2 } as const, avoids: { 301: null } };
    const theirs = { ...base, priorities: { 102: 2 } as const, avoids: { 301: T0 + 1000 } };
    const merged = mergeSettings(base, mine, theirs, T0).settings;
    assert.deepEqual(merged.priorities, { 101: 2, 102: 2, 201: 2 });
    assert.deepEqual(merged.avoids, { 301: null });
    const rename = (name: string) => (library: Library) => updateList(library, "#1", { name });
    assert.deepEqual(listNames(merge(rename("Mine"), rename("Theirs")).library), ["Mine", "Wide"]);
    const remove = (library: Library) => removeList(library, "#1");
    assert.deepEqual(listNames(merge(remove, rename("Theirs")).library), ["Theirs", "Wide"]);
    assert.deepEqual(listNames(merge(rename("Mine"), remove).library), ["Mine", "Wide"]);
    assert.deepEqual(listNames(merge(remove, remove).library), ["Wide"]);
  });

  it("an avoid that ran out is no edit and no deletion", () => {
    const base = settings(BASE, { avoids: { 101: T0 - 1, 102: T0 - 1 } });
    const extended = { ...base, avoids: { 101: T0 + 5000, 102: T0 - 1 } };
    assert.deepEqual(mergeSettings(base, settings(BASE), extended, T0).settings.avoids, { 101: T0 + 5000 });
  });

  it("merges the fields of one list, and its members one by one", () => {
    const { library } = merge(
      (before) => updateList(before, "#1", { name: "Home", departments: ["Sheriff", "Fire"], out: [201] }),
      (before) => updateList(before, "#1", { enabled: true, departments: ["Sheriff", "Transit"], out: [202], types: ["Law"] }),
    );
    const [list] = library.lists;
    assert.deepEqual({ ...list, departments: list?.departments.toSorted(), out: list?.out.toSorted() }, { id: "#1", name: "Home", enabled: true, departments: ["Fire", "Sheriff", "Transit"], types: ["Law"], out: [201, 202] });
  });

  it("gives this device's new ids new numbers everywhere when they are taken", () => {
    const { library, renumbered } = merge(
      (before) => updateList(addList(splitDepartment(before, "Fire", [101], "Mine").library, "My list").library, "#4", { departments: ["#3"] }),
      (before) => updateList(addList(splitDepartment(before, "Fire", [102], "Theirs").library, "Their list").library, "#4", { departments: ["#3"] }),
    );
    assert.deepEqual([...renumbered], [["#3", "#5"], ["#4", "#6"]]);
    assert.equal(library.nextId, 7);
    assert.deepEqual([place(library, 101), place(library, 102)], ["#5", "#3"]);
    assert.deepEqual([plays(library, "My list"), plays(library, "Their list")], [[101], [102]]);
    assert.deepEqual(plays(library, "Wide"), [101, 102, 201, 202], "both splits stay in the list they came from");
  });

  it("does not reuse the id of something made and deleted elsewhere", () => {
    const { library } = merge(
      (before) => addList(before, "Mine").library,
      (before) => { const made = addList(before, "Gone"); return removeList(made.library, made.id); },
    );
    assert.deepEqual(library.lists.map((list) => list.id), ["#1", "#2", "#4"]);
  });

  it("keeps the order one side chose, and puts the other's additions where they were", () => {
    const { library } = merge(
      (before) => reorderDepartment(reorderList(before, "#2", -1), "Transit", -1),
      (before) => splitDepartment(addList(before, "New").library, "Fire", [102], "City Fire").library,
    );
    assert.deepEqual(listNames(library), ["Wide", "New", "Local"]);
    assert.deepEqual(departmentNames(library), ["Fire", "City Fire", "Transit", "Sheriff"]);
  });

  describe("a department merged away on one side", () => {
    const away = (library: Library) => mergeDepartment(library, "Fire", "Sheriff");
    for (const [name, both] of [
      ["here", (other: (library: Library) => Library) => merge(away, other).library],
      ["elsewhere", (other: (library: Library) => Library) => merge(other, away).library],
    ] as const) {
      it(`${name}: what the other placed in it goes along`, () => {
        const library = both((before) => {
          const made = addList(moveTalkgroups(before, [301], "Fire"), "New");
          return updateList(made.library, made.id, { departments: ["Fire"] });
        });
        assert.equal(place(library, 301), "Sheriff");
        assert.deepEqual(departmentNames(library), ["Sheriff", "Transit"]);
        assert.deepEqual(plays(library, "New"), [101, 102, 201, 202, 301]);
      });

      it(`${name}: comes back, empty, when the other renamed it`, () => {
        const library = both((before) => updateDepartment(before, "Fire", { name: "Metro Fire" }));
        assert.deepEqual(departmentNames(library).toSorted(), ["Metro Fire", "Sheriff", "Transit"]);
        assert.equal(place(library, 101), "Sheriff");
        assert.deepEqual(plays(library, "Wide"), [101, 102, 201, 202]);
      });

      it(`${name}: a list kept by an edit follows it`, () => {
        const base = updateList(BASE, "#2", { departments: ["Fire"] });
        const deletes = (library: Library) => removeList(away(library), "#2");
        const edits = (library: Library) => updateList(library, "#2", { name: "Kept" });
        const { library } = name === "here" ? merge(deletes, edits, base) : merge(edits, deletes, base);
        assert.deepEqual(plays(library, "Kept"), [101, 102, 201, 202]);
      });
    }

    it("into each other: both stay", () => {
      const { library } = merge(away, (before) => mergeDepartment(before, "Sheriff", "Fire"));
      assert.deepEqual(departmentNames(library).toSorted(), ["Fire", "Sheriff", "Transit"]);
      assert.deepEqual(TABLE.map((entry) => place(library, entry.talkgroup)).filter((id) => id === OTHER_DEPARTMENT), []);
      assert.deepEqual(plays(library, "Wide"), [101, 102, 201, 202]);
    });
  });

  it("an empty department deleted on one side comes back when the other moved something in", () => {
    const made = addDepartment(BASE, "Empty");
    const base = updateList(made.library, "#1", { departments: ["Sheriff", made.id] });
    const { library } = merge((before) => removeDepartment(before, made.id), (before) => moveTalkgroups(before, [301], made.id), base);
    assert.equal(place(library, 301), made.id);
    assert.deepEqual(plays(library, "Local"), [201, 202, 301], "and is back in its list");
  });

  it("the departments a table makes are no edits: they undo nothing and count for nothing", () => {
    const theirs = settings(mergeDepartment(BASE, "Fire", "Sheriff"));
    const table = [...TABLE, { ...TABLE[0]!, talkgroup: 401, category: "Air" }];
    const mine = settings(firstLibrary(table, []));
    const merged = mergeSettings(untouchedSettings(), mine, theirs, T0);
    assert.deepEqual(departmentNames(merged.settings.library), ["Sheriff", "Transit", "Air"]);
    assert.ok(sameSettings(merged.settings, merged.saved), "nothing to save");
  });
});
