// Errors, crashes and load times reported to Sentry, in a build that names
// a project (see README.md); any other build sends nothing.
//
// Reports carry the user's ID and IP address and nothing a user hears or
// types: no request bodies, headers, console lines or touches, no replay
// and no screenshots.

import { breadcrumbsIntegration, captureException, init, setUser } from "@sentry/react-native";

import type { ScannerStore } from "@trunker/scanner-web/scanner/store.ts";

/** Metro puts the value in where it is named in full. */
const dsn = process.env["EXPO_PUBLIC_SENTRY_DSN"] ?? "";

if (dsn !== "") {
  init({
    dsn,
    sendDefaultPii: false, // the user is named by followUser, and by nothing else
    integrations: (defaults) => [...defaults.filter(({ name }) => name !== "Breadcrumbs"), breadcrumbsIntegration({ console: false, dom: false })],
    tracesSampleRate: 1, // a few users
    tracePropagationTargets: [], // the sign-in provider gets no headers it does not know
    enableStallTracking: false, // a timer that never rests, for an app that plays for hours
  });
  // The address the report comes from, before anyone signed in too.
  setUser({ ip_address: "{{auto}}" });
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
    setUser({ ip_address: "{{auto}}", ...(user === null ? {} : { id: user }) });
  };
  store.subscribe(follow);
  follow();
}
