// The server the user chose: its address, and whether the app may use it.

import type { AuthConfig } from "@trunker/auth";
import type { KeyValueStorage } from "@trunker/client-core";

/** Where the chosen server is kept. */
const SERVER_KEY = "trunker.mobile.v1.server";

/** The server at the address the user typed, reduced to its origin. Throws an Error in words for the user. */
export function parseServer(text: string): URL {
  const typed = text.trim();
  const address = /^[a-z][a-z0-9+.-]*:\/\//i.test(typed) ? typed : `https://${typed}`;
  if (typed === "" || !URL.canParse(address)) throw new Error("This is not a server address");
  const url = new URL(address);
  if (url.protocol !== "https:") throw new Error("The address must start with https://");
  if (url.username !== "" || url.password !== "") throw new Error("Leave the user name and password out of the address");
  return new URL(url.origin);
}

/**
 * Throws, in words for the user, when the app must not sign in to `server`,
 * which says `config` about it (null: it needs none).
 */
export function checkConfig(server: URL, config: AuthConfig | null): asserts config is AuthConfig {
  if (config === null) throw new Error("This server has no sign-in, and the app needs one that has");
  // As RFC 9728 §3.3: any server can answer with a copy of another's
  // configuration, and would then be sent tokens the other one accepts.
  const resource = URL.canParse(config.resource) ? new URL(config.resource).origin : null;
  if (resource !== server.origin) throw new Error("This server's sign-in is for another server");
}

/** The server chosen earlier; null when there is none, or the storage does not answer. */
export function savedServer(storage: KeyValueStorage): URL | null {
  try {
    const saved = storage.get(SERVER_KEY);
    return saved === null ? null : parseServer(saved);
  } catch {
    return null;
  }
}

/** Keep the chosen server; null forgets it. */
export function saveServer(storage: KeyValueStorage, server: URL | null): void {
  if (server === null) storage.remove(SERVER_KEY);
  else storage.set(SERVER_KEY, server.origin);
}
