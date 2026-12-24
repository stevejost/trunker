// The user's session with Clerk, through its Expo SDK. The SDK answers
// "nobody is signed in" and "I could not ask" alike in places; here they
// differ, as the first ends at the sign-in screen and the second is tried
// again. No React and no native code, for the tests: clerk.tsx has those.

import { unverifiedClaims } from "@trunker/auth";

/** Longest wait for the SDK to load, or for one answer from Clerk, in ms: the SDK itself tries for minutes. */
export const ANSWER_TIMEOUT_MS = 15_000;

/** How often to look whether the SDK has loaded, in ms. */
const LOAD_POLL_MS = 100;

/** A token this close to its expiry is replaced: more than the connection's own margin needs, in ms. */
const EXPIRY_MARGIN_MS = 30_000;

/** The client the SDK makes up while it could reach nobody and had none stored (its dummy-data). */
const MADE_UP_CLIENT = "client_DUMMY_ID";

/** Who the user signs in with. */
export type Provider = "google" | "apple";

/** The parts of the SDK's Clerk object used here. */
export type ClerkObject = {
  readonly loaded: boolean;
  readonly client?: { readonly id?: string | undefined; readonly signedInSessions?: readonly unknown[] | undefined } | undefined;
  /** Null when nobody is signed in, undefined while that changes or is not known. */
  readonly session?: { getToken(options: { template: string; skipCache?: boolean }): Promise<string | null> } | null | undefined;
  readonly user?: { readonly fullName?: string | null; readonly primaryEmailAddress?: { readonly emailAddress: string } | null } | null | undefined;
  setActive(options: { session: string }): Promise<unknown>;
  signOut(): Promise<unknown>;
};

/** How a provider's own sign-in ended: a session to use, or why there is none. */
export type Presented = { sessionId: string } | { why: "cancelled" | "another step" };

/** What the session needs of the SDK and the phone. */
export type ClerkPlatform = {
  /** The SDK's object; null until the SDK has started. */
  clerk(): ClerkObject | null;
  /** Show the provider's sign-in. */
  present(provider: Provider): Promise<Presented>;
  /** Whether the phone holds the SDK's lasting credential. */
  hasCredential(): Promise<boolean>;
  /** Delete that credential and what the SDK caches of the user, whether or not Clerk hears of it. */
  forgetCredential(): Promise<void>;
  /** Let the phone's account picker forget the choice: else the next sign-in may take the same account without asking. */
  forgetAccount(): Promise<void>;
  /** Whether the user signed out here; kept, as Clerk may not have heard. */
  signedOut: { get(): Promise<boolean>; set(on: boolean): Promise<void> };
  wait(ms: number): Promise<void>;
  now(): number;
};

export class ClerkSession {
  /** Whom the next `signIn` is with. */
  provider: Provider = "google";
  readonly #platform: ClerkPlatform;
  /** Counts sign-ins begun and sign-outs: an older sign-in that ends late must do nothing. */
  #turn = 0;
  /** Whether the last of these was a sign-out. */
  #left = false;

  constructor(platform: ClerkPlatform) {
    this.#platform = platform;
  }

  /** Sign in with `provider`. Takes the place of one still open, which then rejects. */
  async signIn(): Promise<void> {
    const { provider } = this;
    const turn = ++this.#turn;
    this.#left = false;
    const clerk = await this.#ready();
    if (clerk === null) throw new Error("the sign-in service does not answer");
    // One Clerk still has, though it was never activated or has ended here: Clerk allows no second one beside it.
    if (hasSession(clerk)) await this.#end(clerk);
    let presented: Presented;
    try {
      presented = await this.#platform.present(provider);
    } catch (error) {
      throw new Error(words(error));
    }
    if (turn !== this.#turn) return this.#tooLate(clerk);
    if ("why" in presented) throw new Error(presented.why === "cancelled" ? "it was cancelled" : "the account needs another step, which this app does not offer");
    try {
      await this.#limit(clerk.setActive({ session: presented.sessionId }));
    } catch (error) {
      throw new Error(words(error));
    }
    if (turn !== this.#turn) return this.#tooLate(clerk);
    await this.#platform.signedOut.set(false);
  }

  async token(template: string, replace: string | null): Promise<string | null> {
    const turn = this.#turn;
    if (await this.#platform.signedOut.get()) return null;
    const clerk = await this.#ready();
    if (clerk === null || nobodyAsked(clerk)) {
      // Without a credential nobody was ever signed in, and there is nothing to ask.
      if (!(await this.#platform.hasCredential())) return null;
      throw new Error("the sign-in service does not answer");
    }
    const { session } = clerk;
    if (session === null) return null;
    if (session === undefined) throw new Error("the sign-in is changing");
    let token: string | null;
    try {
      token = await this.#limit(session.getToken({ template }));
      if (token !== null && (token === replace || this.#expires(token))) {
        token = await this.#limit(session.getToken({ template, skipCache: true }));
      }
    } catch (error) {
      if (clerk.session === null) return null; // Clerk answered that it has ended
      throw new Error(words(error));
    }
    // Signed out while Clerk answered: stay so.
    if (turn !== this.#turn && (await this.#platform.signedOut.get())) return null;
    if (token === null && clerk.session !== null) throw new Error("the sign-in service sent no token");
    if (token !== null && token === replace) throw new Error("the sign-in service sent the same token again");
    return token;
  }

  /** Works without a network too: the session then ends on the phone only. */
  async signOut(): Promise<void> {
    this.#turn += 1;
    this.#left = true;
    await this.#platform.signedOut.set(true);
    const clerk = this.#platform.clerk();
    if (clerk?.loaded && hasSession(clerk)) await this.#end(clerk);
    else await this.#platform.forgetCredential();
    await this.#platform.forgetAccount().catch(() => {}); // it only spares a tap next time
  }

  /** A sign-in ended after another or a sign-out took its place. After a sign-out, the session it made ends too. */
  async #tooLate(clerk: ClerkObject): Promise<never> {
    if (this.#left) await this.#end(clerk);
    throw new Error("it was not finished");
  }

  /**
   * End the session at Clerk if that can be done now, and on the phone in
   * any case: without a network the SDK's signOut resolves as if it had
   * worked, and keeps the credential.
   */
  async #end(clerk: ClerkObject): Promise<void> {
    await this.#limit(clerk.signOut()).catch(() => {});
    await this.#platform.forgetCredential();
  }

  #expires(token: string): boolean {
    const exp = unverifiedClaims(token)?.["exp"];
    return typeof exp === "number" && exp * 1000 - this.#platform.now() <= EXPIRY_MARGIN_MS;
  }

  /** The SDK's object once loaded; null when that takes too long. */
  async #ready(): Promise<ClerkObject | null> {
    for (let waited = 0; ; waited += LOAD_POLL_MS) {
      const clerk = this.#platform.clerk();
      if (clerk?.loaded) return clerk;
      if (waited >= ANSWER_TIMEOUT_MS) return null;
      await this.#platform.wait(LOAD_POLL_MS);
    }
  }

  /** `answer`, or a rejection when it takes too long. */
  #limit<T>(answer: Promise<T>): Promise<T> {
    const late = this.#platform.wait(ANSWER_TIMEOUT_MS).then(() => Promise.reject(new Error("the sign-in service does not answer")));
    return Promise.race([answer, late]);
  }
}

/** Whether Clerk has a session for this phone, active here or not: `session` alone does not say. */
function hasSession(clerk: ClerkObject): boolean {
  return !!clerk.session || (clerk.client?.signedInSessions?.length ?? 0) > 0;
}

/** Whether the SDK has only the client it made up: it could not ask who is signed in. */
function nobodyAsked(clerk: ClerkObject): boolean {
  return !clerk.session && (clerk.client?.id === undefined || clerk.client.id === MADE_UP_CLIENT);
}

/** An SDK error in words for the user, to follow "Could not sign in: ". */
function words(error: unknown): string {
  const { code, errors } = (error ?? {}) as { code?: unknown; errors?: { longMessage?: string; message?: string }[] };
  if (code === "network_error") return "the sign-in service does not answer"; // the SDK's own words hold whole addresses
  const first = errors?.[0];
  const text = first?.longMessage ?? first?.message ?? (error instanceof Error ? error.message : "");
  return text.trim().replace(/\.$/, "") || "the sign-in service failed";
}
