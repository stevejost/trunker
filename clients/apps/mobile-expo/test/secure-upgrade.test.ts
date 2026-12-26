// The secure storage after an update of the app, and after a new install:
// nothing is left that a backup could take to another device.

import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { describe, it } from "node:test";

import { MemoryStorage } from "@trunker/client-core";

import { clerkItems, forgetOldClerkCache } from "../src/clerk-cache.ts";
import { PLACES } from "../src/secrets.ts";
import { upgradeSecureItems } from "../src/secure-upgrade.ts";
import { parseServer, saveServer } from "../src/server.ts";

const ISSUER = "https://clerk.scanner.example";
const NAMES = [...PLACES, ...clerkItems(ISSUER)];
const [TOKENS = "", PENDING = "", CREDENTIAL = "", SIGNED_OUT = "", CLIENT = ""] = NAMES;

/** A Keychain whose items were all written by an earlier version; what is written now stays on this device. */
function phone(old: Record<string, string>, server: string | null = "scanner.example") {
  const kept = new Map(Object.entries(old).map(([name, value]) => [name, { value, thisDeviceOnly: false }]));
  const items = {
    getItemAsync: async (name: string) => kept.get(name)?.value ?? null,
    setItemAsync: async (name: string, value: string) => void kept.set(name, { value, thisDeviceOnly: true }),
    deleteItemAsync: async (name: string) => void kept.delete(name),
  };
  const storage = new MemoryStorage();
  if (server !== null) saveServer(storage, parseServer(server));
  const upgrade = (on = items) => upgradeSecureItems(storage, on, NAMES, () => forgetOldClerkCache(on, ISSUER));
  return { kept, items, upgrade };
}

const OLD = {
  [TOKENS]: "tokens",
  [CREDENTIAL]: "credential",
  [SIGNED_OUT]: "1",
  [`${CLIENT}-latest`]: "A",
  [`${CLIENT}-A-chunk-0`]: "user",
  [`${CLIENT}-A-metadata`]: '{"totalChunks":1}',
  [`${CLIENT}-A-complete`]: "true",
};

describe("upgradeSecureItems", () => {
  it("writes the sign-ins again for this device only, and deletes the SDK's old cache", async () => {
    const { kept, upgrade } = phone(OLD);
    await upgrade();
    assert.deepEqual(Object.fromEntries(kept), {
      [TOKENS]: { value: "tokens", thisDeviceOnly: true },
      [CREDENTIAL]: { value: "credential", thisDeviceOnly: true },
      [SIGNED_OUT]: { value: "1", thisDeviceOnly: true },
    });
    assert.equal(kept.has(PENDING), false, "nothing is made up");
  });

  it("does so once", async () => {
    const { kept, items, upgrade } = phone(OLD);
    await upgrade();
    const untouched = () => assert.fail("used the secure storage again");
    await upgrade({ ...items, getItemAsync: untouched, setItemAsync: untouched, deleteItemAsync: untouched });
    assert.equal(kept.get(TOKENS)?.value, "tokens");
  });

  it("is tried again after a failure, and loses nothing", async () => {
    const { kept, items, upgrade } = phone(OLD);
    await assert.rejects(upgrade({ ...items, setItemAsync: () => Promise.reject(new Error("keystore")) }), /keystore/);
    assert.equal(kept.size, Object.keys(OLD).length);
    await upgrade();
    assert.equal([...kept.values()].every(({ thisDeviceOnly }) => thisDeviceOnly), true);
  });

  it("deletes what an earlier install left", async () => {
    const { kept, upgrade } = phone({ ...OLD, [CLIENT]: "user" }, null);
    await upgrade();
    assert.deepEqual([...kept.keys()], []);
  });
});

describe("the app's source", () => {
  it("knows one Keychain class, and none of the SDK's own stores", () => {
    const folder = new URL("../src/", import.meta.url);
    const files = readdirSync(folder, { recursive: true, encoding: "utf8" }).filter((name) => /\.tsx?$/.test(name));
    const source = files.map((name) => readFileSync(new URL(name, folder), "utf8")).join("\n");
    const classes = source.match(/SecureStore\.[A-Z_]{4,}/g);
    assert.deepEqual(classes, ["SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY"]);
    assert.doesNotMatch(source, /@clerk\/expo\/(token-cache|resource-cache|secure-store)/);
  });
});
