// Clerk's Expo SDK, joined to ClerkSession. The SDK signs in through React
// hooks only, so a component inside its provider lends them out.

import { ClerkProvider, useClerk, useSSO } from "@clerk/expo";
import { useSignInWithApple } from "@clerk/expo/apple";
import { useSignInWithGoogle } from "@clerk/expo/google";
import { resourceCache } from "@clerk/expo/resource-cache";
import { tokenCache } from "@clerk/expo/token-cache";
import { requireOptionalNativeModule } from "expo";
import * as SecureStore from "expo-secure-store";
import { useEffect } from "react";
import { Platform } from "react-native";

import { ClerkSession } from "./clerk-session.ts";
import type { ClerkObject, Presented, Provider } from "./clerk-session.ts";
import { publishableKey } from "./clerk-auth.ts";
import { presented, withGoogle } from "./present.ts";

/** Where the SDK keeps its lasting credential in the token cache (its constants.ts). */
const CREDENTIAL_KEY = "__clerk_client_jwt";

/** Where the SDK keeps who was signed in, by publishable key, for a start without a network (its cache/). */
const CLIENT_CACHE_KEY = "__clerk_cache_client";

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
      {...(tokenCache === undefined ? {} : { tokenCache })}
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

/** The one session with the instance at `issuer`. */
export function clerkSession(issuer: string): ClerkSession {
  const signedOutKey = `trunker.signed-out.${new URL(issuer).host.replaceAll(":", "_")}`;
  return new ClerkSession({
    clerk: () => hooks?.clerk ?? null,
    present: (provider) => {
      if (hooks === null) throw new Error("the sign-in service has not started");
      return hooks.present(provider);
    },
    hasCredential: async () => !!(await tokenCache?.getToken(CREDENTIAL_KEY)),
    forgetCredential: async () => {
      await tokenCache?.clearToken?.(CREDENTIAL_KEY);
      // Empty is what the SDK itself writes to delete; the user's name and address go too.
      await resourceCache().set(`${CLIENT_CACHE_KEY}_${publishableKey(issuer).replaceAll("=", "")}`, "");
    },
    forgetAccount: async () => googlePicker?.signOut(),
    signedOut: {
      get: async () => (await SecureStore.getItemAsync(signedOutKey, SECURE)) !== null,
      set: (on) => (on ? SecureStore.setItemAsync(signedOutKey, "1", SECURE) : SecureStore.deleteItemAsync(signedOutKey, SECURE)),
    },
    wait: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
    now: Date.now,
  });
}

/** Readable with the phone locked, as the sign-in is renewed then too. */
const SECURE: SecureStore.SecureStoreOptions = { keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK };
