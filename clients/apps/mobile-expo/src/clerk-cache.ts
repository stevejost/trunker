// What Clerk's SDK keeps in the phone's secure storage: its lasting
// credential, and a cache of the signed-in user. The SDK's own stores put
// both where iOS lets them into backups and on to other devices, so these
// take their place. No React and no native code, for the tests.

import { isObject, parseJson } from "@trunker/auth";

import { publishableKey } from "./clerk-auth.ts";
import type { SecureItems } from "./secrets.ts";

/** Where the SDK keeps its lasting credential in the token cache (its constants.ts). */
export const CREDENTIAL_KEY = "__clerk_client_jwt";

/** The SDK's caches that hold the user: who they are, and their last token. */
const USER_CACHES = ["__clerk_cache_client", "__clerk_cache_session_jwt"];

/** All of its caches; the third holds the instance's settings. */
const CACHES = [...USER_CACHES, "__clerk_cache_environment"];

/** The SDK's own store kept two copies of each value, in chunks. */
const SLOTS = ["A", "B"];

/** Time for a write the SDK has begun to end, in ms, and how often to look again. */
const SETTLE_MS = 200;
const MOST_PASSES = 5;

type Items = Pick<SecureItems, "getItemAsync" | "deleteItemAsync">;

/** The name the SDK gives the cache `cache` of the instance at `issuer`. */
function cacheKey(cache: string, issuer: string): string {
  return `${cache}_${publishableKey(issuer).replaceAll("=", "")}`;
}

/** Where it is kept that the user signed out of the instance at `issuer`. */
export function signedOutKey(issuer: string): string {
  return `trunker.signed-out.${new URL(issuer).host.replaceAll(":", "_")}`;
}

/** The names of all that is kept for the instance at `issuer`. */
export function clerkItems(issuer: string): string[] {
  return [CREDENTIAL_KEY, signedOutKey(issuer), ...CACHES.map((cache) => cacheKey(cache, issuer))];
}

/**
 * The SDK's token cache, on `items`. As in the SDK's own, an item that
 * cannot be read is lost and deleted, unless `mayBeLocked`: then the phone
 * may only not allow it now.
 */
export function clerkTokenCache(items: SecureItems, mayBeLocked: () => boolean) {
  return {
    getToken: async (key: string): Promise<string | null> => {
      const lockedBefore = mayBeLocked();
      try {
        return await items.getItemAsync(key);
      } catch (error) {
        if (lockedBefore || mayBeLocked()) throw error;
        await items.deleteItemAsync(key);
        return null;
      }
    },
    saveToken: (key: string, token: string): Promise<void> => items.setItemAsync(key, token),
    clearToken: (key: string): Promise<void> => items.deleteItemAsync(key),
  };
}

/** The SDK's resource cache, on `items`: one item for each value, written in the order asked for. */
export function clerkResourceCache(items: SecureItems) {
  let last: Promise<unknown> = Promise.resolve();
  return {
    get: (key: string): Promise<string | null> => items.getItemAsync(key),
    set: (key: string, value: string): Promise<void> => {
      const write = last.then(() => items.setItemAsync(key, value));
      last = write.catch(() => {});
      return write;
    },
  };
}

/**
 * Delete the user's data cached for the instance at `issuer`. The SDK may
 * be writing it at this moment, so this looks again until nothing new has
 * come.
 */
export async function forgetClerkCache(items: Items, issuer: string, wait: (ms: number) => Promise<void>): Promise<void> {
  for (let pass = 0; pass < MOST_PASSES; pass += 1) {
    let found = false;
    for (const cache of USER_CACHES) found = (await forget(items, cacheKey(cache, issuer))) || found;
    if (!found && pass > 0) return;
    await wait(SETTLE_MS);
  }
}

/** Delete what the SDK's own store cached for the instance at `issuer`, in earlier versions of the app. */
export async function forgetOldClerkCache(items: Items, issuer: string): Promise<void> {
  for (const cache of CACHES) {
    const key = cacheKey(cache, issuer);
    await forget(items, `${key}-latest`);
    for (const slot of SLOTS) {
      const copy = `${key}-${slot}`;
      const metadata = parseJson(await items.getItemAsync(`${copy}-metadata`));
      const chunks = isObject(metadata) && typeof metadata["totalChunks"] === "number" ? metadata["totalChunks"] : 0;
      // A write cut short may have left more chunks than the metadata says.
      for (let index = 0; (await forget(items, `${copy}-chunk-${index}`)) || index < chunks; index += 1);
      await forget(items, `${copy}-complete`);
      await forget(items, `${copy}-metadata`); // last: it says how many chunks to look for, should this be cut short
    }
  }
}

/** Whether there was an item `name` to delete. */
async function forget(items: Items, name: string): Promise<boolean> {
  if ((await items.getItemAsync(name)) === null) return false;
  await items.deleteItemAsync(name);
  return true;
}
