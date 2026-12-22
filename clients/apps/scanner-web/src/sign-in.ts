// The app's side of signing in to a gateway (#204): what the sign-in panel
// and the account chip do and say. No React and no DOM.

import type { AuthClient } from "@trunker/auth";

export class SignIn {
  /** Why the last attempt failed, in words; null when none did. */
  error: string | null = null;
  readonly #auth: Pick<AuthClient, "signIn" | "completeSignIn" | "signOut">;
  readonly #onSignedOut: () => void;

  /** `onSignedOut` runs once the tokens are gone. */
  constructor(auth: Pick<AuthClient, "signIn" | "completeSignIn" | "signOut">, onSignedOut: () => void) {
    this.#auth = auth;
    this.#onSignedOut = onSignedOut;
  }

  /** Go to the provider's page, to come back to `route` (a location hash); false, with `error` set, when that fails. */
  async start(route: string): Promise<boolean> {
    return (await this.#try(() => this.#auth.signIn(route).then(() => true))) ?? false;
  }

  /** Finish with the provider's answer: the route the user left, or null with `error` set. */
  complete(callbackUrl: string): Promise<string | null> {
    // "#/" also when they left no hash: an empty address would keep the page's.
    return this.#try(async () => (await this.#auth.completeSignIn(callbackUrl)) || "#/");
  }

  async signOut(): Promise<void> {
    await this.#auth.signOut();
    this.#onSignedOut();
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
