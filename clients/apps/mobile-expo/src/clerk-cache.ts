// Deleting what Clerk's SDK caches of the signed-in user. Its own store
// (resource-cache.js) can only overwrite, does not say when it has
// written, and leaves the older of its two copies. No React and no native
// code, for the tests.

import { isObject, parseJson } from "@trunker/auth";

import type { SecureItems } from "./secrets.ts";

/** The SDK's caches that hold the user: who they are, and their last token. */
const CACHES = ["__clerk_cache_client", "__clerk_cache_session_jwt"];

/** The SDK's store keeps two copies of each value. */
const SLOTS = ["A", "B"];

/** Time for a write the SDK has begun to end, in ms, and how often to look again. */
const SETTLE_MS = 200;
const MOST_PASSES = 5;

type Items = Pick<SecureItems, "getItemAsync" | "deleteItemAsync">;

/**
 * Delete the user's data cached for the instance with `publishableKey`.
 * The SDK may be writing it at this moment, so this looks again until
 * nothing new has come.
 */
export async function forgetClerkCache(items: Items, publishableKey: string, wait: (ms: number) => Promise<void>): Promise<void> {
  const suffix = publishableKey.replaceAll("=", "");
  for (let pass = 0; pass < MOST_PASSES; pass += 1) {
    let found = false;
    for (const name of CACHES) found = (await forgetValue(items, `${name}_${suffix}`)) || found;
    if (!found && pass > 0) return;
    await wait(SETTLE_MS);
  }
}

/** Whether there was anything to delete. */
async function forgetValue(items: Items, key: string): Promise<boolean> {
  let found = false;
  const forget = async (name: string): Promise<boolean> => {
    if ((await items.getItemAsync(name)) === null) return false;
    await items.deleteItemAsync(name);
    found = true;
    return true;
  };
  await forget(`${key}-latest`);
  for (const slot of SLOTS) {
    const copy = `${key}-${slot}`;
    const metadata = parseJson(await items.getItemAsync(`${copy}-metadata`));
    const chunks = isObject(metadata) && typeof metadata["totalChunks"] === "number" ? metadata["totalChunks"] : 0;
    await forget(`${copy}-complete`);
    await forget(`${copy}-metadata`);
    // A write cut short may have left more chunks than the metadata says.
    for (let index = 0; (await forget(`${copy}-chunk-${index}`)) || index < chunks; index += 1);
  }
  return found;
}
