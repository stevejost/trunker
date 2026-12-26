// Bringing the secure storage to what this version keeps there, once.
// Earlier ones kept items on iOS that go into backups and on to other
// devices, and an item stays so until it is written again. No native code,
// for the tests.

import type { KeyValueStorage } from "@trunker/client-core";

import type { SecureItems } from "./secrets.ts";
import { savedServer } from "./server.ts";

/** Set in the app's own storage once it is done; that goes with the app, but iOS keeps the secure items. */
const DONE_KEY = "trunker.mobile.v1.secure-items";
const DONE = "this-device-only";

/**
 * Write the items called `names` again, and `forgetOld` what is not kept
 * any more. Without a chosen server the app is newly installed (Change
 * server forgets the items itself), and what an earlier install left is
 * deleted. Rejects when the storage fails: to be tried at the next start.
 */
export async function upgradeSecureItems(storage: KeyValueStorage, items: SecureItems, names: readonly string[], forgetOld: () => Promise<void>): Promise<void> {
  if (storage.get(DONE_KEY) !== null) return;
  const keep = savedServer(storage) !== null;
  for (const name of names) {
    const value = keep ? await items.getItemAsync(name) : null;
    if (value === null) await items.deleteItemAsync(name);
    else await items.setItemAsync(name, value);
  }
  await forgetOld();
  storage.set(DONE_KEY, DONE);
}
