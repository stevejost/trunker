// Starting the app: what the browser page (main.tsx) and the Android app
// (apps/mobile, #247) share. What differs between them comes as an
// AppHost: where the server is, how signing in reaches the provider, and
// the sound output. No styles here: each entry point brings its own.

import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { AUTH_CONFIG_PATH, AuthClient, fetchAuthConfig } from "@trunker/auth";
import type { AuthConfig, AuthPlatform, Fetch, ServerAuth } from "@trunker/auth";
import { SIGNAL_WIRE_PATH, WireConnection, wireUrl } from "@trunker/client-core";

import { App } from "./App.tsx";
import type { SignalFeed } from "./App.tsx";
import { LocalStorage } from "./platform/local-storage.ts";
import { ScannerStore } from "./scanner/store.ts";
import type { Output } from "./scanner/store.ts";
import { SignIn, completeWhileRunning, configProblem, readAuthConfig } from "./sign-in.ts";
import { SignalStore } from "./signal/store.ts";

/** What the app needs from where it runs. */
export type AppHost = {
  /** The server: the page's own origin, or the one the user chose. */
  server: URL;
  /** Requests to the server's `/auth/config` and the sign-in provider; the browser's `fetch` by default. */
  fetch?: Fetch;
  auth: AuthPlatform;
  /** The platform's own way to sign in to a server that says `config`; null for the provider's page, through `auth`. */
  nativeAuth?: (config: AuthConfig) => ServerAuth | null;
  /** The sign-in answer that opened the app, or null. */
  callback: string | null;
  /** Throws when the app must not use a server that says this about signing in; `startApp` then rejects. */
  checkConfig?: (config: AuthConfig | null) => void;
  /** The sound output of `store`. */
  output: (store: ScannerStore) => Output;
};

/** The app, running. */
export type StartedApp = {
  scanner: ScannerStore;
  /** Null when the server needs no signing in. */
  signIn: SignIn | null;
  /** Finish a sign-in whose answer came while the app runs. */
  completeSignIn: (callbackUrl: string) => Promise<void>;
  /** Resolves when the provider has dealt with a sign-out, which itself does not wait for it. */
  revoked: () => Promise<void>;
};

/** Ask the server how to sign in, connect, and render into `root`. */
export async function startApp(root: HTMLElement, host: AppHost): Promise<StartedApp> {
  const { server } = host;
  // Signing in (#204), when the server is a gateway that needs it.
  const config = await readAuthConfig(
    () => fetchAuthConfig(new URL(AUTH_CONFIG_PATH, server).href, host.fetch),
    (error) => {
      root.textContent = `${configProblem(error)}. Trying again...`; // until React renders
    },
  );
  host.checkConfig?.(config);
  const fetchOption = host.fetch === undefined ? {} : { fetch: host.fetch };
  const auth: ServerAuth | null =
    config === null ? null : (host.nativeAuth?.(config) ?? new AuthClient({ server: server.origin, config, platform: host.auth, ...fetchOption }));
  const signIn = auth === null ? null : new SignIn(auth, {
    save: () => scanner.session.saveNow(),
    confirm: (question) => window.confirm(question),
    signedOut: () => scanner.signedOut(),
  });
  if (signIn !== null && host.callback !== null) {
    const route = await signIn.complete(host.callback);
    if (route !== null) window.history.replaceState(null, "", route);
  }

  // The scanner: one session on /wire for the page's life, settings in
  // localStorage under the vanilla page's keys.
  const scanner = new ScannerStore({
    url: wireUrl(server),
    storage: new LocalStorage(),
    output: host.output,
    ...(auth === null ? {} : { tokens: auth, onSignedOutElsewhere: () => void signIn?.signOutNow() }),
  });
  scanner.start();

  createRoot(root).render(
    <StrictMode>
      <App scanner={scanner} signal={signalFeed(server)} signIn={signIn} />
    </StrictMode>,
  );
  return {
    scanner,
    signIn,
    completeSignIn: async (callbackUrl) => {
      if (signIn !== null) await completeWhileRunning(scanner, signIn, callbackUrl, (route) => (window.location.hash = route));
    },
    revoked: async () => auth?.revoked(),
  };
}

/**
 * The signal screen (admin): its own connection to the signal-only
 * endpoint (#280), whose socket never carries an event or audio, so never
 * a unit ID. Made on the first visit; connected while the screen shows.
 */
function signalFeed(server: URL): () => SignalFeed {
  let feed: SignalFeed | null = null;
  return () => {
    if (feed !== null) return feed;
    let connection: WireConnection | null = null;
    const store = new SignalStore((command) => connection?.send(command) ?? false);
    const opened = new WireConnection({
      url: wireUrl(server, SIGNAL_WIRE_PATH),
      onMessage: (message) => store.onMessage(message),
      onStatus: (status) => store.onStatus(status),
    });
    connection = opened;
    feed = { store, start: () => opened.start(), stop: () => opened.stop() };
    return feed;
  };
}
