// Clerk's Expo SDK, joined to ClerkSession. The SDK signs in through React
// hooks only, so a component inside its provider lends them out.

import { ClerkProvider, useClerk, useSSO } from "@clerk/expo";
import { useSignInWithApple } from "@clerk/expo/apple";
import { useSignInWithGoogle } from "@clerk/expo/google";
import { requireOptionalNativeModule } from "expo";
import { useEffect } from "react";
import { AppState, Platform } from "react-native";

import { CREDENTIAL_KEY, clerkResourceCache, clerkTokenCache, forgetClerkCache, signedOutKey } from "./clerk-cache.ts";
import { ClerkSession } from "./clerk-session.ts";
import type { ClerkObject, Presented, Provider } from "./clerk-session.ts";
import { publishableKey } from "./clerk-auth.ts";
import { presented, withGoogle } from "./present.ts";
import { secureItems } from "./secure-items.ts";

/** Shared with the SDK. Only iOS refuses to read items for a while: from a restart to the first unlocking. */
const tokenCache = clerkTokenCache(secureItems, () => Platform.OS === "ios" && AppState.currentState !== "active");
const resourceCache = () => clerkResourceCache(secureItems);

/** The SDK's Google module, which its public API offers no sign-out of. */
const googlePicker = requireOptionalNativeModule<{ signOut(): Promise<void> }>("ClerkGoogleSignIn");

/** What the hooks of the last render lend out; null until the provider is on the screen. */
let hooks: { clerk: ClerkObject; present: (provider: Provider) => Promise<Presented> } | null = null;

/** Why Google's account picker last failed, for whoever set the build up. */
export let pickerProblem: string | null = null;

function Lend(): null {
  const clerk = useClerk() as unknown as ClerkObject;
  const { startGoogleAuthenticationFlow } = useSignInWithGoogle();
  const { startAppleAuthenticationFlow } = useSignInWithApple();
  const { startSSOFlow } = useSSO();
  const browser = () => startSSOFlow({ strategy: "oauth_google" });
  const present = async (provider: Provider): Promise<Presented> => {
    if (provider === "apple") return presented(await startAppleAuthenticationFlow());
    // On iOS the picker would need a Google client of its own.
    if (Platform.OS === "ios") return presented(await browser());
    pickerProblem = null;
    return withGoogle(() => startGoogleAuthenticationFlow(), browser, (why) => (pickerProblem = why));
  };
  useEffect(() => {
    hooks = { clerk, present };
  });
  return null;
}

/** Runs the SDK for the instance at `issuer`; shows nothing. */
export function Clerk({ issuer }: { issuer: string }) {
  return (
    <ClerkProvider
      publishableKey={publishableKey(issuer)}
      tokenCache={tokenCache}
      // Starts signed in without a network, and goes on trying to reach Clerk.
      __experimental_resourceCache={resourceCache}
      telemetry={false}
      updateRequiredViewEnabled={false}
    >
      <Lend />
    </ClerkProvider>
  );
}

/** How the signed-in user is known to Clerk: their email address, or name; null while not known. */
export function accountName(): string | null {
  const user = hooks?.clerk.user;
  return user?.primaryEmailAddress?.emailAddress ?? user?.fullName ?? null;
}

const wait = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

/** The one session with the instance at `issuer`. */
export function clerkSession(issuer: string): ClerkSession {
  const signedOut = signedOutKey(issuer);
  return new ClerkSession({
    clerk: () => hooks?.clerk ?? null,
    present: (provider) => {
      if (hooks === null) throw new Error("the sign-in service has not started");
      return hooks.present(provider);
    },
    hasCredential: async () => !!(await tokenCache.getToken(CREDENTIAL_KEY)),
    forgetCredential: async () => {
      await tokenCache.clearToken(CREDENTIAL_KEY);
      await forgetClerkCache(secureItems, issuer, wait);
    },
    forgetAccount: async () => googlePicker?.signOut(),
    signedOut: {
      get: async () => (await secureItems.getItemAsync(signedOut)) !== null,
      set: (on) => (on ? secureItems.setItemAsync(signedOut, "1") : secureItems.deleteItemAsync(signedOut)),
    },
    wait,
    now: Date.now,
  });
}
