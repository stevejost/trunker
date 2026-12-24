// Signing in through the system browser, for any server whose sign-in this
// app was not built for: @trunker/auth's flow, answered through the app's
// own URI scheme. No React and no native code, for the tests.

import { isSignInCallback } from "@trunker/auth";
import type { AuthPlatform } from "@trunker/auth";

import type { SecretStore } from "./secrets.ts";

/** The path of the redirect URI, after the app's scheme: registered with the provider. */
const ANSWER_PATH = "signed-in";

/** Where the provider sends the user back to the app with `scheme`. */
export function redirectUriOf(scheme: string): string {
  return `${scheme}://${ANSWER_PATH}`;
}

/** How the system browser ended (expo-web-browser). */
export type BrowserResult = { type: string; url?: string };

export type BrowserParts = {
  secrets: SecretStore;
  redirectUri: string;
  /** Show `url`, until the user is back in the app. */
  openBrowser: (url: string, redirectUri: string) => Promise<BrowserResult>;
  /** The provider's answer, when the browser gives it back itself. */
  answered: (url: string) => Promise<void>;
  sha256: NonNullable<AuthPlatform["sha256"]>;
};

export function browserAuth(parts: BrowserParts): AuthPlatform {
  return {
    storage: parts.secrets,
    redirectUri: parts.redirectUri,
    sha256: parts.sha256,
    open: async (url) => {
      const result = await parts.openBrowser(url, parts.redirectUri);
      if (result.type === "success" && result.url !== undefined) await parts.answered(result.url);
    },
  };
}

/** `url` when it is the provider's answer at `redirectUri`, else null: any app or page can open the app's scheme. */
export function signInAnswer(url: string | null, redirectUri: string): string | null {
  return url !== null && url.startsWith(`${redirectUri}?`) && isSignInCallback(url) ? url : null;
}
