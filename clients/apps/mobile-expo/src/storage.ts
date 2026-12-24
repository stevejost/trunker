// client-core's KeyValueStorage on the phone's disk: settings, the library
// and the chosen server outlive the app and a restart of the phone.
// Secrets are kept elsewhere (secrets.ts).

import type { KeyValueStorage } from "@trunker/client-core";

/** The part of expo-sqlite/kv-store used here. */
export type SyncItems = {
  getItemSync(key: string): string | null;
  setItemSync(key: string, value: string): void;
  removeItemSync(key: string): unknown;
};

/** Any call may throw, as the interface allows: a full or damaged disk. */
export class PhoneStorage implements KeyValueStorage {
  readonly #items: SyncItems;

  constructor(items: SyncItems) {
    this.#items = items;
  }

  get(key: string): string | null {
    return this.#items.getItemSync(key);
  }

  set(key: string, value: string): void {
    this.#items.setItemSync(key, value);
  }

  remove(key: string): void {
    this.#items.removeItemSync(key);
  }
}
