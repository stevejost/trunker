// The browser page: served by `p25 --web` or a gateway, which is also the
// server it connects to.

import { AudioOutput } from "./audio/output.ts";
import { browserAuth, takeCallback } from "./platform/browser-auth.ts";
import { startApp } from "./start.tsx";
import "./styles.css";

const root = document.getElementById("root");
if (root === null) throw new Error("index.html has no #root element");

// First of all, a code the provider sent the user back with leaves the
// address bar.
const callback = takeCallback(window);
const { scanner } = await startApp(root, {
  server: new URL(window.location.origin),
  auth: browserAuth(window),
  callback,
  output: (store) => new AudioOutput(store.session.audio, () => store.outputChanged()),
});

// Another tab changed the library or the user's copy of their profile:
// follow it, or this tab's next edit would undo that one's.
window.addEventListener("storage", (event) => scanner.session.storageChanged(event.key));
// A phone or a background tab that comes back reconnects at once, not
// after the backoff it built up while away.
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") scanner.retryNow();
});
