// The app's side of signing in to a gateway (#204): what the sign-in panel
// and the account chip do and say. No React and no DOM.

import { NotAGatewayError } from "@trunker/auth";
import type { AuthClient, AuthConfig } from "@trunker/auth";
import { DEFAULT_BACKOFF, backoffDelay } from "@trunker/client-core";

import type { ScannerStore } from "./scanner/store.ts";

/**
 * What `read` says about signing in, asked again until the server answers:
 * a page that guessed "none" while its gateway restarts would never sign
 * in. `onFailure` gets each failure, and `wait` runs before each new attempt.
 */
export async function readAuthConfig(
  read: () => Promise<AuthConfig | null>,
  onFailure: (error: unknown) => void,
  wait: (ms: number) => Promise<void> = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
): Promise<AuthConfig | null> {
  for (let attempt = 1; ; attempt += 1) {
    try {
      return await read();
    } catch (error) {
      onFailure(error);
      await wait(backoffDelay(attempt, DEFAULT_BACKOFF, Math.random));
    }
  }
}

/** Why the server did not say how to sign in, in words for the user, to stand before a full stop. */
export function configProblem(error: unknown): string {
  return error instanceof NotAGatewayError ? error.message : "The server does not answer";
}

/** Asked before signing out with edits that could not be saved. */
export const UNSAVED_QUESTION = "Your last changes are not saved to your account, and signing out now loses them. Sign out anyway?";

/** What signing out needs from the app. */
export type SignOutSteps = {
  /** Save the user's unsaved edits; false when that cannot be done now. */
  save: () => Promise<boolean>;
  /** Ask the user; false when they would rather stay. */
  confirm: (question: string) => boolean;
  /** The tokens are gone. */
  signedOut: () => void;
};

export class SignIn {
  /** Why the last attempt failed, in words; null when none did. */
  error: string | null = null;
  /** How many of the provider's answers were dealt with. */
  answers = 0;
  readonly #auth: Pick<AuthClient, "signIn" | "completeSignIn" | "signOut">;
  readonly #steps: SignOutSteps;
  #leaving = false;

  constructor(auth: Pick<AuthClient, "signIn" | "completeSignIn" | "signOut">, steps: SignOutSteps) {
    this.#auth = auth;
    this.#steps = steps;
  }

  /** Go to the provider's page, to come back to `route` (a location hash); false, with `error` set, when that fails. */
  async start(route: string): Promise<boolean> {
    return (await this.#try(() => this.#auth.signIn(route).then(() => true))) ?? false;
  }

  /** Finish with the provider's answer: the route the user left, or null with `error` set. */
  async complete(callbackUrl: string): Promise<string | null> {
    // "#/" also when they left no hash: an empty address would keep the page's.
    const route = await this.#try(async () => (await this.#auth.completeSignIn(callbackUrl)) || "#/");
    this.answers += 1;
    return route;
  }

  /** The user's Sign out: saves their last edits first, and asks when it cannot. False when they stayed. */
  async signOut(): Promise<boolean> {
    if (this.#leaving) return false;
    this.#leaving = true;
    try {
      if (!(await this.#steps.save()) && !this.#steps.confirm(UNSAVED_QUESTION)) return false;
      await this.signOutNow();
      return true;
    } finally {
      this.#leaving = false;
    }
  }

  /** Sign out without saving or asking: the user already did, in another tab. */
  async signOutNow(): Promise<void> {
    await this.#auth.signOut();
    this.#steps.signedOut();
  }

  /** What the panel says; `reason` is the connection's, null when the user never was signed in. */
  message(reason: string | null): string {
    if (this.error !== null) return `Could not sign in: ${this.error}.`;
    return reason === null ? "This scanner needs you to sign in." : `Signed out: ${reason}.`;
  }

  async #try<T>(action: () => Promise<T>): Promise<T | null> {
    this.error = null;
    try {
      return await action();
    } catch (error) {
      this.error = error instanceof Error ? error.message : String(error);
      return null;
    }
  }
}

/** Finish a sign-in whose answer came while the app runs; `go` shows a route. */
export async function completeWhileRunning(scanner: Pick<ScannerStore, "status" | "start" | "stop">, signIn: SignIn, callbackUrl: string, go: (route: string) => void): Promise<void> {
  const route = await signIn.complete(callbackUrl);
  if (route !== null) go(route);
  // Signed out, the connection waits for a start. Any other state is left
  // alone: an answer nobody asked for must not interrupt the scanner.
  if (scanner.status.state !== "signed_out") return;
  scanner.stop();
  scanner.start();
}
