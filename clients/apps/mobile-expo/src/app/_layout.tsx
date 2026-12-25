// The whole app: the first run's screens, then the three tabs in the
// phone's own tab bar.

import { DarkTheme, ThemeProvider, useNavigationContainerRef } from "expo-router";
import type { ErrorBoundaryProps } from "expo-router";
import { NativeTabs } from "expo-router/native-tabs";
import { StatusBar } from "expo-status-bar";
import { useEffect, useSyncExternalStore } from "react";

import { begin, build, siteStore } from "../app-site.ts";
import { Clerk } from "../clerk.tsx";
import { followScreens, report } from "../monitoring.ts";
import type { RunningSite } from "../site.ts";
import { ConnectingScreen } from "../start/ConnectingScreen.tsx";
import { FailedScreen } from "../start/FailedScreen.tsx";
import { ServerScreen } from "../start/ServerScreen.tsx";
import { SignInScreen } from "../start/SignInScreen.tsx";
import { COLOUR } from "../ui/theme.ts";
import { SiteContext } from "../ui/use-site.tsx";

const THEME = { ...DarkTheme, colors: { ...DarkTheme.colors, background: COLOUR.page, card: COLOUR.bar, border: COLOUR.line, text: COLOUR.text, primary: COLOUR.bright } };

/** In place of the screens when drawing one failed; the sound goes on. */
export function ErrorBoundary({ error, retry }: ErrorBoundaryProps) {
  useEffect(() => report(error), [error]);
  return <FailedScreen onRetry={() => void retry()} />;
}

export default function RootLayout() {
  const stage = useSyncExternalStore(siteStore.subscribe, siteStore.getSnapshot);
  useEffect(begin, []);
  const router = useNavigationContainerRef();
  useEffect(() => followScreens(router), [router]);
  const site = stage.at === "running" ? stage.site : null;
  return (
    <ThemeProvider value={THEME}>
      <StatusBar style="light" />
      {build.kind === "app" && site?.native === true && <Clerk issuer={build.issuer} />}
      {stage.at === "server" && <ServerScreen address={stage.address} error={stage.error} />}
      {stage.at === "connecting" && <ConnectingScreen server={stage.server} silent={stage.silent} />}
      {site !== null && <Site site={site} />}
    </ThemeProvider>
  );
}

function Site({ site }: { site: RunningSite }) {
  const { store, signIn } = site;
  // Only signing in and out redraws the tabs, not every call.
  const signedOut = useSyncExternalStore(store.subscribe, () => store.status.state === "signed_out");
  // Counts the answers too, so that one that failed says why.
  useSyncExternalStore(store.subscribe, () => signIn?.answers ?? 0);
  if (signedOut) return <SignInScreen site={site} reason={store.status.state === "signed_out" ? store.status.reason : null} />;
  return (
    <SiteContext value={site}>
      <Tabs />
    </SiteContext>
  );
}

function Tabs() {
  return (
    <NativeTabs backgroundColor={COLOUR.bar} tintColor={COLOUR.bright} iconColor={{ default: COLOUR.dim, selected: COLOUR.bright }} labelStyle={{ default: { color: COLOUR.dim }, selected: { color: COLOUR.bright } }} indicatorColor={COLOUR.edge} rippleColor={COLOUR.edge} labelVisibilityMode="labeled">
      <NativeTabs.Trigger name="index">
        <NativeTabs.Trigger.Icon sf="dot.radiowaves.left.and.right" md="radio" />
        <NativeTabs.Trigger.Label>Scanner</NativeTabs.Trigger.Label>
      </NativeTabs.Trigger>
      <NativeTabs.Trigger name="library">
        <NativeTabs.Trigger.Icon sf={{ default: "books.vertical", selected: "books.vertical.fill" }} md="library_books" />
        <NativeTabs.Trigger.Label>Library</NativeTabs.Trigger.Label>
      </NativeTabs.Trigger>
      <NativeTabs.Trigger name="profile">
        <NativeTabs.Trigger.Icon sf={{ default: "person", selected: "person.fill" }} md="person" />
        <NativeTabs.Trigger.Label>Profile</NativeTabs.Trigger.Label>
      </NativeTabs.Trigger>
    </NativeTabs>
  );
}
