// What signing in through the browser keeps in the phone's secure storage.
// @trunker/auth names each secret by its server and provider, in
// characters that storage does not take in a name. The app has one server
// at a time, so each kind of secret has one place, which also holds the
// whole name: a secret is only ever given back to the server it is from.

import { isObject, parseJson } from "@trunker/auth";
import type { AuthStorage } from "@trunker/auth";

/** The part of expo-secure-store used here. */
export type SecureItems = {
  getItemAsync(name: string): Promise<string | null>;
  setItemAsync(name: string, value: string): Promise<void>;
  deleteItemAsync(name: string): Promise<void>;
};

/** The kinds of secret, by the first part of their names (AuthClient). */
const TOKENS = "trunker.auth.v1.tokens";
const PENDING = "trunker.auth.v1.pending";
/** The names of all that is kept here. */
export const PLACES: readonly string[] = [TOKENS, PENDING];

export class SecretStore implements AuthStorage {
  readonly #items: SecureItems;

  constructor(items: SecureItems) {
    this.#items = items;
  }

  /** Null too when the secure storage fails: signed out now, and read again at the next start. */
  async get(key: string): Promise<string | null> {
    try {
      return await this.#read(key);
    } catch {
      return null;
    }
  }

  async set(key: string, value: string): Promise<void> {
    await this.#items.setItemAsync(place(key), JSON.stringify({ key, value }));
  }

  async remove(key: string): Promise<void> {
    if ((await this.#read(key)) !== null) await this.#items.deleteItemAsync(place(key));
  }

  /** Whether a sign-in was begun and not answered yet. */
  async pending(): Promise<boolean> {
    return (await this.#items.getItemAsync(PENDING).catch(() => null)) !== null;
  }

  /** Forget everything, whichever server it is from. */
  async clear(): Promise<void> {
    for (const name of PLACES) await this.#items.deleteItemAsync(name);
  }

  async #read(key: string): Promise<string | null> {
    const kept = parseJson(await this.#items.getItemAsync(place(key)));
    return isObject(kept) && kept["key"] === key && typeof kept["value"] === "string" ? kept["value"] : null;
  }
}

function place(key: string): string {
  const found = PLACES.find((name) => key.startsWith(`${name}.`));
  if (found === undefined) throw new Error("no place for this secret");
  return found;
}
