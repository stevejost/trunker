// client-core's KeyValueStorage on the browser's localStorage. The keys
// are client-core's (`trunker.scanner.v1.<system>`), the vanilla page's,
// so a browser's settings carry over between the two pages.

import type { KeyValueStorage } from "@trunker/client-core";

/** The part of the Web Storage API used here; `window.localStorage` fits it. */
export interface WebStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

/** Settings in localStorage. Reading the storage itself may throw (blocked); so may get and set, as the interface allows. */
export class LocalStorage implements KeyValueStorage {
  readonly #storage: () => WebStorage;

  /** `storage` is read on every use: a blocked localStorage throws on access, which the caller handles. */
  constructor(storage: () => WebStorage = () => window.localStorage) {
    this.#storage = storage;
  }

  get(key: string): string | null {
    return this.#storage().getItem(key);
  }

  set(key: string, value: string): void {
    this.#storage().setItem(key, value);
  }

  remove(key: string): void {
    this.#storage().removeItem(key);
  }
}
