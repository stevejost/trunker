// The Library screen's view logic (#255): the talkgroup rows, the filter,
// a scan list's rows and sentence. Synthetic talkgroups only.

import assert from "node:assert/strict";
import { test } from "node:test";

import { OTHER_DEPARTMENT, Scanner, addList, moveTalkgroups, updateList } from "@trunker/client-core";
import type { TalkgroupInfo } from "@trunker/protocol";

import { backupText, filterRows, listRows, listSentence, selectLabels, tableTypes, talkgroupRows, toggled, withRows } from "../src/library/view.ts";
import { routeOf } from "../src/routes.ts";

const info = (talkgroup: number, alpha_tag: string, description: string, category: string, tag = ""): TalkgroupInfo => ({ talkgroup, alpha_tag, description, tag, category, mode: "D" });

const TABLE = [
  info(301, "FD DSP A", "Dispatch A (also broadcast on another band)", "Fire", "Fire Dispatch"),
  info(302, "FD TAC A6", "Tac A6", "Fire", "Fire-Tac"),
  info(303, "FD DSP B", "Dispatch B", "Fire", "Fire Dispatch"),
  info(304, "FD TAC B7", "Tac B7", "Fire", "Fire-Tac"),
  info(401, "HOSP 1", "Mercy", "Hospitals"),
];

function scanner(): Scanner {
  const made = new Scanner();
  made.setTalkgroups(TABLE);
  return made;
}

const numbers = (rows: readonly { talkgroup: number }[]) => rows.map((row) => row.talkgroup);

test("rows cover the table and talkgroups the user placed that it lacks", () => {
  const s = scanner();
  s.changeLibrary((library) => moveTalkgroups(library, [999, 401], "Fire"), 0);
  s.avoid(302, "always", 0);
  s.avoid(303, "1h", 0);
  const rows = talkgroupRows(s);
  assert.deepEqual(numbers(rows), [301, 302, 303, 304, 401, 999]);
  assert.deepEqual(rows.at(-1), { talkgroup: 999, name: "TG 999", description: "", department: "Fire", type: "", never: false });
  assert.deepEqual(numbers(rows.filter((row) => row.never)), [302], "an avoid with an end is not Never listen");
});

test("the filter takes the start of words, so one letter picks out a channel bank", () => {
  const rows = talkgroupRows(scanner());
  assert.deepEqual(numbers(filterRows(rows, "b")), [303, 304], "not 'broadcast' in a description");
  assert.deepEqual(numbers(filterRows(rows, "TAC b")), [304]);
  assert.deepEqual(numbers(filterRows(rows, "mercy")), [401]);
  assert.deepEqual(numbers(filterRows(rows, "30")), [301, 302, 303, 304]);
  assert.equal(filterRows(rows, "  ").length, rows.length);
});

test("a list's rows follow the user's department order, and its sentence counts what plays", () => {
  const s = scanner();
  const { library, id } = addList(s.library, "Local");
  s.changeLibrary(() => updateList(library, id, { departments: ["Hospitals", "Fire", OTHER_DEPARTMENT], out: [301, 401] }), 0);
  s.avoid(302, "always", 0);
  const rows = talkgroupRows(s);
  const list = s.library.lists[0]!;
  const matched = listRows(s.library, list, rows);
  assert.deepEqual(numbers(matched), [301, 302, 303, 304, 401]);
  assert.equal(listSentence(list, matched), "Plays 2 talkgroups from 3 departments, leaving out 2 you unticked and 1 on Never listen.");
  const typed = { ...list, departments: ["Fire"], types: ["Fire-Tac"], out: [] };
  assert.deepEqual(numbers(listRows(s.library, typed, rows)), [302, 304]);
  assert.match(listSentence({ ...list, departments: [] }, []), /^Pick/);
  assert.deepEqual(tableTypes(rows), ["Fire Dispatch", "Fire-Tac"]);
});

test("toggled adds and removes; the Library has its own address", () => {
  assert.deepEqual(toggled([1, 2], 2), [1]);
  assert.deepEqual(toggled([1], 2), [1, 2]);
  assert.equal(routeOf("#/library"), "library");
  assert.equal(routeOf("#/elsewhere"), "scanner");
});

test("the Backup panel says where the library is, and what is not saved", () => {
  assert.match(backupText({ state: "device" }).about, /this browser only/);
  assert.equal(backupText({ state: "device" }).problem, null);
  for (const state of ["loading", "unsaved", "saved"] as const) {
    const { about, problem } = backupText({ state });
    assert.match(about, /saved to your account/);
    assert.equal(problem === null, state === "saved", state);
  }
  assert.equal(backupText({ state: "failed", reason: "the settings are too large" }).problem, "Changes could not be saved to your account: the settings are too large.");
});

test("Select all and Select none act on what the filter shows, and leave the rest", () => {
  const shown = [{ talkgroup: 2 }, { talkgroup: 3 }].map((row) => ({ ...row, name: "", description: "", department: "", type: "", never: false }));
  assert.deepEqual(withRows([1, 2], shown, true), [1, 2, 3]);
  assert.deepEqual(withRows([1, 2], shown, false), [1]);
  assert.deepEqual(selectLabels(9, " "), { all: "Select all", none: "Select none" });
  assert.deepEqual(selectLabels(2, "tac"), { all: "Select 2 shown", none: "Unselect 2 shown" });
});
