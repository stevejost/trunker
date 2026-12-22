import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { SIGNAL_WIRE_PATH, WireConnection, wireUrl } from "@trunker/client-core";

import { App } from "./App.tsx";
import type { SignalFeed } from "./App.tsx";
import { AudioOutput } from "./audio/output.ts";
import { LocalStorage } from "./platform/local-storage.ts";
import { LAN_ROLE } from "./role.ts";
import { ScannerStore } from "./scanner/store.ts";
import { SignalStore } from "./signal/store.ts";
import "./styles.css";

// The scanner: one session on /wire for the page's life, settings in
// localStorage under the vanilla page's keys, audio through Web Audio.
const scanner = new ScannerStore({
  url: wireUrl(window.location),
  storage: new LocalStorage(),
  output: (store) => new AudioOutput(store.session.audio, () => store.outputChanged()),
});
scanner.start();
// Another tab changed the library: follow it, or this tab's next edit
// would undo that one's.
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

const root = document.getElementById("root");
if (root === null) throw new Error("index.html has no #root element");
createRoot(root).render(
  <StrictMode>
    <App scanner={scanner} signal={signalFeed} role={LAN_ROLE} />
  </StrictMode>,
);
