// @trunker/auth's platform in the app: the provider's page opens in the
// system browser and answers through the app's own URI scheme; tokens are
// kept in the system's secure storage (SecretStore.java, SecretStore.swift).

import { isSignInCallback } from "@trunker/auth";
import type { AuthPlatform } from "@trunker/auth";

import type { TrunkerNative } from "./native.ts";

export function appAuth(native: Pick<TrunkerNative, "openSignIn" | "secretGet" | "secretSet" | "secretRemove">, redirectUri: string): AuthPlatform {
  return {
    redirectUri,
    open: (url) => native.openSignIn({ url }),
    storage: {
      get: async (key) => {
        try {
          return (await native.secretGet({ key })).value;
        } catch {
          return null; // the secure storage failed: signed out now, and read again at the next start
        }
      },
      set: (key, value) => native.secretSet({ key, value }),
      remove: (key) => native.secretRemove({ key }),
    },
  };
}

/** `url` when it is the provider's answer at `redirectUri`, else null: any app or page can open the app's scheme. */
export function signInAnswer(url: string | null, redirectUri: string): string | null {
  return url !== null && url.startsWith(`${redirectUri}?`) && isSignInCallback(url) ? url : null;
}
