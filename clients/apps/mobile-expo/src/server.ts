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

/** The server a build was made for, and the provider it signs in with, by their origins; "" when it names none. */
export type Own = { server: string; issuer: string };

/**
 * Throws, in words for the user, when the app must not sign in to `server`,
 * which says `config` about it (null: it needs none).
 */
export function checkConfig(server: URL, config: AuthConfig | null, own: Own): asserts config is AuthConfig {
  if (config === null) throw new Error("This server has no sign-in, and the app needs one that has");
  // As RFC 9728 §3.3: any server can answer with a copy of another's
  // configuration, and would then be sent tokens the other one accepts.
  const resource = URL.canParse(config.resource) ? new URL(config.resource).origin : null;
  if (resource !== server.origin) throw new Error("This server's sign-in is for another server");
  // The build's provider is for the build's server only: another one that
  // names it is after a sign-in that counts there.
  const issuer = URL.canParse(config.issuer) ? new URL(config.issuer).origin : null;
  if (own.server !== "" && server.origin !== own.server && issuer === own.issuer) throw new Error("This sign-in belongs to another server");
}

/** The host of the sign-in page to tell the user before it opens, as `server` chose it; null for the build's own server. */
export function pageToTell(server: URL, config: AuthConfig, own: Own): string | null {
  if (server.origin === own.server) return null;
  return URL.canParse(config.issuer) ? new URL(config.issuer).host : config.issuer;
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
