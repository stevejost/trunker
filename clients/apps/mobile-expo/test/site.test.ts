// The server the app is on: remembered over restarts, changed on request,
// and kept when something fails.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { AuthConfig } from "@trunker/auth";
import { MemoryStorage } from "@trunker/client-core";
import { UNSAVED_QUESTION } from "@trunker/scanner-web/sign-in.ts";

import { REVOKE_WAIT_MS, SiteStore } from "../src/site.ts";
import type { RunningSite, SiteParts } from "../src/site.ts";
import { PhoneStorage } from "../src/storage.ts";

const SERVER = "https://scanner.example";
const configOf = (server: URL): AuthConfig => ({ issuer: "https://id.example", client_id: "app", resource: server.origin });

type Options = { storage?: MemoryStorage; saved?: boolean; answers?: boolean; revoked?: () => Promise<void> } & Partial<SiteParts>;

/** One run of the app. */
function rig(options: Options = {}) {
  const { storage = new MemoryStorage(), saved = true, answers = true, revoked = async () => void done.push("revoked"), ...parts } = options;
  const done: string[] = [];
  const site = {
    store: { session: { saveNow: async () => (done.push("save"), saved) } },
    signIn: { signOutNow: async () => void done.push("sign out") },
    auth: { revoked },
  } as unknown as RunningSite;
  const store = new SiteStore({
    storage,
    own: { server: "", issuer: "" },
    readConfig: async (server) => (done.push(`ask ${server.host}`), configOf(server)),
    run: async (server) => (done.push(`run ${server.host}`), site),
    ask: async (question) => (done.push(question), answers),
    tell: (title, message) => done.push(`${title}: ${message}`),
    forget: async () => void done.push("forget"),
    reload: async () => void done.push("reload"),
    wait: () => new Promise(() => {}), // for ever
    ...parts,
  });
  return { store, storage, done };
}

const CHANGE = "Sign out and choose another server?";

describe("the first run", () => {
  it("asks for the server, starting with the build's", async () => {
    const { store, done } = rig({ own: { server: SERVER, issuer: "" } });
    await store.begin();
    assert.deepEqual(store.stage, { at: "server", address: SERVER, error: null });
    assert.deepEqual(done, []);
  });

  it("connects, and never asks again", async () => {
    const first = rig();
    await first.store.begin();
    await first.store.connect(" scanner.example/app/ ");
    assert.equal(first.store.stage.at, "running");
    const second = rig({ storage: first.storage, own: { server: "https://other.example", issuer: "" } });
    await second.store.begin();
    assert.equal(second.store.stage.at, "running");
    assert.deepEqual(second.done, ["ask scanner.example", "run scanner.example"]);
  });

  it("says why an address will not do, and keeps nothing", async () => {
    const { store, storage } = rig({ readConfig: () => Promise.reject(new Error("socket hang up")) });
    await assert.rejects(store.connect("two words"), /not a server address/);
    await assert.rejects(store.connect("http://scanner.example"), /https/);
    await assert.rejects(store.connect(SERVER), /^Error: The server does not answer$/);
    const none = rig({ readConfig: async () => null });
    await assert.rejects(none.store.connect(SERVER), /no sign-in/);
    const copied = rig({ readConfig: async () => configOf(new URL("https://other.example")) });
    await assert.rejects(copied.store.connect(SERVER), /another server/);
    for (const kept of [storage, none.storage, copied.storage]) assert.equal(kept.get("trunker.mobile.v1.server"), null);
    assert.equal(store.stage.at, "server");
  });

  it("refuses another server that names the build's provider, before any sign-in", async () => {
    const own = { server: "https://own.example", issuer: "https://id.example" };
    for (const extra of [{}, { token_template: "trunker" }]) {
      const parts = { own, readConfig: async (server: URL) => ({ ...configOf(server), ...extra }) };
      const { store, storage, done } = rig(parts);
      await assert.rejects(store.connect(SERVER), /belongs to another server/);
      assert.equal(storage.get("trunker.mobile.v1.server"), null);
      storage.set("trunker.mobile.v1.server", SERVER); // chosen in an earlier version
      const later = rig({ ...parts, storage });
      await later.store.begin();
      assert.deepEqual(later.store.stage, { at: "server", address: SERVER, error: "This sign-in belongs to another server" });
      assert.deepEqual([done, later.done], [[], []], "nothing was run");
      await store.connect(own.server);
      assert.deepEqual(done, ["run own.example"]);
    }
  });

  it("goes on when the phone cannot keep the address, and says so", async () => {
    const storage = new MemoryStorage();
    storage.set = () => {
      throw new Error("disk full");
    };
    const { store, done } = rig({ storage });
    await store.connect(SERVER);
    assert.equal(store.stage.at, "running");
    assert.match(done.at(-1) ?? "", /not saved/);
  });
});

describe("a restart", () => {
  const remembered = () => {
    const storage = new MemoryStorage();
    storage.set("trunker.mobile.v1.server", SERVER);
    return storage;
  };

  it("waits for a server that does not answer yet, and never asks for another", async () => {
    let tries = 0;
    const stages: string[] = [];
    const { store } = rig({
      storage: remembered(),
      wait: async () => {},
      readConfig: async (server) => {
        tries += 1;
        if (tries < 3) throw new Error("no network");
        return configOf(server);
      },
    });
    store.subscribe(() => stages.push(store.stage.at === "connecting" ? `connecting, silent: ${store.stage.silent}` : store.stage.at));
    await store.begin();
    assert.deepEqual(stages, ["connecting, silent: false", "connecting, silent: true", "connecting, silent: true", "running"]);
  });

  it("asks again, with the reason and the address, when the server's sign-in will not do", async () => {
    const { store } = rig({ storage: remembered(), readConfig: async () => null });
    await store.begin();
    assert.deepEqual(store.stage, { at: "server", address: SERVER, error: "This server has no sign-in, and the app needs one that has" });
  });
});

describe("Change server", () => {
  const running = async (options: Options = {}) => {
    const made = rig(options);
    await made.store.connect(SERVER);
    made.done.length = 0;
    return made;
  };
  const kept = (storage: MemoryStorage) => storage.get("trunker.mobile.v1.server");

  it("saves, signs out, forgets everything, and starts anew once the sign-in is revoked", async () => {
    const { store, storage, done } = await running();
    await store.changeServer();
    assert.deepEqual(done, [CHANGE, "save", "sign out", "forget", "revoked", "reload"]);
    assert.equal(kept(storage), null);
    const next = rig({ storage });
    await next.store.begin();
    assert.equal(next.store.stage.at, "server");
  });

  it("does not wait for a provider that does not answer longer than its limit", async () => {
    const waits: number[] = [];
    const { store, done } = await running({ revoked: () => new Promise(() => {}), wait: async (ms) => void waits.push(ms) });
    await store.changeServer();
    assert.deepEqual(waits, [REVOKE_WAIT_MS]);
    assert.equal(done.at(-1), "reload");
  });

  it("changes nothing when the user declines", async () => {
    const { store, storage, done } = await running({ answers: false });
    await store.changeServer();
    assert.deepEqual(done, [CHANGE]);
    assert.equal(kept(storage), SERVER);
  });

  it("asks about edits it cannot save, and stays when the user would rather", async () => {
    const asked: string[] = [];
    const { store, storage, done } = await running({ saved: false, ask: async (question) => (asked.push(question), question === CHANGE) });
    await store.changeServer();
    assert.deepEqual(asked, [CHANGE, UNSAVED_QUESTION]);
    assert.deepEqual(done, ["save"]);
    assert.equal(kept(storage), SERVER);
  });

  it("keeps the server, and says so, when the secure storage fails", async () => {
    const { store, storage, done } = await running({ forget: () => Promise.reject(new Error("The secure storage failed.")) });
    await store.changeServer();
    assert.equal(done.at(-1), "The server was not changed: The secure storage failed.");
    assert.equal(kept(storage), SERVER);
    done.length = 0;
    await store.changeServer(); // it can be tried again
    assert.equal(done[0], CHANGE);
  });

  it("works before the server ever answered, and once at a time", async () => {
    const storage = new MemoryStorage();
    storage.set("trunker.mobile.v1.server", SERVER);
    const { store, done } = rig({ storage, readConfig: () => new Promise(() => {}), wait: async () => {} });
    void store.begin();
    await Promise.all([store.changeServer(), store.changeServer()]);
    assert.deepEqual(done, [CHANGE, "forget", "reload"]);
    assert.equal(kept(storage), null);
  });
});

describe("Sign out", () => {
  it("saves first, and keeps the server", async () => {
    const { store, storage, done } = rig();
    await store.connect(SERVER);
    done.length = 0;
    await store.signOut();
    assert.deepEqual(done, ["save", "sign out"]);
    assert.equal(storage.get("trunker.mobile.v1.server"), SERVER);
  });

  it("asks about edits it cannot save", async () => {
    const { store, done } = rig({ saved: false, answers: false });
    await store.connect(SERVER);
    done.length = 0;
    await store.signOut();
    assert.deepEqual(done, ["save", UNSAVED_QUESTION]);
  });
});

describe("PhoneStorage", () => {
  it("keeps strings by key, and passes on a failure", () => {
    const items = new Map<string, string>();
    const storage = new PhoneStorage({
      getItemSync: (key) => items.get(key) ?? null,
      setItemSync: (key, value) => {
        if (value === "too much") throw new Error("disk full");
        items.set(key, value);
      },
      removeItemSync: (key) => items.delete(key),
    });
    assert.equal(storage.get("a"), null);
    storage.set("a", "1");
    assert.equal(storage.get("a"), "1");
    assert.throws(() => storage.set("a", "too much"), /disk full/);
    storage.remove("a");
    assert.equal(storage.get("a"), null);
  });
});
