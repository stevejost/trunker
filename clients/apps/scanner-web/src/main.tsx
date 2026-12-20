import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { SIGNAL_WIRE_PATH, WireConnection, wireUrl } from "@trunker/client-core";

import { App } from "./App.tsx";
import { SignalStore } from "./signal/store.ts";
import "./styles.css";

// One connection and one store for the page's life. The connection's
// sender is late-bound because the store is built first. The page opens
// the signal-only endpoint (#280): its socket never carries an event or
// audio, so never a unit ID.
let connection: WireConnection | null = null;
const store = new SignalStore((command) => connection?.send(command) ?? false);
connection = new WireConnection({
  url: wireUrl(window.location, SIGNAL_WIRE_PATH),
  onMessage: (message) => store.onMessage(message),
  onStatus: (status) => store.onStatus(status),
});
connection.start();

const root = document.getElementById("root");
if (root === null) throw new Error("index.html has no #root element");
createRoot(root).render(
  <StrictMode>
    <App store={store} />
  </StrictMode>,
);
