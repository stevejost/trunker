// Signing in with Clerk's native SDK: Google's account picker instead of
// the provider's page. The SDK keeps the session and refreshes it
// (ClerkSignIn.kt); this fits it to what the web app expects of signing in.

import { unverifiedClaims } from "@trunker/auth";
import type { AccessToken, AuthConfig, ServerAuth } from "@trunker/auth";

import type { TrunkerNative } from "./native.ts";

/** Clerk's development instances have their issuer under this domain. */
const DEVELOPMENT_DOMAIN = ".clerk.accounts.dev";

/** The publishable key of the Clerk instance at `issuer`: its host, encoded. */
export function publishableKey(issuer: string): string {
  const { host } = new URL(issuer);
  return `${host.endsWith(DEVELOPMENT_DOMAIN) ? "pk_test_" : "pk_live_"}${btoa(`${host}$`)}`;
}

/**
 * Signs in to the server that says `config`; null when it takes no tokens
 * from the SDK, or its Clerk instance is not at `issuer`, the one this app
 * was built for. The SDK sends the instance the user's Google ID token and
 * its own lasting credential, so a server must not choose it. `signedIn`
 * runs after each sign-in.
 */
export function clerkAuth(
  config: AuthConfig,
  issuer: string,
  native: Pick<TrunkerNative, "clerkSignIn" | "clerkToken" | "clerkSignOut">,
  signedIn: () => void,
  now: () => number = Date.now,
): ServerAuth | null {
  const template = config.token_template;
  if (template === undefined || issuer === "" || config.issuer !== issuer) return null;
  const key = { publishableKey: publishableKey(issuer) };
  let route = "";
  return {
    signIn: async (returnTo) => {
      await native.clerkSignIn(key);
      route = returnTo;
      signedIn();
    },
    completeSignIn: async () => route,
    token: async (replace) => {
      const { token } = await native.clerkToken({ ...key, template, replace: replace ?? null });
      return token === null ? null : accessToken(token, config.resource, now());
    },
    signOut: () => native.clerkSignOut(key),
    revoked: async () => {}, // signing out waits for it
  };
}

/**
 * `token`, when it is for `resource`. The template sets the audience, not
 * the app: a server that names another's Clerk instance would otherwise be
 * sent tokens the other one accepts.
 */
function accessToken(token: string, resource: string, now: number): AccessToken {
  const { aud, exp, sub } = unverifiedClaims(token) ?? {};
  if (!(Array.isArray(aud) ? aud : [aud]).includes(resource)) throw new Error("the sign-in is for another server");
  return {
    token,
    expiresInMs: typeof exp === "number" ? exp * 1000 - now : null,
    ...(typeof sub === "string" && sub !== "" ? { subject: sub } : {}),
  };
}
