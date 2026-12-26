// What Clerk's SDK keeps in the secure storage, and deleting it: also what
// the SDK's own store has left, in its way of storing it.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { CREDENTIAL_KEY, clerkItems, clerkResourceCache, clerkTokenCache, forgetClerkCache, forgetOldClerkCache } from "../src/clerk-cache.ts";
import { publishableKey } from "../src/clerk-auth.ts";

const ISSUER = "https://clerk.scanner.example";
/** As the SDK's ResourceCache.js names its items. */
const SUFFIX = publishableKey(ISSUER).split("=").join("");
const CLIENT = `__clerk_cache_client_${SUFFIX}`;
const TOKEN = `__clerk_cache_session_jwt_${SUFFIX}`;
const ENVIRONMENT = `__clerk_cache_environment_${SUFFIX}`;

/** As the SDK's own resource-cache.js wrote one value into one slot. */
function writeOld(kept: Map<string, string>, name: string, slot: string, chunks: string[]): void {
  chunks.forEach((chunk, index) => kept.set(`${name}-${slot}-chunk-${index}`, chunk));
  kept.set(`${name}-${slot}-metadata`, JSON.stringify({ totalChunks: chunks.length }));
  kept.set(`${name}-${slot}-complete`, "true");
  kept.set(`${name}-latest`, slot);
}

function phone() {
  const kept = new Map<string, string>([["other", "1"]]);
  const items = {
    getItemAsync: async (name: string) => kept.get(name) ?? null,
    setItemAsync: async (name: string, value: string) => void kept.set(name, value),
    deleteItemAsync: async (name: string) => void kept.delete(name),
  };
  return { kept, items };
}

describe("the SDK's token cache", () => {
  it("keeps, gives back and deletes the credential", async () => {
    const { kept, items } = phone();
    const cache = clerkTokenCache(items, () => false);
    await cache.saveToken(CREDENTIAL_KEY, "credential");
    assert.equal(kept.get(CREDENTIAL_KEY), "credential");
    assert.equal(await cache.getToken(CREDENTIAL_KEY), "credential");
    await cache.clearToken(CREDENTIAL_KEY);
    assert.equal(await cache.getToken(CREDENTIAL_KEY), null);
  });

  it("deletes one that cannot be read any more, but not while the phone may be locked", async () => {
    const { kept, items } = phone();
    kept.set(CREDENTIAL_KEY, "credential");
    const broken = { ...items, getItemAsync: () => Promise.reject(new Error("keystore")) };
    await assert.rejects(clerkTokenCache(broken, () => true).getToken(CREDENTIAL_KEY), /keystore/);
    let asked = 0;
    await assert.rejects(clerkTokenCache(broken, () => (asked += 1) > 1).getToken(CREDENTIAL_KEY), /keystore/, "locked meanwhile");
    assert.equal(kept.has(CREDENTIAL_KEY), true);
    assert.equal(await clerkTokenCache(broken, () => false).getToken(CREDENTIAL_KEY), null);
    assert.equal(kept.has(CREDENTIAL_KEY), false);
  });
});

describe("the SDK's resource cache", () => {
  it("keeps the value set last, though an earlier write is slower or fails", async () => {
    const { kept, items } = phone();
    const waits = [20, 0];
    const slow = {
      ...items,
      setItemAsync: async (name: string, value: string) => {
        await new Promise((resolve) => setTimeout(resolve, waits.shift()));
        if (value === "bad") throw new Error("keystore");
        kept.set(name, value);
      },
    };
    const cache = clerkResourceCache(slow);
    await Promise.all([cache.set(CLIENT, "first"), assert.rejects(cache.set(CLIENT, "bad"), /keystore/), cache.set(CLIENT, "last")]);
    assert.equal(await cache.get(CLIENT), "last");
  });
});

describe("clerkItems", () => {
  it("names all that is kept for an instance", () => {
    assert.deepEqual(clerkItems(ISSUER), [CREDENTIAL_KEY, "trunker.signed-out.clerk.scanner.example", CLIENT, TOKEN, ENVIRONMENT]);
  });
});

describe("forgetClerkCache", () => {
  it("deletes the user and the token, and nothing else", async () => {
    const { kept, items } = phone();
    for (const name of [CLIENT, TOKEN, ENVIRONMENT]) kept.set(name, "cached");
    await forgetClerkCache(items, ISSUER, async () => {});
    assert.deepEqual([...kept.keys()], ["other", ENVIRONMENT]);
  });

  it("deletes what the SDK was still writing", async () => {
    const { kept, items } = phone();
    let writes = 1;
    await forgetClerkCache(items, ISSUER, async () => {
      if (writes-- > 0) kept.set(CLIENT, "late");
    });
    assert.deepEqual([...kept.keys()], ["other"]);
  });

  it("ends, though something writes for ever, and passes on a failure", async () => {
    const { kept, items } = phone();
    await forgetClerkCache(items, ISSUER, async () => void kept.set(CLIENT, "again"));
    await assert.rejects(forgetClerkCache({ ...items, deleteItemAsync: () => Promise.reject(new Error("keystore")) }, ISSUER, async () => {}), /keystore/);
  });
});

describe("forgetOldClerkCache", () => {
  it("deletes both copies of everything the SDK's own store kept, and nothing else", async () => {
    const { kept, items } = phone();
    writeOld(kept, CLIENT, "A", ["a", "b", "c"]);
    writeOld(kept, CLIENT, "B", ["d"]);
    kept.set(`${CLIENT}-B-chunk-1`, "of a write cut short");
    kept.delete(`${CLIENT}-A-chunk-0`); // a gap must not end the search
    writeOld(kept, TOKEN, "B", ["token"]);
    writeOld(kept, ENVIRONMENT, "A", ["settings"]);
    await forgetOldClerkCache(items, ISSUER);
    assert.deepEqual([...kept.keys()], ["other"]);
  });
});
