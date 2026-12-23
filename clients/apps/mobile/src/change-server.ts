// Change server: sign out, forget everything kept for the old server, and
// begin again at the first screen.

import type { SignIn } from "@trunker/scanner-web/sign-in.ts";

import type { TrunkerNative } from "./native.ts";

/** How long the reload waits for the provider to revoke the sign-in, in ms: it ends the request. */
export const REVOKE_WAIT_MS = 3_000;

export type ChangeServerParts = {
  /** The running app; null before it started. */
  app: { signIn: Pick<SignIn, "signOut"> | null; revoked: () => Promise<void> } | null;
  native: Pick<TrunkerNative, "stopPlayback" | "secretClear">;
  confirm: (question: string) => boolean;
  /** Tell the user what went wrong. */
  alert: (message: string) => void;
  /** Forget the native sign-in, whichever server it was for. */
  forgetNativeSignIn: () => Promise<void>;
  forgetServer: () => void;
  reload: () => void;
  /** Resolves after `ms`. */
  wait: (ms: number) => Promise<void>;
};

/** The user's Change server. When they decline, or the phone cannot forget the sign-in, the server stays. */
export async function changeServer(parts: ChangeServerParts): Promise<void> {
  const { app, native } = parts;
  if (!parts.confirm("Sign out and choose another server?")) return;
  try {
    if (app?.signIn && !(await app.signIn.signOut())) return;
    await parts.forgetNativeSignIn(); // the running app, if any, may not have used it
    await native.stopPlayback({ why: "server changed" });
    await native.secretClear();
  } catch (error) {
    parts.alert(`The server was not changed: ${error instanceof Error ? error.message : String(error)}`);
    return;
  }
  parts.forgetServer();
  await Promise.race([app?.revoked(), parts.wait(REVOKE_WAIT_MS)]);
  parts.reload();
}
