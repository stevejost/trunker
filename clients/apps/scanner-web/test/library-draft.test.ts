// The Library's draft (#255): edits wait for Save, Cancel drops them, and
// saving keeps what changed elsewhere meanwhile. Synthetic talkgroups only.

import assert from "node:assert/strict";
import { afterEach, describe, it } from "node:test";

import { MemoryStorage, addList, copyList, enableList, removeList, splitList, updateDepartment, updateList } from "@trunker/client-core";
import type { Library, SocketLike, TokenSource } from "@trunker/client-core";
import { FRAME_KIND, encodeFrame, frameFromMessage } from "@trunker/protocol";
import type { Command, Hello } from "@trunker/protocol";

import { PeakHold } from "../src/audio/pull.ts";
import { listRows, talkgroupRows, userLabel } from "../src/library/view.ts";
import { ScannerStore } from "../src/scanner/store.ts";

const T0 = Date.UTC(2026, 0, 15, 12, 0, 0);
const SYSTEM = "Synthetic";
const TABLE = [301, 302, 303, 401].map((talkgroup) => ({ talkgroup, alpha_tag: `TG ${talkgroup}`, description: "", tag: "", category: talkgroup < 400 ? "Fire" : "Hospitals", mode: "D" }));

class Socket implements SocketLike {
  binaryType = "blob";
  readyState = 0;
  onopen: ((event: unknown) => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onclose: ((event: { code: number; reason: string }) => void) | null = null;
  onerror: ((event: unknown) => void) | null = null;
  send(data: Uint8Array): void {
    const frame = frameFromMessage(data);
    if (frame.kind === FRAME_KIND.command) this.sent.push(JSON.parse(new TextDecoder().decode(frame.payload)) as Command);
  }
  sent: Command[] = [];
  close(): void {
    this.readyState = 3;
  }
  open(): void {
    this.readyState = 1;
    this.onopen?.({});
  }
  frame(kind: number, value: unknown): void {
    const bytes = encodeFrame(kind, new TextEncoder().encode(JSON.stringify(value)));
    this.onmessage?.({ data: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length) });
  }
}

const hello = (name: string): Hello => ({ protocol: "trunker", version: 1, audio: { codec: "opus", sample_rate: 8000, channels: 1, frame_ms: 20 }, systems: [{ name }] });
const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

/** Every store made: one left running would keep the tests from ending. */
const running = new Set<ScannerStore>();
afterEach(() => {
  for (const store of running) store.stop();
  running.clear();
});

/** A store on a system with TABLE, whose library has the list "Local" (#1) of Fire and Hospitals. */
async function rig(tokens?: TokenSource) {
  const sockets: Socket[] = [];
  const store = new ScannerStore({
    url: "ws://scanner.lan/wire",
    storage: new MemoryStorage(),
    now: () => T0,
    output: () => ({ running: false, peaks: new PeakHold(), start: async () => {}, setGain: () => {} }),
    session: { createSocket: () => (sockets.push(new Socket()), sockets.at(-1)!) },
    ...(tokens === undefined ? {} : { tokens }),
  });
  running.add(store);
  store.start();
  await settle();
  const event = (value: unknown) => sockets.at(-1)!.frame(FRAME_KIND.event, value);
  const greet = (name = SYSTEM) => {
    sockets.at(-1)!.open();
    sockets.at(-1)!.frame(FRAME_KIND.hello, hello(name));
    if (tokens !== undefined) event({ type: "signed_in", role: "listener" });
    event({ type: "talkgroups", system: name, part: 0, parts: 1, talkgroups: TABLE });
  };
  greet();
  const live = (edit: (library: Library) => Library) => store.act((now) => store.session.scanner.changeLibrary(edit, now));
  live((library) => {
    const made = addList(library, "Local");
    return updateList(made.library, made.id, { departments: ["Fire", "Hospitals"] });
  });
  const lists = () => store.session.scanner.library.lists.map((list) => list.name);
  return { store, live, lists, event, greet, sockets };
}

describe("the Library's draft", () => {
  it("changes what plays only at Save", async () => {
    const { store, lists } = await rig();
    store.editLibrary((library) => updateList(library, "#1", { name: "Near", out: [301] }));
    store.editLibrary((library) => enableList(library, "#1", true));
    store.editNever(401, true);
    const { scanner } = store.session;
    assert.deepEqual(lists(), ["Local"]);
    assert.equal(scanner.library.everything, true);
    assert.equal(scanner.settings.avoids[401], undefined);
    assert.equal(store.library.lists[0]?.name, "Near", "the screen shows the draft");
    assert.equal(talkgroupRows(scanner, store.draft).find((row) => row.talkgroup === 401)?.never, true);
    store.saveLibrary();
    assert.equal(store.draft, null);
    assert.deepEqual(scanner.library.lists[0], { id: "#1", name: "Near", enabled: true, departments: ["Fire", "Hospitals"], types: [], out: [301] });
    assert.equal(scanner.library.everything, false);
    assert.equal(scanner.settings.avoids[401], null);
  });

  it("is gone after Cancel, and when every edit is undone by hand", async () => {
    const { store, lists } = await rig();
    const made = addList(store.library, "New scan list");
    store.editLibrary(() => made.library);
    store.pick({ kind: "list", id: made.id });
    store.discardLibrary();
    assert.equal(store.draft, null);
    assert.deepEqual(lists(), ["Local"]);
    store.editLibrary((library) => updateList(library, "#1", { out: [301] }));
    store.editNever(401, true);
    store.editLibrary((library) => updateList(library, "#1", { out: [] }));
    assert.notEqual(store.draft, null);
    store.editNever(401, false);
    assert.equal(store.draft, null);
  });

  it("keeps what changed meanwhile, and gives a new list an id of its own", async () => {
    const { store, live, lists } = await rig();
    const copied = copyList(store.library, "#1");
    store.editLibrary(() => updateList(copied.library, copied.id, { name: "Mine" }));
    store.pick({ kind: "list", id: copied.id });
    live((library) => updateDepartment(enableList(library, "#1", true), "Fire", { name: "Metro Fire" }));
    live((library) => addList(library, "Theirs").library);
    store.saveLibrary();
    const { library } = store.session.scanner;
    assert.deepEqual(lists().toSorted(), ["Local", "Mine", "Theirs"]);
    assert.equal(new Set(library.lists.map((list) => list.id)).size, 3);
    assert.equal(library.lists.find((list) => list.id === "#1")?.enabled, true);
    assert.equal(library.departments.find((department) => department.id === "Fire")?.name, "Metro Fire");
    const { picked } = store;
    assert.ok(picked?.kind === "list");
    assert.equal(library.lists.find((list) => list.id === picked.id)?.name, "Mine", "the list on the screen is still the user's");
  });

  it("follows a list that the account's merge renumbers", async () => {
    for (const end of ["save", "cancel"] as const) {
      const { store, event } = await rig({ token: async () => ({ token: "t", expiresInMs: null, subject: "user-1" }) });
      event({ type: "profile", version: 0, settings: null });
      store.pick({ kind: "list", id: "#1" });
      store.editLibrary((library) => updateList(library, "#1", { name: "Edited" }));
      const theirs = addList({ ...store.session.scanner.library, lists: [], nextId: 1 }, "Theirs").library;
      event({ type: "profile", version: 1, settings: { version: 1, systems: { [SYSTEM]: { library: theirs } } } });
      if (end === "save") store.saveLibrary();
      else store.discardLibrary();
      const { picked } = store;
      assert.ok(picked?.kind === "list");
      const { library } = store.session.scanner;
      assert.equal(library.lists.find((list) => list.id === picked.id)?.name, end === "save" ? "Edited" : "Local");
      assert.deepEqual(library.lists.map((list) => list.name).toSorted(), end === "save" ? ["Edited", "Theirs"] : ["Local", "Theirs"]);
      }
  });

  it("does not outlive the system it is of", async () => {
    const { store, greet, sockets } = await rig();
    store.editLibrary((library) => removeList(library, "#1"));
    store.reconnect();
    assert.equal(sockets.length, 2);
    assert.notEqual(store.draft, null, "a lost connection keeps it");
    greet();
    assert.notEqual(store.draft, null, "and so does the same system");
    store.reconnect();
    greet("Another");
    assert.equal(store.draft, null);
  });
});

describe("another user's library on the Library screen", () => {
  it("is shown and saved in place of the admin's own", async () => {
    const { store, event, lists, sockets } = await rig({ token: async () => ({ token: "t", expiresInMs: null, subject: "admin-1" }) });
    event({ type: "signed_in", role: "admin" });
    event({ type: "users", users: [{ user: "user-1", name: "Kitchen" }] });
    store.showLibraryOf("user-1");
    assert.equal(store.other?.stored, null, "nothing to edit yet");
    const theirs = addList({ ...store.session.scanner.library, lists: [] }, "Theirs");
    event({ type: "user_profile", user: "user-1", version: 4, settings: { version: 1, systems: { [SYSTEM]: { library: theirs.library } } } });
    assert.deepEqual(store.library.lists.map((list) => list.name), ["Theirs"]);
    store.pick({ kind: "list", id: theirs.id });
    store.editLibrary((library) => updateList(library, theirs.id, { name: "Edited" }));
    store.editNever(401, true);
    assert.equal(sockets.at(-1)!.sent.some((command) => command.type === "user_profile_put"), false, "not before Save");
    store.saveLibrary();
    const put = sockets.at(-1)!.sent.at(-1);
    assert.ok(put?.type === "user_profile_put");
    assert.deepEqual([put.user, put.base_version], ["user-1", 4]);
    const { library, avoids } = (put.settings as { systems: Record<string, { library: Library; avoids: unknown }> }).systems[SYSTEM]!;
    assert.deepEqual([library.lists.map((list) => list.name), avoids], [["Edited"], { 401: null }]);
    assert.equal(store.libraryUnsaved, true, "until the server says so");
    event({ type: "user_failed", reason: "try again" });
    assert.deepEqual(store.library.lists.map((list) => list.name), ["Edited"]);
    store.discardLibrary();
    assert.equal(store.other?.stored, null, "Cancel reads what is stored");
    store.showLibraryOf(null);
    assert.deepEqual([store.library.lists.map((list) => list.name), lists()], [["Local"], ["Local"]], "the admin's own never changed");
    assert.equal(store.session.scanner.settings.avoids[401], undefined);
  });

  it("names a user by what the admin calls them, or by the end of their id", () => {
    assert.equal(userLabel({ user: "user_abc123XYZ", name: "Kitchen" }), "Kitchen");
    assert.equal(userLabel({ user: "user_abc123XYZ" }), "Unnamed (…123XYZ)");
  });
});

describe("splitting a scan list", () => {
  it("moves the picked talkgroups to a new list beside it, and each plays in one", async () => {
    const { store } = await rig();
    const { scanner } = store.session;
    const before = enableList(updateList(scanner.library, "#1", { out: [302] }), "#1", true);
    const rows = talkgroupRows(scanner);
    const covered = listRows(before, before.lists[0]!, rows);
    const { library, id } = splitList(before, "#1", [301, 302], covered, "Local (split)");
    const [local, made] = library.lists;
    assert.deepEqual(made, { id, name: "Local (split)", enabled: true, departments: ["Fire"], types: [], out: [303] });
    assert.deepEqual(local?.out, [302, 301]);
    const plays = (list = local!) => listRows(library, list, rows).filter((row) => !list.out.includes(row.talkgroup)).map((row) => row.talkgroup);
    assert.deepEqual([plays(local), plays(made)], [[303, 401], [301, 302]]);
    assert.equal(splitList(before, "#1", [], covered, "x").library, before, "nothing picked");
  });
});
