// What a provider's sign-in, run by Clerk's hooks, came to. No React and
// no native code, for the tests.

import type { Presented } from "./clerk-session.ts";

/** What Clerk's sign-in hooks answer, as used here. */
export type HookResult = {
  createdSessionId: string | null;
  signIn?: { status: string | null } | undefined;
  signUp?: { status: string | null } | undefined;
  /** From the browser flow only; its `type` is "success" when the provider answered. */
  authSessionResult?: { type: string } | null | undefined;
};

/** Sign-in states at which Clerk wants more of the user. */
const UNFINISHED: readonly string[] = ["needs_second_factor", "needs_new_password", "needs_client_trust"];

/** The code of any failure of Google's account picker but the user's own Cancel (ClerkGoogleSignInModule). */
const PICKER_FAILED = "GOOGLE_SIGN_IN_ERROR";

export function presented(result: HookResult): Presented {
  const { createdSessionId, signIn, signUp, authSessionResult } = result;
  if (createdSessionId) return { sessionId: createdSessionId };
  if (authSessionResult && authSessionResult.type !== "success") return { why: "cancelled" };
  const unfinished = signUp?.status === "missing_requirements" || UNFINISHED.includes(signIn?.status ?? "");
  return { why: unfinished ? "another step" : "cancelled" };
}

/**
 * Google's account picker; its page in the browser when the picker itself
 * fails, as on a phone without Google Play services or in a build Google
 * does not know. `pickerFailed` hears why. What Clerk refuses, it refuses
 * either way.
 */
export async function withGoogle(picker: () => Promise<HookResult>, browser: () => Promise<HookResult>, pickerFailed: (why: string) => void): Promise<Presented> {
  let result: HookResult;
  try {
    result = await picker();
  } catch (error) {
    if ((error as { code?: unknown } | null)?.code !== PICKER_FAILED) throw error;
    pickerFailed(error instanceof Error ? error.message : PICKER_FAILED);
    result = await browser();
  }
  return presented(result);
}
