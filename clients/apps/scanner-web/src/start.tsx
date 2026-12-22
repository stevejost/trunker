// Starting the app: what the browser page (main.tsx) and the Android app
// (apps/mobile, #247) share. What differs between them comes as an
// AppHost: where the server is, how signing in reaches the provider, and
// the sound output. No styles here: each entry point brings its own.

import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { AUTH_CONFIG_PATH, AuthClient, fetchAuthConfig } from "@trunker/auth";
import type { AuthConfig, AuthPlatform, Fetch } from "@trunker/auth";
import { SIGNAL_WIRE_PATH, WireConnection, wireUrl } from "@trunker/client-core";

import { App } from "./App.tsx";
import type { SignalFeed } from "./App.tsx";
import { LocalStorage } from "./platform/local-storage.ts";
import { ScannerStore } from "./scanner/store.ts";
import type { Output } from "./scanner/store.ts";
import { SignIn, readAuthConfig } from "./sign-in.ts";
import { SignalStore } from "./signal/store.ts";

/** What the app needs from where it runs. */
export type AppHost = {
  /** The server: the page's own origin, or the one the user chose. */
  server: URL;
  /** Requests to the server's `/auth/config` and the sign-in provider; the browser's `fetch` by default. */
  fetch?: Fetch;
  auth: AuthPlatform;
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
};

/** Ask the server how to sign in, connect, and render into `root`. */
export async function startApp(root: HTMLElement, host: AppHost): Promise<StartedApp> {
  const { server } = host;
  // Signing in (#204), when the server is a gateway that needs it.
  const config = await readAuthConfig(
    () => fetchAuthConfig(new URL(AUTH_CONFIG_PATH, server).href, host.fetch),
    () => {
      root.textContent = "The server does not answer. Trying again..."; // until React renders
    },
  );
  host.checkConfig?.(config);
  const fetchOption = host.fetch === undefined ? {} : { fetch: host.fetch };
  const auth = config === null ? null : new AuthClient({ server: server.origin, config, platform: host.auth, ...fetchOption });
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
  return { scanner, signIn, completeSignIn: (callbackUrl) => completeSignIn(scanner, signIn, callbackUrl) };
}

async function completeSignIn(scanner: ScannerStore, signIn: SignIn | null, callbackUrl: string): Promise<void> {
  if (signIn === null) return;
  const route = await signIn.complete(callbackUrl);
  if (route !== null) window.location.hash = route;
  // Signed out, the connection waits for a start. Any other state is left
  // alone: an answer nobody asked for must not interrupt the scanner.
  if (scanner.status.state !== "signed_out") return;
  scanner.stop();
  scanner.start();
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
