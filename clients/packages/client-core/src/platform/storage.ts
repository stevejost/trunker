// What client-core needs from the platform to keep settings: strings by
// key. The web app adapts localStorage; Capacitor and Tauri adapt their
// own stores (an asynchronous store loads into memory at startup). This
// may move to packages/platform when that package exists.

/** Strings by key that outlive the page. */
export interface KeyValueStorage {
  /** The value stored under `key`, or null when there is none. May throw (storage blocked). */
  get(key: string): string | null;
  /** Store `value` under `key`. May throw (storage full or blocked). */
  set(key: string, value: string): void;
  /** Forget `key`. May throw (storage blocked). */
  remove(key: string): void;
}

/** Storage that lasts as long as the object: for tests, and for when the platform's is blocked. */
export class MemoryStorage implements KeyValueStorage {
  readonly #values = new Map<string, string>();

  get(key: string): string | null {
    return this.#values.get(key) ?? null;
  }

  set(key: string, value: string): void {
    this.#values.set(key, value);
  }

  remove(key: string): void {
    this.#values.delete(key);
  }
}
