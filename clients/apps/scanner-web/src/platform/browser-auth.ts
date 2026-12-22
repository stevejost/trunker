// @trunker/auth's platform in a browser: the provider's page replaces this
// one and comes back to the app's address, and tokens are kept in
// sessionStorage (the auth package's README says why).

import { isSignInCallback } from "@trunker/auth";
import type { AuthPlatform } from "@trunker/auth";

/** The parts of `window` used here. */
export type BrowserWindow = {
  readonly location: { readonly href: string; readonly origin: string; readonly pathname: string; assign(url: string): void };
  readonly history: { replaceState(data: unknown, unused: string, url: string): void };
  readonly sessionStorage: Pick<Storage, "getItem" | "setItem" | "removeItem">;
};

export function browserAuth(window: BrowserWindow): AuthPlatform {
  return {
    // The app's own address: it routes by hash, so there is one to register.
    redirectUri: window.location.origin + window.location.pathname,
    open: (url) => window.location.assign(url),
    storage: {
      get: async (key) => {
        try {
          return window.sessionStorage.getItem(key);
        } catch {
          return null; // blocked: signed out, and signing in says why
        }
      },
      set: async (key, value) => window.sessionStorage.setItem(key, value),
      remove: async (key) => window.sessionStorage.removeItem(key),
    },
  };
}

/**
 * The address the provider sent the user back to, or null when this visit
 * is no such return. Its query, with the code, leaves the address bar and
 * the history at once.
 */
export function takeCallback(window: BrowserWindow): string | null {
  const { href, pathname } = window.location;
  if (!isSignInCallback(href)) return null;
  window.history.replaceState(null, "", pathname);
  return href;
}
