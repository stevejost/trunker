// An admin editing another user's library: two scanner sessions, the
// admin's and the user's own, against a fake gateway (profile-rig.ts).

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { PROFILE_VERSION, SAVE_DELAY_MS, addList, enableList, removeList, updateList } from "../src/index.ts";
import type { Library } from "../src/index.ts";

import { FakeTimers } from "./fakes.ts";
import { Browser, Device, FakeGateway, SYSTEM, T0, drain, pass } from "./profile-rig.ts";

const names = (library: Library) => library.lists.map((list) => list.name).toSorted();

/** The user's device, with the list "Hers", and an admin's. */
async function rig() {
  const gateway = new FakeGateway();
  const timers = new FakeTimers();
  const online = async (user: string, role: "listener" | "admin") => {
    const device = new Device(gateway, new Browser(), timers, { user });
    device.role = role;
    await device.connect();
    drain(gateway.devices);
    return device;
  };
  const wait = (ms = SAVE_DELAY_MS) => pass(timers, gateway.devices, ms);
  const user = await online("user-1", "listener");
  const edit = (device: Device, change: (library: Library) => Library) => device.session.act((now) => device.scanner.changeLibrary(change, now));
  edit(user, (library) => addList(library, "Hers").library);
  wait();
  const admin = await online("admin-1", "admin");
  const { others } = admin.session;
  const open = () => {
    admin.session.showOther("user-1");
    drain(gateway.devices);
    return others.open!;
  };
  /** Edit the open library, and press Save. */
  const save = (change: (library: Library) => Library) => {
    others.open!.scanner.changeLibrary(change, T0);
    others.save();
  };
  return { gateway, user, admin, others, online, wait, edit, open, save };
}

describe("another user's library", () => {
  it("is for admins: only they ask who there is", async () => {
    const { user, others, gateway } = await rig();
    assert.deepEqual(others.users, [{ user: "user-1" }]);
    assert.equal(user.session.others.users, null);
    others.name("user-1", "Kitchen");
    drain(gateway.devices);
    assert.deepEqual(others.users, [{ user: "user-1", name: "Kitchen" }]);
    gateway.instead = () => ({ type: "user_failed", reason: "too long" });
    others.name("user-1", "x");
    drain(gateway.devices);
    assert.equal(others.nameProblem, "too long");
  });

  it("is edited apart from the admin's own, and reaches the user at Save", async () => {
    const { gateway, user, admin, open, save, wait, edit } = await rig();
    edit(admin, (library) => addList(library, "Admin's").library);
    const other = open();
    assert.deepEqual([other.state.at, names(other.scanner.library)], ["ready", ["Hers"]]);
    assert.equal(other.unsaved, false, "departments the table made are no edits");
    save((library) => enableList(addList(library, "New").library, "#1", true));
    assert.equal(other.state.at, "saving");
    drain(gateway.devices);
    assert.deepEqual([other.state.at, other.unsaved], ["ready", false]);
    assert.deepEqual(user.lists.toSorted(), ["Hers", "New"]);
    assert.equal(user.scanner.library.lists.find((list) => list.name === "Hers")?.enabled, true);
    wait();
    assert.deepEqual(admin.lists, ["Admin's"]);
    // Again, from what the first save left.
    save((library) => removeList(library, "#1"));
    drain(gateway.devices);
    assert.deepEqual(user.lists, ["New"], "a deletion is not taken for a loss at the server");
  });

  it("keeps what the user edits at the same time, on either side", async () => {
    const { gateway, user, admin, open, save, wait, edit } = await rig();
    const other = open();
    // Saved by the user after the admin read it.
    edit(user, (library) => addList(library, "Meanwhile").library);
    wait();
    // Not saved yet when the admin's save comes.
    edit(user, (library) => updateList(library, "#1", { name: "Renamed" }));
    save((library) => addList(library, "Admin's").library);
    drain(gateway.devices);
    wait();
    assert.deepEqual(user.lists.toSorted(), ["Admin's", "Meanwhile", "Renamed"]);
    assert.deepEqual(admin.otherRenumbered, [["#2", "#3"]], "both had made a #2");
    assert.deepEqual(names(other.scanner.library), ["Admin's", "Hers", "Meanwhile"]);
    assert.deepEqual(names(open().scanner.library), ["Admin's", "Meanwhile", "Renamed"]);
  });

  it("is saved once when the connection breaks, whether or not the save arrived", async () => {
    for (const arrived of [true, false]) {
      const { gateway, user, admin, others, open, save } = await rig();
      const other = open();
      save((library) => addList(library, "Admin's").library);
      if (arrived) while (admin.take());
      admin.drop();
      assert.deepEqual(other.state, { at: "failed", reason: "the connection was lost" });
      assert.equal(other.unsaved, true);
      await admin.connect();
      drain(gateway.devices);
      assert.equal(others.open, other, "the edits are still there");
      assert.deepEqual([other.state.at, other.unsaved], ["ready", false]);
      assert.deepEqual(user.lists.toSorted(), ["Admin's", "Hers"], `arrived: ${arrived}`);
    }
  });

  it("is not lost when the server cannot save it: Save tries again", async () => {
    const { gateway, user, others, open, save } = await rig();
    const other = open();
    gateway.instead = () => ({ type: "user_failed", reason: "try again" });
    save((library) => addList(library, "First").library);
    drain(gateway.devices);
    assert.deepEqual([other.state, other.unsaved], [{ at: "failed", reason: "try again" }, true]);
    gateway.instead = null;
    save((library) => addList(library, "Second").library);
    drain(gateway.devices);
    assert.equal(other.state.at, "ready");
    assert.deepEqual(user.lists.toSorted(), ["First", "Hers", "Second"]);
    others.show(null, SYSTEM, []);
    assert.equal(others.open, null);
  });

  it("can be the first library of a user who has none, and leaves one it cannot read alone", async () => {
    const { gateway, admin, others, online, wait } = await rig();
    await online("user-2", "listener");
    admin.session.showOther("user-2");
    drain(gateway.devices);
    const other = others.open!;
    assert.deepEqual([other.state.at, other.unsaved, other.scanner.library.departments.length], ["ready", false, 3]);
    other.scanner.changeLibrary((library) => addList(library, "First").library, T0);
    others.save();
    drain(gateway.devices);
    wait();
    assert.deepEqual(gateway.devices.find((device) => device.user === "user-2")?.lists, ["First"]);

    gateway.store({ version: PROFILE_VERSION + 1 }, "user-3");
    admin.session.showOther("user-3");
    drain(gateway.devices);
    assert.equal(others.open?.state.at, "failed");
    others.save();
    drain(gateway.devices);
    assert.equal(gateway.profile("user-3").version, 1);
  });

  it("closes when the admin signs out, or is one no more", async () => {
    const { gateway, admin, others, open } = await rig();
    open();
    admin.role = "listener";
    admin.server.send({ type: "signed_in", role: "listener" });
    assert.deepEqual([others.open, others.users], [null, null]);
    admin.role = "admin";
    admin.server.send({ type: "signed_in", role: "admin" });
    drain(gateway.devices);
    open();
    admin.signOut();
    assert.deepEqual([others.open, others.users], [null, null]);
  });
});
