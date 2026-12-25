// The app shell: the shared header, then the screen the hash names. The
// scanner runs for the page's life (its audio keeps playing on the Signal
// screen); the signal feed connects only while its screen shows. Signed out
// of a gateway that needs signing in, a panel takes the screens' place.

import { useCallback, useEffect, useState, useSyncExternalStore } from "react";

import { Header } from "./components/Header.tsx";
import { LibraryScreen } from "./components/library/LibraryScreen.tsx";
import { ScannerHeaderControls, ScannerPill } from "./components/scanner/HeaderControls.tsx";
import { ScannerScreen } from "./components/scanner/ScannerScreen.tsx";
import { SignalPill, SignalScreen } from "./components/SignalScreen.tsx";
import { SignInPanel } from "./components/SignInPanel.tsx";
import { StatusScreen } from "./components/StatusScreen.tsx";
import { pageRole, seesSignal, seesStatus } from "./role.ts";
import { ROUTE_HREF, routeOf } from "./routes.ts";
import type { Route } from "./routes.ts";
import type { ScannerStore } from "./scanner/store.ts";
import type { SignIn } from "./sign-in.ts";
import type { SignalStore } from "./signal/store.ts";

/** The signal screen's store and its connection, made on the first visit. */
export type SignalFeed = { store: SignalStore; start: () => void; stop: () => void };

/** The screen the hash names; `mayGo` can keep the user where they are. */
function useRoute(mayGo: (to: Route) => boolean) {
  const [hash, setHash] = useState(() => window.location.hash);
  useEffect(() => {
    const update = () => {
      const next = window.location.hash;
      if (next === hash) return;
      if (mayGo(routeOf(next))) setHash(next);
      else window.location.hash = hash;
    };
    window.addEventListener("hashchange", update);
    return () => window.removeEventListener("hashchange", update);
  }, [hash, mayGo]);
  return routeOf(hash);
}

/** `signIn` is null when the server needs no signing in. */
export function App(props: { scanner: ScannerStore; signal: () => SignalFeed; signIn: SignIn | null }) {
  const { scanner, signIn } = props;
  useSyncExternalStore(scanner.subscribe, scanner.getSnapshot);
  const role = pageRole(signIn !== null, scanner.session.connection.role);
  const mayGo = useCallback(
    (to: Route) => {
      if (to === "library" || !scanner.libraryUnsaved) return true;
      if (!window.confirm("Leave the Library without saving? Your changes will be lost.")) return false;
      scanner.discardLibrary();
      return true;
    },
    [scanner],
  );
  const requested = useRoute(mayGo);
  const status = seesStatus(signIn !== null, role);
  const hidden = (requested === "signal" && !seesSignal(role)) || (requested === "status" && !status);
  const route = hidden ? "scanner" : requested;
  const feed = route === "signal" ? props.signal() : null;
  useEffect(() => {
    if (feed === null) return;
    feed.start();
    return () => feed.stop();
  }, [feed]);
  const name = scanner.session.systemName;
  useEffect(() => {
    document.title = name === null ? `trunker ${route}` : `${name} · trunker ${route}`;
  }, [name, route]);

  const showHistory = () => {
    scanner.setOpen("recent", true);
    if (route !== "scanner") window.location.hash = ROUTE_HREF.scanner;
    requestAnimationFrame(() => {
      const recent = document.getElementById("recent");
      recent?.scrollIntoView({ block: "start" });
      recent?.focus({ preventScroll: true });
    });
  };

  if (signIn !== null && scanner.status.state === "signed_out") {
    // A new panel for an answer that comes while it shows (the Android app), to say why it failed.
    return <SignInPanel key={signIn.answers} signIn={signIn} reason={scanner.status.reason} />;
  }

  return (
    <div className="flex min-h-screen flex-col">
      <Header route={route} role={role} status={status} onHistory={showHistory} pill={feed !== null ? <SignalPill store={feed.store} /> : <ScannerPill store={scanner} />}>
        {feed !== null ? (
          <span className="rounded-md border border-edge px-2.5 py-1 text-xs font-semibold tracking-wider text-zinc-300">ADMIN ONLY</span>
        ) : (
          <ScannerHeaderControls store={scanner} role={role} signIn={signIn} />
        )}
      </Header>
      {feed !== null && <SignalScreen store={feed.store} />}
      {route === "library" && <LibraryScreen store={scanner} />}
      {route === "status" && <StatusScreen store={scanner} />}
      {route === "scanner" && <ScannerScreen store={scanner} role={role} />}
    </div>
  );
}
