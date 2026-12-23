// Signing in to a gateway with Clerk's Expo SDK. The SDK keeps the session
// (clerk-session.ts); this fits it to what the shared code expects of
// signing in. As the Capacitor app's clerk-auth.ts, which this replaces.

import { unverifiedClaims } from "@trunker/auth";
import type { AccessToken, AuthConfig, ServerAuth } from "@trunker/auth";

/** Clerk's development instances have their issuer under this domain. */
const DEVELOPMENT_DOMAIN = ".clerk.accounts.dev";

/** The session with Clerk, as used here (ClerkSession). */
export type Session = {
  signIn(): Promise<void>;
  /** A token from the JWT template `template`, never `replace`; null when nobody is signed in. Rejects when it cannot be had now. */
  token(template: string, replace: string | null): Promise<string | null>;
  signOut(): Promise<void>;
};

/** The publishable key of the Clerk instance at `issuer`: its host, encoded. */
export function publishableKey(issuer: string): string {
  const { host } = new URL(issuer);
  return `${host.endsWith(DEVELOPMENT_DOMAIN) ? "pk_test_" : "pk_live_"}${btoa(`${host}$`)}`;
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

/**
 * Signs in to the server that says `config`; null when it takes no tokens
 * from the SDK, or its Clerk instance is not at `issuer`, the one this app
 * was built for. The SDK sends the instance the user's Google or Apple ID
 * token and its own lasting credential, so a server must not choose it.
 */
export function clerkAuth(config: AuthConfig, issuer: string, session: Session, now: () => number = Date.now): ServerAuth | null {
  const template = config.token_template;
  if (template === undefined || issuer === "" || config.issuer !== issuer) return null;
  let route = "";
  return {
    signIn: async (returnTo) => {
      await session.signIn();
      route = returnTo;
    },
    completeSignIn: async () => route,
    token: async (replace) => {
      const token = await session.token(template, replace ?? null);
      return token === null ? null : accessToken(token, config.resource, now());
    },
    signOut: () => session.signOut(),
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
