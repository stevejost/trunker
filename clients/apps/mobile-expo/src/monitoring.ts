// Errors, crashes and load times reported to Sentry, in a build that names
// a project (see README.md); any other build sends nothing.
//
// Reports carry the user's ID and IP address and nothing a user hears or
// types: no requests (whose addresses name the server the user chose, and
// hold the sign-in's IDs), console lines or touches, no replay and no
// screenshots.

import { breadcrumbsIntegration, captureException, init, reactNativeTracingIntegration, reactNavigationIntegration, setUser } from "@sentry/react-native";

import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

/** Metro puts the value in where it is named in full. */
const dsn = process.env["EXPO_PUBLIC_SENTRY_DSN"] ?? "";

/** Times each screen. The SDK's own link to Expo Router does not know version 58, so followScreens makes it. */
const navigation = reactNavigationIntegration();

if (dsn !== "") {
  init({
    dsn,
    // Would send the links that open the app, and so the code of a sign-in.
    sendDefaultPii: false,
    // The one part of it that is wanted: the address a report comes from.
    _metadata: { sdk: { settings: { infer_ip: "auto" } } },
    // The first two take the place of the SDK's own by the same names.
    integrations: [
      breadcrumbsIntegration({ console: false, dom: false, xhr: false, fetch: false }),
      reactNativeTracingIntegration({ traceXHR: false, traceFetch: false }),
      navigation,
    ],
    enableNetworkBreadcrumbs: false, // iOS's own, which the integrations above do not reach
    tracesSampleRate: 1, // a few users
    tracePropagationTargets: [], // the sign-in provider gets no headers it does not know
    enableStallTracking: false, // a timer that never rests, for an app that plays for hours
  });
}

/** Follow the screens of the router whose container `ref` is. */
export function followScreens(ref: unknown): void {
  if (dsn !== "") navigation.registerNavigationContainer(ref);
}

/** Report an error that was dealt with. */
export function report(error: unknown): void {
  if (dsn !== "") captureException(error);
}

/** Name the signed-in user in reports, by the provider's ID, as it changes. */
export function followUser(store: ScannerStore): void {
  if (dsn === "") return;
  let known: string | null = null;
  const follow = () => {
    const { user } = store.session.connection;
    if (user === known) return;
    known = user;
    setUser(user === null ? null : { id: user });
  };
  store.subscribe(follow);
  follow();
}
