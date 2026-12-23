// Connecting to the gateway this build is for, with signing in.

import { AUTH_CONFIG_PATH, fetchAuthConfig } from "@trunker/auth";
import { wireUrl } from "@trunker/client-core";
import { SignIn, completeWhileRunning, readAuthConfig } from "@trunker/scanner-web/sign-in.ts";

import { checkConfig, clerkAuth } from "./clerk-auth.ts";
import type { ClerkSession, Provider } from "./clerk-session.ts";
import { startScanner } from "./scanner.ts";
import type { RunningScanner } from "./scanner.ts";

export type Connected = RunningScanner & {
  signIn: SignIn;
  signInWith: (provider: Provider) => Promise<void>;
};

/** Ask the server how to sign in, until it answers, and connect. Rejects, in words for the user, when this app must not. */
export async function connect(server: URL, issuer: string, session: ClerkSession, noAnswer: () => void): Promise<Connected> {
  const config = await readAuthConfig(() => fetchAuthConfig(new URL(AUTH_CONFIG_PATH, server).href), noAnswer);
  checkConfig(server, config);
  const auth = clerkAuth(config, issuer, session);
  if (auth === null) throw new Error("This app was not built for this server's sign-in");
  const scanner = startScanner(wireUrl(server), auth);
  const { store } = scanner;
  const signIn = new SignIn(auth, {
    save: () => store.session.saveNow(),
    confirm: () => false, // the phone's question cannot be waited for here: App.tsx asks
    signedOut: () => store.signedOut(),
  });
  return {
    ...scanner,
    signIn,
    signInWith: async (provider) => {
      session.provider = provider;
      if (await signIn.start("#/")) await completeWhileRunning(store, signIn, "", () => {});
    },
  };
}
