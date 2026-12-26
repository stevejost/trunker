// The server the app is on: chosen once and remembered, connected to at
// each start, and left again with Change server. No React and no native
// code, for the tests; app-site.ts joins this to the phone.

import type { AuthConfig, ServerAuth } from "@trunker/auth";
import type { KeyValueStorage } from "@trunker/client-core";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";
import { UNSAVED_QUESTION, readAuthConfig } from "@trunker/scanner-web/sign-in.ts";
import type { SignIn } from "@trunker/scanner-web/sign-in.ts";

import type { Provider } from "./clerk-session.ts";
import type { Own } from "./server.ts";
import { checkConfig, parseServer, saveServer, savedServer } from "./server.ts";

/** How long Change server waits for the provider to revoke the sign-in, in ms: the reload after it ends the request. */
export const REVOKE_WAIT_MS = 3_000;

/** The scanner on one server, running. */
export type RunningSite = {
  /** Null in the audio test's build, whose server needs no sign-in. */
  server: URL | null;
  store: ScannerStore;
  /** Null when the server needs no signing in; so is `auth`. */
  signIn: SignIn | null;
  auth: ServerAuth | null;
  /** Signs in with Clerk's SDK; else through the system browser. */
  native: boolean;
  /** The host of the sign-in page the browser will show, where the user is to be told; else null. */
  page: string | null;
  /** Sign in; `provider` counts for the native sign-in only. */
  start: (provider: Provider) => Promise<void>;
};

export type Stage =
  /** The user chooses a server. */
  | { at: "server"; address: string; error: string | null }
  /** `silent`: the server has not answered yet, and is asked again. */
  | { at: "connecting"; server: URL; silent: boolean }
  | { at: "running"; site: RunningSite };

export type SiteParts = {
  storage: KeyValueStorage;
  /** What the build was made for; the first screen starts with its server. */
  own: Own;
  /** What `server` says about signing in; rejects when it does not answer. */
  readConfig: (server: URL) => Promise<AuthConfig | null>;
  /** Start the scanner on `server`. */
  run: (server: URL, config: AuthConfig) => Promise<RunningSite>;
  /** Ask the user; `yes` names what they agree to. */
  ask: (question: string, yes: string) => Promise<boolean>;
  tell: (title: string, message: string) => void;
  /** Stop the sound, and forget every sign-in the phone keeps. */
  forget: () => Promise<void>;
  /** Start the app anew. */
  reload: () => Promise<void>;
  wait: (ms: number) => Promise<void>;
};

export class SiteStore {
  stage: Stage;
  readonly #parts: SiteParts;
  readonly #listeners = new Set<() => void>();
  /** A sign-out or a change of server is under way. */
  #leaving = false;

  constructor(parts: SiteParts) {
    this.#parts = parts;
    this.stage = { at: "server", address: parts.own.server, error: null };
  }

  readonly subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  readonly getSnapshot = (): Stage => this.stage;

  /** Go to the server chosen earlier; without one the user is asked. */
  async begin(): Promise<void> {
    const server = savedServer(this.#parts.storage);
    if (server === null) return;
    this.show({ at: "connecting", server, silent: false });
    try {
      const config = await readAuthConfig(() => this.#parts.readConfig(server), () => this.show({ at: "connecting", server, silent: true }), this.#parts.wait);
      checkConfig(server, config, this.#parts.own);
      this.show({ at: "running", site: await this.#parts.run(server, config) });
    } catch (error) {
      this.show({ at: "server", address: server.origin, error: words(error) });
    }
  }

  /** The user's Connect. Rejects, in words for them, when the address will not do. */
  async connect(address: string): Promise<void> {
    const server = parseServer(address);
    const config = await this.#parts.readConfig(server).catch(() => {
      throw new Error("The server does not answer");
    });
    checkConfig(server, config, this.#parts.own);
    const site = await this.#parts.run(server, config);
    try {
      saveServer(this.#parts.storage, server);
    } catch {
      this.#parts.tell("This server was not saved", "This device's storage is full or damaged, so the app will ask for the server again next time.");
    }
    this.show({ at: "running", site });
  }

  /** The user's Sign out: saves their last edits first, and asks when it cannot. */
  async signOut(): Promise<void> {
    await this.#leave("Could not sign out", async () => void (await this.#signOut()));
  }

  /**
   * The user's Change server: signs out, forgets every sign-in and the
   * server's address, and starts the app anew, at the first screen. When
   * they decline, or the phone cannot forget the sign-in, the server stays.
   * A server that has not answered yet leaves the user's settings and edits
   * on the phone: nothing could save them, and the user was not asked.
   */
  async changeServer(): Promise<void> {
    await this.#leave("The server was not changed", async () => {
      const { ask, forget, storage, wait, reload } = this.#parts;
      if (!(await ask("Sign out and choose another server?", "Change server"))) return;
      if (!(await this.#signOut())) return;
      await forget();
      saveServer(storage, null);
      await Promise.race([this.#site?.auth?.revoked(), wait(REVOKE_WAIT_MS)]);
      await reload();
    });
  }

  get #site(): RunningSite | null {
    return this.stage.at === "running" ? this.stage.site : null;
  }

  /** False when the user would rather stay. */
  async #signOut(): Promise<boolean> {
    const site = this.#site;
    if (!site?.signIn) return true;
    if (!(await site.store.session.saveNow()) && !(await this.#parts.ask(UNSAVED_QUESTION, "Sign out"))) return false;
    await site.signIn.signOutNow();
    return true;
  }

  /** One at a time; a failure is told under `title`. */
  async #leave(title: string, action: () => Promise<void>): Promise<void> {
    if (this.#leaving) return;
    this.#leaving = true;
    try {
      await action();
    } catch (error) {
      this.#parts.tell(title, `${words(error)}.`);
    } finally {
      this.#leaving = false;
    }
  }

  /** Go to `stage`. */
  show(stage: Stage): void {
    this.stage = stage;
    for (const listener of this.#listeners) listener();
  }
}

/** An error in words, to stand before a full stop. */
function words(error: unknown): string {
  return (error instanceof Error ? error.message : String(error)).replace(/\.$/, "");
}
