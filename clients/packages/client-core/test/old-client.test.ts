// A client built before #326 (an open web tab, an installed app) on a
// gateway of today, which says hello twice: once before signing in, and in
// full after. The old client took every hello as the system to follow. It
// is today's session, which #326 did not change, on the connection of then.

import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { describe, it } from "node:test";

import type { SystemInfo } from "@trunker/protocol";

import type { Library } from "../src/index.ts";

import type { Device } from "./profile-rig.ts";

const CONNECTION = new URL("../src/connection.ts", import.meta.url).href;
const OLD_CONNECTION = new URL("./fixtures/connection-before-326.ts", import.meta.url).href;
registerHooks({
  resolve(specifier, context, next) {
    const resolved = next(specifier, context);
    return resolved.url === CONNECTION ? { ...resolved, url: OLD_CONNECTION } : resolved;
  },
});
// Only what is imported from here on gets the old connection.
const { PROFILE_PREFIX, SAVE_DELAY_MS, UNNAMED_SYSTEM, addList } = await import("../src/index.ts");
const { FakeTimers } = await import("./fakes.ts");
const { Browser, Device: Page, FakeGateway, SYSTEM, T0, drain, pass } = await import("./profile-rig.ts");

/** The hello before signing in as the gateway sends it: the names, and nothing else of the systems. */
const NAMED: SystemInfo[] = [{ name: SYSTEM }];

const addNamed = (device: Device, name: string) => device.session.act((now) => device.scanner.changeLibrary((library) => addList(library, name).library, now));

/** An old client with a list "Mine", an avoid and its sound muted, all saved, on a gateway that says `unsigned` first. */
async function rig(unsigned: SystemInfo[], role: "listener" | "admin" = "listener") {
  const gateway = new FakeGateway();
  const timers = new FakeTimers();
  const browser = new Browser();
  const page = new Page(gateway, browser, timers);
  page.role = role;
  page.server.systems = [{ name: SYSTEM, investigate: { window_s: 120 } }];
  page.server.unsigned = unsigned;
  await page.connect();
  drain([page]);
  addNamed(page, "Mine");
  page.session.act((now) => {
    page.scanner.avoid(101, "always", now);
    page.scanner.settings.muted = true;
  });
  const save = () => pass(timers, [page], SAVE_DELAY_MS);
  save();
  /** Lose the connection and get it back; `meanwhile` runs while the gateway checks the token. */
  const reconnect = async (meanwhile: () => void = () => {}) => {
    page.drop();
    page.server.onUnsigned = meanwhile;
    await page.connect();
  };
  /** The names of the lists in the user's account. */
  const account = () => (gateway.stored()["library"] as Library).lists.map((list) => list.name);
  /** Edit offline, then sign out while the token is checked, as the app does: it asks the user first unless all is saved. */
  const signOutUnsaved = async (): Promise<"asked" | "signed out"> => {
    page.drop();
    addNamed(page, "Offline");
    let saved: Promise<boolean> | undefined;
    page.server.onUnsigned = () => {
      saved = page.session.saveNow();
    };
    await page.connect(null);
    if (!(await saved)) return "asked";
    page.signOut();
    return "signed out";
  };
  /** Edit another user's library as an admin, and reconnect: the lists it has then, or null when it closed. */
  const editOther = async (): Promise<string[] | null> => {
    gateway.store(gateway.profile("user-1").settings, "user-2");
    const { others } = page.session;
    page.session.showOther("user-2");
    drain([page]);
    others.open!.scanner.changeLibrary((library) => addList(library, "Theirs").library, T0);
    await reconnect();
    return others.open?.scanner.library.lists.map((list) => list.name) ?? null;
  };
  return { gateway, browser, page, reconnect, save, account, signOutUnsaved, editOther };
}

type Rig = Awaited<ReturnType<typeof rig>>;

/** Every key of `browser` whose value changes from now on. */
function changedKeys({ storage }: Rig["browser"]): string[] {
  const keys: string[] = [];
  const { set, remove } = storage;
  storage.set = (key, value) => {
    if (storage.get(key) !== value) keys.push(key);
    set.call(storage, key, value);
  };
  storage.remove = (key) => {
    keys.push(key);
    remove.call(storage, key);
  };
  return keys;
}

/** Reconnect without touching anything: what is stored stays the same, everything is there again, and the audio resumes. */
async function assertUnharmed({ page, gateway, browser, reconnect, save }: Rig): Promise<void> {
  page.session.setAudioRunning(true);
  const { settings } = page;
  const puts = gateway.puts.length;
  const key = PROFILE_PREFIX + JSON.stringify(["wss://scanner.example", page.user]);
  const copies = (): unknown => JSON.parse(browser.storage.get(key) ?? "null");
  const before = copies();
  const keys = changedKeys(browser);
  await reconnect();
  page.server.send({ type: "call_start", call_id: 7, system: SYSTEM, talkgroup: 201, source: null, frequency_hz: 851_012_500, slot: null, timestamp_ms: T0, encrypted: false, emergency: false });
  save();
  // Both hellos made it authenticate, so it is the old connection.
  assert.deepEqual(page.server.commands().map(({ type }) => type), ["authenticate", "authenticate", "subscribe_all", "profile_get"]);
  assert.deepEqual(copies(), before, "by system: none for an unnamed one");
  assert.deepEqual(keys.filter((other) => other !== key), []);
  assert.equal(gateway.puts.length, puts);
  assert.deepEqual(page.settings, settings);
  assert.deepEqual([page.session.systemName, page.scanner.settings.muted, page.session.profileStatus.state], [SYSTEM, true, "saved"]);
  assert.equal(page.session.audio.liveCallId, 7);
  assert.equal(page.scanner.investigate.windowSeconds, 120, "from the full hello");
}

describe("a client from before #326", () => {
  it("reconnects unharmed", async () => assertUnharmed(await rig(NAMED)));

  it("keeps the user's settings, and what they change, while its token is checked", async () => {
    const { page, reconnect, save, account } = await rig(NAMED);
    await reconnect(() => {
      assert.deepEqual([page.lists, page.scanner.settings.muted], [["Mine"], true]);
      addNamed(page, "Late");
    });
    save();
    assert.deepEqual([page.lists, account()], [["Mine", "Late"], ["Mine", "Late"]]);
  });

  it("asks before a sign-out that would lose edits, while its token is checked", async () => {
    assert.equal(await (await rig(NAMED)).signOutUnsaved(), "asked");
  });

  it("keeps an admin's edits to another user's library", async () => {
    assert.deepEqual(await (await rig(NAMED, "admin")).editOther(), ["Mine", "Theirs"]);
  });

  // Why the hello before signing in still names the systems: without a name
  // the old client follows UNNAMED_SYSTEM until the full hello. Once no such
  // client is left, the names can go, and this file with them.
  it("would lose edits if the first hello named no system", async () => {
    await assertUnharmed(await rig([]));

    const { page, reconnect, save, account } = await rig([]);
    await reconnect(() => {
      assert.deepEqual([page.session.systemName, page.lists, page.scanner.settings.muted], [UNNAMED_SYSTEM, [], false]);
      addNamed(page, "Late");
    });
    save();
    assert.deepEqual([page.lists, account()], [["Mine"], ["Mine"]], "the edit is gone");

    const leaving = await rig([]);
    assert.equal(await leaving.signOutUnsaved(), "signed out", "without a word");
    assert.deepEqual(leaving.account(), ["Mine"], "the edit is gone");

    assert.equal(await (await rig([], "admin")).editOther(), null, "it closed, with the edits");
  });
});
