// Deleting the SDK's cached user, through the SDK's own way of storing it.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { forgetClerkCache } from "../src/clerk-cache.ts";

const KEY = "pk_live_abc=";

/** As resource-cache.js writes one value into one slot. */
function write(kept: Map<string, string>, name: string, slot: string, chunks: string[]): void {
  chunks.forEach((chunk, index) => kept.set(`${name}-${slot}-chunk-${index}`, chunk));
  kept.set(`${name}-${slot}-metadata`, JSON.stringify({ totalChunks: chunks.length }));
  kept.set(`${name}-${slot}-complete`, "true");
  kept.set(`${name}-latest`, slot);
}

function phone() {
  const kept = new Map<string, string>([["__clerk_cache_environment_pk_live_abc-latest", "A"], ["other", "1"]]);
  const left = [...kept.keys()];
  const items = { getItemAsync: async (name: string) => kept.get(name) ?? null, deleteItemAsync: async (name: string) => void kept.delete(name) };
  return { kept, left, items };
}

describe("forgetClerkCache", () => {
  it("deletes both copies of the user and of the token, and nothing else", async () => {
    const { kept, left, items } = phone();
    write(kept, "__clerk_cache_client_pk_live_abc", "A", ["a", "b", "c"]);
    write(kept, "__clerk_cache_client_pk_live_abc", "B", ["d"]);
    kept.set("__clerk_cache_client_pk_live_abc-B-chunk-1", "of a write cut short");
    kept.delete("__clerk_cache_client_pk_live_abc-A-chunk-0"); // a gap must not end the search
    write(kept, "__clerk_cache_session_jwt_pk_live_abc", "B", ["token"]);
    await forgetClerkCache(items, KEY, async () => {});
    assert.deepEqual([...kept.keys()], left);
  });

  it("deletes what the SDK was still writing", async () => {
    const { kept, left, items } = phone();
    let writes = 1;
    await forgetClerkCache(items, KEY, async () => {
      if (writes-- > 0) write(kept, "__clerk_cache_client_pk_live_abc", "A", ["late"]);
    });
    assert.deepEqual([...kept.keys()], left);
  });

  it("ends, though something writes for ever, and passes on a failure", async () => {
    const { kept, items } = phone();
    await forgetClerkCache(items, KEY, async () => write(kept, "__clerk_cache_client_pk_live_abc", "A", ["again"]));
    await assert.rejects(forgetClerkCache({ ...items, deleteItemAsync: () => Promise.reject(new Error("keystore")) }, KEY, async () => {}), /keystore/);
  });
});
