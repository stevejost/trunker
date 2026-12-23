// The server the user chose: its address, and whether the app may use it.

import type { AuthConfig } from "@trunker/auth";
import type { KeyValueStorage } from "@trunker/client-core";

/** Where the chosen server is kept. */
const SERVER_KEY = "trunker.mobile.v1.server";

/** Hosts that plain http may reach: this device, for development (`adb reverse` and tools/web_mock.mjs). */
const LOCAL_HOSTS: readonly string[] = ["localhost", "127.0.0.1"];

/** The server at the address the user typed, reduced to its origin. Throws an Error in words for the user. */
export function parseServer(text: string): URL {
  const typed = text.trim();
  const address = /^[a-z][a-z0-9+.-]*:\/\//i.test(typed) ? typed : `https://${typed}`;
  if (typed === "" || !URL.canParse(address)) throw new Error("This is not a server address");
  const url = new URL(address);
  if (url.protocol !== "https:" && !(url.protocol === "http:" && isLocal(url))) throw new Error("The address must start with https://");
  if (url.username !== "" || url.password !== "") throw new Error("Leave the user name and password out of the address");
  return new URL(url.origin);
}

/** Whether `server` is this device. */
export function isLocal(server: URL): boolean {
  return LOCAL_HOSTS.includes(server.hostname);
}

/**
 * Throws, in words for the user, when the app must not use `server`, which
 * says `config` about signing in (null: it needs none).
 */
export function checkConfig(server: URL, config: AuthConfig | null): void {
  if (config === null) {
    // Without sign-in a server takes connections from its own pages only.
    if (!isLocal(server)) throw new Error("This server has no sign-in, and the app needs one that has");
    return;
  }
  // As RFC 9728 §3.3: any server can answer with a copy of another's
  // configuration, and would then be sent tokens the other one accepts.
  const resource = URL.canParse(config.resource) ? new URL(config.resource).origin : null;
  if (resource !== server.origin) throw new Error("This server's sign-in is for another server");
}

/** The server chosen earlier, or null. */
export function savedServer(storage: KeyValueStorage): URL | null {
  const saved = storage.get(SERVER_KEY);
  try {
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
