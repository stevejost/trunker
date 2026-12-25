// A user's settings across devices, tabs, users and servers (#260):
// scanner sessions against a fake gateway (profile-rig.ts).

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import {
  ASIDE_PREFIX, OTHER_TAB_DELAY_MS, PROFILE_PREFIX, SAVE_DELAY_MS, SIGN_OUT_SAVE_MS, TABLE_WAIT_MS, addList, departmentName, emptyLibrary, importLibrary,
  loadLibrary, loadSettings, mergeDepartment, moveTalkgroups, removeList, reorderDepartment, reorderList, sameSettings, saveLibrary, saveSettings,
  splitDepartment, updateDepartment, updateList, defaultSettings,
} from "../src/index.ts";
import type { Library } from "../src/index.ts";

import { FakeTimers } from "./fakes.ts";
import { Browser, Device, FakeGateway, SYSTEM, T0, TABLE, drain, pass, seeded, settle } from "./profile-rig.ts";

const edit = (device: Device, change: (library: Library) => Library) => device.session.act((now) => device.scanner.changeLibrary(change, now));
const list = (device: Device, name: string) => edit(device, (library) => addList(library, name).library);
const priority = (device: Device, talkgroup: number, level: number) => device.session.act((now) => device.scanner.setPriority(talkgroup, level, now));
const status = (device: Device) => device.session.profileStatus;
const copyKey = (user = "user-1") => PROFILE_PREFIX + JSON.stringify(["wss://scanner.example", user]);

function rig() {
  const gateway = new FakeGateway();
  const timers = new FakeTimers();
  const page = (browser = new Browser(), user: string | null = "user-1") => new Device(gateway, browser, timers, { user });
  const online = async (browser?: Browser, user?: string) => {
    const device = page(browser, user);
    await device.connect();
    drain(gateway.devices);
    return device;
  };
  const wait = (ms = SAVE_DELAY_MS) => pass(timers, gateway.devices, ms);
  return { gateway, timers, page, online, wait };
}

/** A browser with a library and settings from before signing in. */
function used(name = "Before"): Browser {
  const browser = new Browser();
  saveLibrary(browser.storage, SYSTEM, addList(emptyLibrary(), name).library);
  saveSettings(browser.storage, SYSTEM, { ...defaultSettings(), priorities: { 101: 1 }, volume: 0.3 });
  return browser;
}

describe("a profile", () => {
  it("is asked for once signed in, on each connection, and not after a fresh token", async () => {
    const { page } = rig();
    const device = page();
    await device.connect();
    assert.deepEqual(device.server.commands().map((command) => command.type), ["authenticate", "subscribe_all", "profile_get"]);
    assert.deepEqual(status(device), { state: "loading" });
    device.server.send({ type: "signed_in", role: "admin" });
    assert.equal(device.waiting.filter((command) => command.type === "profile_get").length, 1);
    device.drop();
    await device.connect();
    assert.deepEqual(device.waiting.at(-1), { type: "profile_get" });
  });

  it("carries the library, priorities, avoids and times to the user's other device, and leaves the volume", async () => {
    const { online, wait, gateway } = rig();
    const [phone, desk] = [await online(), await online()];
    phone.session.act((now) => {
      const { scanner } = phone;
      scanner.avoid(101, "always", now);
      scanner.avoid(102, "1h", now);
      scanner.setPriority(201, 1, now);
      scanner.setDelaySeconds(7, now);
      scanner.setContinueSeconds(9);
      scanner.settings.volume = 0.1;
    });
    list(phone, "Local");
    assert.deepEqual(status(phone), { state: "unsaved" });
    wait();
    assert.deepEqual(status(phone), { state: "saved" });
    assert.equal(gateway.puts.length, 1, "one save for all of it");
    assert.deepEqual(desk.lists, ["Local"]);
    assert.deepEqual(desk.settings.avoids, { 101: null, 102: T0 + 3_600_000 });
    assert.deepEqual([desk.settings.priorities, desk.settings.delaySeconds, desk.settings.continueSeconds], [{ 201: 1 }, 7, 9]);
    assert.equal(desk.scanner.settings.volume, 0.8);
    assert.ok(!JSON.stringify(gateway.profile("user-1")).includes("volume"));
    wait(3_700_000);
    assert.equal(gateway.puts.length, 1, "an avoid running out is no edit");
    assert.deepEqual(desk.settings.avoids, { 101: null });
  });

  it("waits for a pause in the edits, and saves once at a time", async () => {
    const { online, timers, gateway } = rig();
    const device = await online();
    for (const name of ["L", "Lo", "Local"]) {
      list(device, name);
      timers.advance(SAVE_DELAY_MS - 1);
    }
    assert.equal(device.waiting.length, 0);
    timers.advance(1);
    assert.equal(device.waiting.length, 1);
    list(device, "Later");
    timers.advance(SAVE_DELAY_MS);
    assert.equal(device.waiting.length, 1, "the first is not answered yet");
    drain([device]);
    timers.advance(SAVE_DELAY_MS);
    drain([device]);
    assert.deepEqual(gateway.puts.map((put) => put.base_version), [0, 1]);
    assert.deepEqual(status(device), { state: "saved" });
  });

  it("keeps edits made offline, over a closed page, and merges them with another device's", async () => {
    const { page, online, wait } = rig();
    const browser = new Browser();
    const phone = await online(browser);
    const desk = await online();
    phone.drop();
    list(phone, "Phone");
    priority(phone, 101, 1);
    phone.close();
    list(desk, "Desk");
    priority(desk, 102, 2);
    wait();
    const again = page(browser);
    await again.connect(null);
    assert.deepEqual(again.lists, ["Phone"], "before the profile comes");
    again.sendTable();
    drain([again]);
    assert.deepEqual(status(again), { state: "unsaved" });
    wait();
    for (const device of [again, desk]) {
      assert.deepEqual(device.lists.toSorted(), ["Desk", "Phone"]);
      assert.deepEqual(device.settings.priorities, { 101: 1, 102: 2 });
      assert.deepEqual(status(device), { state: "saved" });
    }
    assert.deepEqual(again.renumbered, [["#1", "#2"]], "whoever shows the list hears of its new id");
  });

  it("knows its own save when the answer was lost, even after another device's", async () => {
    const { online, wait, timers } = rig();
    const [phone, desk] = [await online(), await online()];
    list(phone, "Local");
    timers.advance(SAVE_DELAY_MS);
    phone.take();
    phone.drop(); // stored, and the phone never heard
    edit(phone, (library) => updateList(library, "#1", { out: [101] }));
    drain([desk]);
    edit(desk, (library) => updateList(library, "#1", { name: "County" }));
    wait();
    await phone.connect();
    wait(5000);
    for (const device of [phone, desk]) assert.deepEqual(device.scanner.library.lists.map(({ name, out }) => [name, out]), [["County", [101]]]);
  });

  it("holds a department, and what is edited, through a renumbering", async () => {
    const { online, wait } = rig();
    const [phone, desk] = [await online(), await online()];
    phone.drop();
    edit(phone, (library) => splitDepartment(library, "Fire", [101], "Phone Fire").library);
    phone.scanner.lastTalkgroups = [101];
    phone.session.act((now) => phone.scanner.setMode("dept", now));
    edit(desk, (library) => splitDepartment(library, "Fire", [102], "Desk Fire").library);
    wait();
    await phone.connect();
    wait(5000);
    assert.equal(phone.scanner.holdDeptName(), "Phone Fire");
    assert.deepEqual([101, 102].map((talkgroup) => desk.scanner.deptName(talkgroup)), ["Phone Fire", "Desk Fire"]);
  });
});

describe("the first sign-in", () => {
  it("moves what the device had into an empty profile, away from the next user", async () => {
    const { gateway, online, wait } = rig();
    const browser = used();
    const first = await online(browser);
    assert.deepEqual(first.lists, ["Before"]);
    wait();
    assert.equal(gateway.profile("user-1").version, 1);
    assert.deepEqual(gateway.stored()["priorities"], { 101: 1 });
    assert.equal(loadLibrary(browser.storage, SYSTEM), null);
    assert.equal(first.scanner.settings.volume, 0.3);
    assert.deepEqual(loadSettings(browser.storage, SYSTEM), { ...defaultSettings(), volume: 0.3 });
    first.signOut();
    const second = await online(browser, "user-2");
    wait();
    assert.deepEqual([second.lists, second.settings.priorities], [[], {}]);
    assert.equal(gateway.profile("user-2").version, 0);
  });

  it("lets a library in the profile win, and keeps the device's under its own key", async () => {
    const { gateway, online, wait } = rig();
    list(await online(), "Profile");
    wait();
    const browser = used();
    const device = await online(browser);
    wait();
    assert.deepEqual([device.lists, device.settings.priorities], [["Profile"], {}]);
    assert.equal(gateway.profile("user-1").version, 1, "nothing to save");
    const aside = browser.storage.get(ASIDE_PREFIX + SYSTEM) ?? "";
    const read = importLibrary(aside, SYSTEM);
    assert.deepEqual("library" in read && read.library.lists.map((other) => other.name), ["Before"], "it can be imported");
    assert.match(aside, /priorities/);
    device.signOut();
    assert.equal(browser.storage.get(ASIDE_PREFIX + SYSTEM), aside);
  });

  it("keeps edits made before the profile came", async () => {
    const { page, online, wait } = rig();
    list(await online(), "Profile");
    wait();
    for (const browser of [new Browser(), used()]) {
      const device = page(browser);
      await device.connect();
      const talkgroup = browser.tabs.length + 200;
      device.session.act((now) => device.scanner.avoid(talkgroup, "always", now));
      drain([device]);
      wait();
      assert.deepEqual(device.lists, ["Profile"]);
      assert.equal(device.settings.avoids[talkgroup], null);
    }
  });

  for (const order of ["before", "after"]) {
    it(`a library nobody edited replaces nothing and is no edit, with the table ${order} the profile`, async () => {
      const { gateway, page, online, wait } = rig();
      const desk = await online();
      edit(desk, (library) => addList(mergeDepartment(library, "Fire", "Sheriff"), "Local").library);
      wait();
      const browser = new Browser();
      saveLibrary(browser.storage, SYSTEM, { ...emptyLibrary(), departments: ["Air", "Fire"].map((id) => ({ id, name: id, categories: [id], service: null })) });
      for (const kept of [browser, new Browser()]) {
        const device = page(kept);
        await device.connect(order === "before" ? [...TABLE, { ...TABLE[0]!, talkgroup: 401, category: "Zoo" }] : null);
        drain([device]);
        if (order === "after") device.sendTable();
        wait(20_000);
        assert.deepEqual(device.lists, ["Local"]);
        assert.equal(device.scanner.deptName(101), "Sheriff");
        assert.deepEqual(status(device), { state: "saved" });
        assert.equal(browser.storage.get(ASIDE_PREFIX + SYSTEM), null);
      }
      assert.equal(gateway.puts.length, 1);
    });
  }

  it("an unedited library is not saved to an empty profile either, reloads included", async () => {
    const { gateway, online, wait } = rig();
    const browser = new Browser();
    for (let visit = 0; visit < 3; visit += 1) {
      const device = await online(browser);
      device.sendTable([...TABLE, { ...TABLE[0]!, talkgroup: 400 + visit, category: `A${visit}` }]);
      wait(20_000);
      assert.deepEqual(status(device), { state: "saved" });
      device.close();
    }
    assert.equal(gateway.puts.length, 0);
  });
});

describe("what a browser had, at the first sign-in", () => {
  it("a default library in the profile whose table grew does not win", async () => {
    const { gateway, online, wait } = rig();
    const phone = await online();
    priority(phone, 201, 2);
    wait();
    phone.sendTable([...TABLE, { ...TABLE[0]!, talkgroup: 401, category: "EMS" }]);
    priority(phone, 202, 2);
    wait();
    const { departments } = gateway.stored()["library"] as Library;
    assert.deepEqual(departments.map(({ id }) => id), ["Fire", "Sheriff", "Transit", "EMS"]);
    const browser = used("Curated");
    const desk = await online(browser);
    wait();
    for (const device of [phone, desk]) {
      assert.deepEqual(device.lists, ["Curated"]);
      assert.deepEqual(device.settings.priorities, { 101: 1, 201: 2, 202: 2 });
    }
    assert.equal(browser.storage.get(ASIDE_PREFIX + SYSTEM), null);
  });

  /** A browser from before there was a library, with a category unticked. */
  const old = () => {
    const browser = new Browser();
    saveSettings(browser.storage, SYSTEM, { ...defaultSettings(), disabledLists: ["Fire"] });
    return browser;
  };
  for (const order of ["before", "after"]) {
    const connect = async (device: Device) => {
      await device.connect(order === "before" ? TABLE : null);
      drain([device]);
      if (order === "after") device.sendTable();
    };

    it(`unticked categories go aside, with the table ${order} a profile that has a library`, async () => {
      const { gateway, page, online, wait } = rig();
      const phone = await online();
      list(phone, "Prof");
      wait();
      const browser = old();
      const device = page(browser);
      await connect(device);
      wait();
      for (const other of [phone, device]) assert.deepEqual([other.lists, other.scanner.library.everything], [["Prof"], true]);
      assert.equal(gateway.puts.length, 1);
      assert.match(browser.storage.get(ASIDE_PREFIX + SYSTEM) ?? "", /My scan list/);
    });

    it(`unticked categories move up, with the table ${order} an empty profile`, async () => {
      const { gateway, page, wait } = rig();
      const browser = old();
      const device = page(browser);
      await connect(device);
      wait();
      const library = gateway.stored()["library"] as Library;
      assert.deepEqual([library.lists.map(({ name }) => name), library.everything], [["My scan list"], false]);
      assert.deepEqual([device.lists, status(device)], [["My scan list"], { state: "saved" }]);
    });
  }

  it("the profile does not wait for ever for a table", async () => {
    const { page, online, wait } = rig();
    list(await online(), "Prof");
    wait();
    const browser = old();
    const device = page(browser);
    await device.connect(null);
    wait(TABLE_WAIT_MS + 1_000);
    assert.deepEqual(device.lists, ["Prof"]);
    assert.match(browser.storage.get(ASIDE_PREFIX + SYSTEM) ?? "", /Fire/);
  });

  it("library edits made before the profile came go into it, and not aside", async () => {
    const { gateway, page, online, wait } = rig();
    list(await online(), "Prof");
    wait();
    const browser = used();
    const device = page(browser);
    await device.connect();
    list(device, "New");
    drain([device]);
    wait();
    assert.deepEqual(device.lists.toSorted(), ["New", "Prof"]);
    assert.deepEqual((gateway.stored()["library"] as Library).lists.length, 2);
    assert.deepEqual(device.renumbered, [["#2", "#3"], ["#1", "#2"]]);
    assert.doesNotMatch(browser.storage.get(ASIDE_PREFIX + SYSTEM) ?? "", /New/);
  });

  it("stays where it was when it cannot be put aside", async () => {
    const { page, online, wait } = rig();
    list(await online(), "Prof");
    wait();
    const browser = used();
    const { set } = browser.storage;
    browser.storage.set = (key, value) => {
      if (key.startsWith(ASIDE_PREFIX)) throw new Error("full");
      set.call(browser.storage, key, value);
    };
    const device = page(browser);
    await device.connect();
    drain([device]);
    assert.deepEqual(device.lists, ["Prof"]);
    assert.deepEqual(loadLibrary(browser.storage, SYSTEM)?.lists.map(({ name }) => name), ["Before"]);
  });

  for (const reload of [false, true]) {
    it(`goes to one user only, when two sign in${reload ? ", one of them again later" : " in two tabs"}`, async () => {
      const { gateway, page, online, wait } = rig();
      list(await online(new Browser(), "user-2"), "Theirs");
      wait();
      const browser = used("Dev");
      let second = page(browser, "user-2");
      await second.connect(); // and hears nothing of a profile yet
      priority(second, 202, 2);
      if (reload) second.close();
      const first = page(browser);
      await first.connect();
      drain([first]);
      if (reload) {
        second = page(browser, "user-2");
        await second.connect();
      }
      wait();
      assert.deepEqual([first.lists, second.lists], [["Dev"], ["Theirs"]]);
      const stored = gateway.stored("user-2");
      assert.deepEqual([(stored["library"] as Library).lists.length, stored["priorities"]], [1, { 202: 2 }]);
    });
  }
});

describe("two tabs that store at the same moment", () => {
  it("keep one of a new list, when the note of its save is overwritten", async () => {
    const { online, timers, wait } = rig();
    const browser = new Browser();
    const [first, second, other] = [await online(browser), await online(browser), await online(new Browser())];
    list(first, "A");
    timers.advance(SAVE_DELAY_MS);
    first.take(); // stored; the other tab hears of it before this one does
    // What the second tab's write leaves when it read before the save.
    const copies = JSON.parse(browser.storage.get(copyKey())!) as Record<string, { sent: unknown[] }>;
    assert.equal(copies[SYSTEM]!.sent.length, 1);
    copies[SYSTEM]!.sent = [];
    browser.storage.set(copyKey(), JSON.stringify(copies));
    second.receive();
    wait();
    assert.deepEqual([first.lists, second.lists, other.lists], [["A"], ["A"], ["A"]]);
  });
});

describe("signing out", () => {
  it("waits for a save under way, and then for what came after it", async () => {
    const { gateway, online, timers, wait } = rig();
    const device = await online();
    list(device, "A");
    timers.advance(SAVE_DELAY_MS);
    device.take(); // the answer is on its way
    list(device, "B");
    const saved = device.session.saveNow();
    wait(100);
    assert.equal(await saved, true);
    device.signOut();
    assert.deepEqual((gateway.stored()["library"] as Library).lists.map(({ name }) => name), ["A", "B"]);
  });

  it("merges with what another device just saved", async () => {
    const { gateway, online, timers, wait } = rig();
    const [phone, desk] = [await online(), await online()];
    list(desk, "Desk");
    timers.advance(SAVE_DELAY_MS);
    desk.take(); // stored, and the phone has not heard
    list(phone, "Phone");
    const saved = phone.session.saveNow();
    wait(100);
    assert.equal(await saved, true);
    phone.signOut();
    assert.deepEqual((gateway.stored()["library"] as Library).lists.length, 2);
  });

  it("says at once when edits cannot be saved: offline, or refused", async () => {
    const { gateway, online, wait } = rig();
    const [offline, refused] = [await online(), await online(undefined, "user-2")];
    offline.drop();
    assert.equal(await offline.session.saveNow(), true, "nothing to save");
    list(offline, "A");
    assert.equal(await offline.session.saveNow(), false);
    gateway.instead = () => ({ type: "profile_failed", reason: "too large", retry: false });
    list(refused, "B");
    wait();
    assert.equal(await refused.session.saveNow(), false);
  });

  it("gives up when the gateway does not answer, or the connection breaks", async () => {
    const { online, timers } = rig();
    const device = await online();
    list(device, "A");
    const late = device.session.saveNow();
    timers.advance(SIGN_OUT_SAVE_MS);
    assert.equal(await late, false);
    const broken = device.session.saveNow();
    device.drop();
    assert.equal(await broken, false);
    assert.deepEqual(device.lists, ["A"], "and the user may stay");
  });

  it("before the profile came, asks only about edits", async () => {
    const { page } = rig();
    const device = page(used());
    await device.connect();
    assert.equal(await device.session.saveNow(), true);
    device.drop();
    list(device, "New");
    assert.equal(await device.session.saveNow(), false);
  });

  for (const first of ["the push", "the storage event"]) {
    it(`in one tab ends the others, which keep nothing, when ${first} comes first`, async () => {
      const { gateway, online, wait } = rig();
      const browser = new Browser();
      const [a, b] = [await online(browser), await online(browser)];
      list(a, "A");
      drain([a, b]);
      a.signOut();
      assert.equal(gateway.profile("user-1").version, 1);
      if (first === "the push") while (b.receive());
      else while (b.hear());
      assert.equal(b.signedOutElsewhere, true);
      list(b, "Late");
      wait(20_000);
      assert.equal(browser.storage.get(copyKey()), null);
      // The user is back before this tab has signed out.
      const again = await online(browser);
      const copy = browser.storage.get(copyKey());
      assert.notEqual(copy, null);
      b.signOut();
      assert.equal(browser.storage.get(copyKey()), copy);
      assert.equal(again.signedOutElsewhere, false);
    });
  }
});

describe("one browser", () => {
  it("shows and uploads nothing of the last user, signed out or not", async () => {
    const { gateway, online, wait } = rig();
    for (const leaves of [(device: Device) => device.signOut(), (device: Device) => device.close()]) {
      const browser = new Browser();
      const first = await online(browser);
      list(first, "First");
      priority(first, 101, 1);
      wait();
      leaves(first);
      const second = await online(browser, "user-2");
      assert.deepEqual([second.lists, second.settings.priorities], [[], {}]);
      wait();
      assert.equal(gateway.profile("user-2").version, 0);
      second.close();
    }
  });

  it("signing out sends what is not saved and removes the copy, from the page too", async () => {
    const { gateway, online } = rig();
    const browser = new Browser();
    const device = await online(browser);
    list(device, "Last");
    assert.notEqual(browser.storage.get(copyKey()), null);
    device.signOut();
    await settle();
    assert.equal(browser.storage.get(copyKey()), null);
    assert.deepEqual(device.lists, []);
    assert.equal(gateway.profile("user-1").version, 1);
    device.session.act((now) => device.scanner.setPriority(101, 1, now));
    assert.equal(device.session.connection.ready, false);
    assert.deepEqual(loadSettings(browser.storage, null).priorities, {});
  });

  it("signing out before the device's own library was ever saved keeps it aside", async () => {
    const { gateway, online } = rig();
    const browser = used();
    const device = await online(browser);
    device.drop();
    device.signOut();
    assert.equal(gateway.profile("user-1").version, 0);
    assert.match(browser.storage.get(ASIDE_PREFIX + SYSTEM) ?? "", /Before/);
    assert.equal(loadLibrary(browser.storage, SYSTEM), null);
  });

  it("follows the user when another signs in on the same page", async () => {
    const { online, page } = rig();
    const browser = new Browser();
    list(await online(browser), "First");
    const other = page(browser, "user-2");
    await other.connect();
    drain([other]);
    assert.deepEqual(other.lists, []);
  });

  it("tabs follow each other offline, and do not fight or double anything online", async () => {
    const { gateway, online, wait } = rig();
    const browser = new Browser();
    const [a, b] = [await online(browser), await online(browser)];
    list(a, "A");
    drain([a, b]);
    assert.deepEqual(b.lists, ["A"], "at once");
    wait(60_000);
    assert.equal(gateway.puts.length, 1);
    a.drop();
    b.drop();
    list(a, "A2");
    list(b, "B2"); // before it hears of A2
    drain([a, b]);
    assert.deepEqual([a.lists.toSorted(), b.lists.toSorted()], [["A", "A2", "B2"], ["A", "A2", "B2"]]);
    await a.connect();
    await b.connect();
    wait(60_000);
    for (const tab of [a, b]) {
      assert.deepEqual(tab.lists.toSorted(), ["A", "A2", "B2"]);
      assert.deepEqual(status(tab), { state: "saved" });
    }
    const puts = gateway.puts.length;
    wait(600_000);
    assert.equal(gateway.puts.length, puts);
  });

  it("a tab that still shows a list under its old id edits that list, not the one that has the id now", async () => {
    const { online, wait } = rig();
    const browser = new Browser();
    const [a, b, desk] = [await online(browser), await online(browser), await online()];
    a.drop();
    b.drop();
    list(a, "Tabs");
    drain([a, b]);
    list(desk, "Desk");
    wait();
    await a.connect();
    while (a.take() || a.receive()); // and b has not heard
    edit(b, (library) => updateList(library, "#1", { out: [101] }));
    assert.deepEqual(b.renumbered, [["#1", "#2"]]);
    await b.connect();
    wait(20_000);
    for (const device of [a, b, desk]) assert.deepEqual(device.scanner.library.lists.map(({ name, out }) => [name, out]).toSorted(), [["Desk", []], ["Tabs", [101]]]);
  });

  it("a tab saves what another left unsaved when it closed", async () => {
    const { gateway, online, wait } = rig();
    const browser = new Browser();
    const [a] = [await online(browser), await online(browser)];
    list(a, "A");
    a.close();
    wait(OTHER_TAB_DELAY_MS);
    assert.equal(gateway.puts.length, 1);
  });

  it("goes on for the visit when storage is blocked", async () => {
    const { gateway, timers, online, wait } = rig();
    const browser = new Browser();
    browser.view = () => {
      const blocked = () => {
        throw new Error("blocked");
      };
      return { get: blocked, set: blocked, remove: blocked };
    };
    const device = new Device(gateway, browser, timers);
    await device.connect();
    drain([device]);
    list(device, "Visit");
    wait();
    assert.deepEqual((await online()).lists, ["Visit"]);
    device.signOut();
  });
});

describe("a gateway that cannot save", () => {
  it("is asked again, later each time, when it says to retry", async () => {
    const { gateway, online, wait } = rig();
    const device = await online();
    list(device, "Local");
    gateway.instead = () => ({ type: "profile_failed", reason: "the database does not answer", retry: true });
    wait(600_000);
    assert.equal(gateway.puts.length, 1, "it asks before it saves again");
    assert.deepEqual(status(device), { state: "unsaved" });
    gateway.instead = null;
    wait(302_000);
    assert.deepEqual(status(device), { state: "saved" });
    assert.equal(gateway.puts.length, 2);
  });

  it("is left alone when it says not to, until the next edit", async () => {
    const { gateway, online, wait } = rig();
    const device = await online();
    list(device, "Local");
    gateway.instead = () => ({ type: "profile_failed", reason: "the settings are too large", retry: false });
    wait(600_000);
    assert.equal(gateway.puts.length, 1);
    assert.deepEqual(status(device), { state: "failed", reason: "the settings are too large" });
    gateway.instead = null;
    edit(device, (library) => updateList(library, "#1", { name: "L" }));
    wait();
    assert.deepEqual(status(device), { state: "saved" });
  });

  it("is not sent more than a frame holds", async () => {
    const { gateway, online, wait } = rig();
    const device = await online();
    list(device, "x".repeat(70_000));
    wait(60_000);
    assert.equal(gateway.puts.length, 0);
    assert.equal(status(device).state, "failed");
    assert.equal(device.signedIn && device.session.connection.ready, true);
  });

  it("does not lose the device's settings when its database is restored from a backup", async () => {
    const { gateway, online, wait } = rig();
    const device = await online();
    list(device, "One");
    wait();
    const backup = gateway.profile("user-1");
    for (const name of ["Two", "Three"]) {
      list(device, name);
      wait();
    }
    gateway.lose(backup);
    device.drop();
    list(device, "Four");
    await device.connect();
    wait(20_000);
    assert.deepEqual(status(device), { state: "saved" });
    assert.deepEqual(device.lists, ["One", "Two", "Three", "Four"], "what the backup lacks, and the unsaved edit");
  });

  for (const behind of [false, true]) {
    it(`gets the settings back from two devices when it lost them all${behind ? ", the first one behind" : ""}`, async () => {
      const { gateway, online, wait } = rig();
      const [phone, desk] = [await online(), await online()];
      list(phone, "Mine");
      priority(phone, 101, 1);
      wait();
      if (behind) phone.drop();
      list(desk, "Two");
      edit(desk, (library) => mergeDepartment(library, "Fire", "Sheriff"));
      desk.session.act((now) => desk.scanner.setDelaySeconds(9, now));
      wait();
      if (!behind) phone.drop();
      desk.drop();
      gateway.lose();
      edit(phone, (library) => updateList(library, "#1", { out: [101] }));
      await phone.connect();
      wait(20_000);
      assert.equal(phone.lists[0], "Mine");
      await desk.connect();
      wait(20_000);
      for (const device of [phone, desk]) {
        assert.deepEqual(device.lists, ["Mine", "Two"]);
        assert.deepEqual([device.settings.priorities, device.settings.delaySeconds, device.scanner.deptName(101)], [{ 101: 1 }, 9, "Sheriff"]);
        assert.deepEqual(status(device), { state: "saved" });
      }
      if (!behind) assert.deepEqual(desk.scanner.library.lists[0]?.out, [101]);
      const puts = gateway.puts.length;
      wait(600_000);
      assert.equal(gateway.puts.length, puts, "they do not fight");
    });
  }

  it("that lost everything gets one copy back from devices that all ask at once", async () => {
    const { gateway, online, wait } = rig();
    const devices = [await online(), await online()];
    list(devices[0]!, "Mine");
    list(devices[0]!, "Two");
    wait();
    for (const device of devices) device.drop();
    gateway.lose();
    for (const device of devices) await device.connect();
    wait(60_000);
    for (const device of devices) assert.deepEqual([device.lists, status(device)], [["Mine", "Two"], { state: "saved" }]);
  });

  it("that lost everything keeps what a new device saved since", async () => {
    const { gateway, online, wait } = rig();
    const phone = await online();
    list(phone, "Mine");
    list(phone, "Two");
    wait();
    priority(phone, 101, 1);
    wait();
    phone.drop();
    list(phone, "Unsaved");
    gateway.lose();
    list(await online(), "New");
    wait();
    await phone.connect();
    wait(20_000);
    const { lists } = gateway.stored()["library"] as Library;
    assert.deepEqual(lists.map(({ name }) => name).toSorted(), ["Mine", "New", "Two", "Unsaved"]);
    const now = new Map(lists.map(({ name, id }) => [name, id]));
    assert.deepEqual(new Map(phone.renumbered).get("#1"), now.get("Mine"), "whoever shows a list hears of its new id");
  });
});

describe("another client's settings JSON", () => {
  it("keeps the fields it does not know, and other systems", async () => {
    const { gateway, online, wait } = rig();
    gateway.store({ version: 1, theme: { dark: true }, systems: { Elsewhere: { library: { version: 9 } }, [SYSTEM]: { focus: [1], priorities: { 101: 1, 102: 9 }, avoids: "none" } } });
    const device = await online();
    assert.deepEqual([device.settings.priorities, device.settings.avoids], [{ 101: 1 }, {}]);
    list(device, "Local");
    wait();
    const settings = gateway.profile("user-1").settings as Record<string, Record<string, unknown>>;
    assert.deepEqual(settings["theme"], { dark: true });
    assert.deepEqual(settings["systems"]?.["Elsewhere"], { library: { version: 9 } });
    assert.deepEqual(gateway.stored()["focus"], [1]);
    assert.equal(gateway.profile("user-1").version, 2);
  });

  for (const settings of [{ version: 2, systems: {} }, { version: 1, systems: { [SYSTEM]: { library: { version: 2 } } } }, "?", { systems: {} }]) {
    it(`never writes over ${JSON.stringify(settings)}`, async () => {
      const { gateway, page, wait } = rig();
      gateway.store(settings);
      const browser = used();
      const device = page(browser);
      await device.connect();
      drain([device]);
      list(device, "Kept");
      wait(60_000);
      assert.equal(status(device).state, "failed");
      assert.equal(gateway.puts.length, 0);
      assert.deepEqual(device.lists, ["Before", "Kept"]);
      device.close();
      gateway.store({ version: 1, systems: {} });
      const later = page(browser);
      await later.connect();
      wait();
      assert.deepEqual(gateway.puts.length, 1, "once it can read them the edits are saved");
      assert.deepEqual(later.lists, ["Before", "Kept"]);
    });
  }

  it("takes back an unreadable copy of its own as none", async () => {
    const { online } = rig();
    for (const text of ["nope", "[]", JSON.stringify({ [SYSTEM]: { version: 1, base: null, mine: { library: { version: 7 } } } }), JSON.stringify({ [SYSTEM]: 5 })]) {
      const browser = new Browser();
      browser.storage.set(copyKey(), text);
      assert.deepEqual((await online(browser)).lists, []);
    }
  });
});

describe("a server without profiles", () => {
  it("answering unsupported leaves everything on the device, as without signing in", async () => {
    const { gateway, page, wait } = rig();
    gateway.instead = (command) => ({ type: "unsupported", command: command.type });
    const browser = used();
    const [a, b] = [page(browser), page(browser)];
    for (const device of [a, b]) await device.connect();
    list(a, "Early"); // before the answer
    drain([a, b]);
    list(a, "Late");
    priority(a, 102, 2);
    drain([a, b]);
    assert.deepEqual(status(a), { state: "device" });
    assert.deepEqual(loadLibrary(browser.storage, SYSTEM)?.lists.map((other) => other.name), ["Before", "Early", "Late"]);
    assert.deepEqual(loadSettings(browser.storage, SYSTEM).priorities, { 101: 1, 102: 2 });
    assert.deepEqual(b.lists, ["Before", "Early", "Late"], "and tabs follow each other's library");
    assert.equal(browser.storage.get(copyKey()), null);
    assert.equal(gateway.puts.length, 0);
    gateway.instead = null; // it keeps profiles from now on
    a.drop();
    await a.connect();
    wait();
    assert.deepEqual(status(a), { state: "saved" });
    assert.deepEqual((gateway.stored()["library"] as Library).lists.length, 3);
  });

  it("a token that names nobody brings no profile", async () => {
    const { page } = rig();
    const browser = new Browser();
    const device = page(browser, null);
    await device.connect();
    assert.ok(!device.server.commands().some((command) => command.type === "profile_get"));
    list(device, "Local");
    assert.equal(loadLibrary(browser.storage, SYSTEM)?.lists.length, 1);
    assert.deepEqual(status(device), { state: "device" });
  });
});

/** One step of a random run: the network, the clock, the tabs, a reload. */
type World = { gateway: FakeGateway; timers: FakeTimers; browsers: Browser[]; random: () => number };

const chance = (world: World, n: number) => Math.floor(world.random() * n);

async function disturb(world: World, slots: Device[]): Promise<void> {
  const slot = chance(world, slots.length);
  const device = slots[slot]!;
  const what = chance(world, 16);
  if (what < 4) device.take();
  else if (what < 8) device.receive();
  else if (what < 10) device.hear();
  else if (what < 13) {
    world.timers.advance(chance(world, 3000));
    for (const other of slots) if (other.signedIn) other.server.heartbeat();
  } else if (what === 13) {
    if (device.signedIn) device.drop();
    else await device.connect(world.random() < 0.8 ? TABLE : null);
  } else if (what === 14 && !device.signedIn) await device.connect();
  else if (what === 15 && world.random() < 0.3 && device.session.systemName !== null) {
    const browser = world.browsers.find((other) => other.tabs.includes(device))!;
    device.close();
    slots[slot] = new Device(world.gateway, browser, world.timers);
    await slots[slot].connect();
  }
}

/** Connect everybody, let everything through, and check that all agree. */
async function agree(world: World, slots: Device[], label: string): Promise<void> {
  drain(slots);
  for (const device of slots) {
    if (!device.signedIn) await device.connect();
    else device.sendTable();
  }
  pass(world.timers, slots, 120_000);
  const [first] = slots;
  for (const device of slots) {
    assert.deepEqual(status(device), { state: "saved" }, label);
    assert.ok(sameSettings(device.settings, first!.settings), `${label}: devices differ`);
    const { departments, lists, moved } = device.scanner.library;
    const ids = departments.map((department) => department.id);
    assert.equal(new Set([...ids, ...lists.map((other) => other.id)]).size, ids.length + lists.length, `${label}: an id twice`);
    for (const id of [...Object.values(moved), ...lists.flatMap((other) => other.departments)]) assert.ok(ids.includes(id), `${label}: ${id} dangles`);
    assert.deepEqual(departments.flatMap((department) => department.categories).toSorted(), ["Fire", "Sheriff", "Transit"], label);
  }
  const puts = world.gateway.puts.length;
  pass(world.timers, slots, 600_000);
  assert.equal(world.gateway.puts.length, puts, `${label}: they fight`);
}

async function world(seed: number): Promise<{ world: World; slots: Device[] }> {
  const gateway = new FakeGateway();
  const timers = new FakeTimers();
  const browsers = [new Browser(), new Browser()];
  // Two tabs of one browser, and another device.
  const slots = [browsers[0]!, browsers[0]!, browsers[1]!].map((browser) => new Device(gateway, browser, timers));
  for (const device of slots) await device.connect();
  return { world: { gateway, timers, browsers, random: seeded(seed) }, slots };
}

describe("random runs of two devices, one with two tabs", () => {
  it("end the same, with no edit lost", async () => {
    for (let seed = 1; seed <= 200; seed += 1) {
      const { world: w, slots } = await world(seed);
      // Each page edits its own things; what each should be in the end.
      const priorities = new Map<number, number>();
      const avoided = new Map<number, boolean>();
      const places = new Map<number, string>();
      const lists = new Map<string, number[] | null>();
      for (let step = 0; step < 120; step += 1) {
        if (w.random() < 0.75) {
          await disturb(w, slots);
          continue;
        }
        const slot = chance(w, slots.length);
        const device = slots[slot]!;
        const talkgroup = 1000 * (slot + 1) + chance(w, 3);
        const mine = [...lists].filter(([name, out]) => name.startsWith(`${slot}:`) && out !== null).map(([name]) => name);
        const name = mine[chance(w, mine.length)];
        const id = device.scanner.library.lists.find((other) => other.name === name)?.id ?? "";
        const what = chance(w, 6);
        if (what === 0) {
          const level = chance(w, 3);
          priorities.set(talkgroup, level);
          priority(device, talkgroup, level);
        } else if (what === 1) {
          const on = w.random() < 0.6;
          avoided.set(talkgroup, on);
          device.session.act((now) => (on ? device.scanner.avoid(talkgroup, "always", now) : device.scanner.unavoid(talkgroup, now)));
        } else if (what === 2) {
          lists.set(`${slot}:${step}`, []);
          list(device, `${slot}:${step}`);
        } else if (what === 3 && name !== undefined) {
          lists.set(name, [step]);
          edit(device, (library) => updateList(library, id, { out: [step] }));
        } else if (what === 4 && name !== undefined) {
          lists.set(name, null);
          edit(device, (library) => removeList(library, id));
        } else if (what === 5) {
          places.set(talkgroup, `D${slot}:${step}`);
          edit(device, (library) => splitDepartment(library, "Fire", [talkgroup], `D${slot}:${step}`).library);
        }
      }
      await agree(w, slots, `seed ${seed}`);
      const { scanner, settings } = slots[0]!;
      for (const [talkgroup, level] of priorities) assert.equal(scanner.priority(talkgroup), level, `seed ${seed}: priority of ${talkgroup}`);
      for (const [talkgroup, on] of avoided) assert.equal(talkgroup in settings.avoids, on, `seed ${seed}: avoid of ${talkgroup}`);
      for (const [talkgroup, name] of places) assert.equal(departmentName(scanner.library, scanner.library.moved[talkgroup] ?? ""), name, `seed ${seed}: place of ${talkgroup}`);
      const kept = [...lists].flatMap(([name, out]) => (out === null ? [] : [[name, out]]));
      const have = scanner.library.lists.map((other) => [other.name, other.out]);
      assert.deepEqual(have.toSorted(), kept.toSorted(), `seed ${seed}: lists`);
      for (const device of slots) device.session.stop();
    }
  });

  it("end the same, whole and settled, when they change the same things and the gateway loses its database", async () => {
    for (let seed = 1; seed <= 200; seed += 1) {
      const { world: w, slots } = await world(seed + 1000);
      let backup = w.gateway.profile("user-1");
      for (let step = 0; step < 120; step += 1) {
        if (w.random() < 0.7) {
          await disturb(w, slots);
          if (w.random() < 0.02) {
            // The database is gone, or back at an older state.
            const now = w.gateway.profile("user-1");
            w.gateway.lose(w.random() < 0.5 ? backup : undefined);
            backup = now;
            for (const device of slots) if (device.signedIn) device.drop();
          }
          continue;
        }
        const device = slots[chance(w, slots.length)]!;
        const { library } = device.scanner;
        const pickOne = <T>(items: readonly T[]) => items[chance(w, items.length)];
        const [from, to, any] = [pickOne(library.departments)?.id ?? "", pickOne(library.departments)?.id ?? "", pickOne(library.lists)?.id ?? ""];
        const talkgroup = pickOne(TABLE)!.talkgroup;
        const changes: ((library: Library) => Library)[] = [
          (now) => mergeDepartment(now, from, to),
          (now) => splitDepartment(now, from, [talkgroup], `S${step}`).library,
          (now) => updateDepartment(now, from, { name: `N${step}` }),
          (now) => moveTalkgroups(now, [talkgroup], to),
          (now) => reorderDepartment(now, from, 1),
          (now) => addList(now, `L${step}`).library,
          (now) => updateList(now, any, { departments: [from, to].filter((id, index, ids) => id !== "" && ids.indexOf(id) === index), enabled: true }),
          (now) => removeList(now, any),
          (now) => reorderList(now, any, -1),
        ];
        if (w.random() < 0.8) edit(device, pickOne(changes)!);
        else priority(device, talkgroup, chance(w, 3));
      }
      await agree(w, slots, `seed ${seed}`);
      for (const device of slots) device.session.stop();
    }
  });
});
