// What the screens read: the running site, redrawn with its scanner.

import { useIsFocused } from "expo-router";
import { createContext, useCallback, useContext, useSyncExternalStore } from "react";
import { AppState } from "react-native";

import { pageRole } from "@trunker/scanner-web/role.ts";
import type { Role } from "@trunker/scanner-web/role.ts";
import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

import type { RunningSite } from "../site.ts";

export const SiteContext = createContext<RunningSite | null>(null);

export function useSite(): RunningSite {
  const site = useContext(SiteContext);
  if (site === null) throw new Error("this screen is shown on a running site only");
  return site;
}

function onAppState(listener: () => void): () => void {
  const subscription = AppState.addEventListener("change", listener);
  return () => subscription.remove();
}

/** Whether the user can see this screen. */
export function useSeen(): boolean {
  const focused = useIsFocused();
  const active = useSyncExternalStore(onAppState, () => AppState.currentState !== "background");
  return focused && active;
}

const nothing = () => () => {};

/** The scanner, redrawn at each of its changes while this screen is seen: every tab stays in memory, and so does the app while it plays. */
export function useScanner(): ScannerStore {
  const { store } = useSite();
  const seen = useSeen();
  const version = useCallback(() => (seen ? store.getSnapshot() : -1), [store, seen]);
  useSyncExternalStore(seen ? store.subscribe : nothing, version);
  return store;
}

/** The user's role on this site. */
export function roleOf({ signIn, store }: RunningSite): Role {
  return pageRole(signIn !== null, store.session.connection.role);
}
