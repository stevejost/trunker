import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { AUTH_CONFIG_PATH, AuthClient, fetchAuthConfig } from "@trunker/auth";
import { SIGNAL_WIRE_PATH, WireConnection, wireUrl } from "@trunker/client-core";

import { App } from "./App.tsx";
import type { SignalFeed } from "./App.tsx";
import { AudioOutput } from "./audio/output.ts";
import { browserAuth, takeCallback } from "./platform/browser-auth.ts";
import { LocalStorage } from "./platform/local-storage.ts";
import { ScannerStore } from "./scanner/store.ts";
import { SignIn, readAuthConfig } from "./sign-in.ts";
import { SignalStore } from "./signal/store.ts";
import "./styles.css";

const root = document.getElementById("root");
if (root === null) throw new Error("index.html has no #root element");

// Signing in (#204), when the server is a gateway that needs it. First of
// all, a code the provider sent the user back with leaves the address bar.
const callback = takeCallback(window);
const authConfig = await readAuthConfig(
  () => fetchAuthConfig(AUTH_CONFIG_PATH),
  () => {
    root.textContent = "The server does not answer. Trying again..."; // until React renders
  },
);
const auth = authConfig === null ? null : new AuthClient({ server: window.location.origin, config: authConfig, platform: browserAuth(window) });
const signIn = auth === null ? null : new SignIn(auth, {
  save: () => scanner.session.saveNow(),
  confirm: (question) => window.confirm(question),
  signedOut: () => scanner.signedOut(),
});
if (signIn !== null && callback !== null) {
  const route = await signIn.complete(callback);
  if (route !== null) window.history.replaceState(null, "", route);
}

// The scanner: one session on /wire for the page's life, settings in
// localStorage under the vanilla page's keys, audio through Web Audio.
const scanner = new ScannerStore({
  url: wireUrl(window.location),
  storage: new LocalStorage(),
  output: (store) => new AudioOutput(store.session.audio, () => store.outputChanged()),
  ...(auth === null ? {} : { tokens: auth, onSignedOutElsewhere: () => void signIn?.signOutNow() }),
});
scanner.start();
// Another tab changed the library or the user's copy of their profile:
// follow it, or this tab's next edit would undo that one's.
window.addEventListener("storage", (event) => scanner.session.storageChanged(event.key));
// A phone or a background tab that comes back reconnects at once, not
// after the backoff it built up while away.
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") scanner.retryNow();
});

// The signal screen (admin): its own connection to the signal-only
// endpoint (#280), whose socket never carries an event or audio, so never
// a unit ID. Made on the first visit; connected while the screen shows.
let feed: SignalFeed | null = null;
function signalFeed(): SignalFeed {
  if (feed !== null) return feed;
  let connection: WireConnection | null = null;
  const store = new SignalStore((command) => connection?.send(command) ?? false);
  const opened = new WireConnection({
    url: wireUrl(window.location, SIGNAL_WIRE_PATH),
    onMessage: (message) => store.onMessage(message),
    onStatus: (status) => store.onStatus(status),
  });
  connection = opened;
  feed = { store, start: () => opened.start(), stop: () => opened.stop() };
  return feed;
}

createRoot(root).render(
  <StrictMode>
    <App scanner={scanner} signal={signalFeed} signIn={signIn} />
  </StrictMode>,
);
