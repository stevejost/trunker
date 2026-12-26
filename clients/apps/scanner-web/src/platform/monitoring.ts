// Errors and load times reported to Sentry, in a build that is given a
// project's DSN (see README.md); any other build does not hold this file.
//
// Reports carry the user's ID and IP address and nothing a user hears or
// types: no request bodies, headers, cookies, console lines or clicks
// (whose labels hold talkgroup names), no replay and no screenshots. Of the
// addresses of requests and pages they keep all but the query.

import { breadcrumbsIntegration, browserTracingIntegration, init, setUser } from "@sentry/react";
import type { ExhaustiveDataCollection } from "@sentry/react";

import { routeOf } from "../routes.ts";
import type { ScannerStore } from "../scanner/store.ts";

/** Everything the SDK can collect by itself; a new kind fails the build until decided on here. */
export const COLLECTED = {
  userInfo: true, // the IP address and the browser
  cookies: false,
  httpHeaders: { request: false, response: false },
  httpBodies: [],
  urlQueryParams: false,
  graphQL: { document: false, variables: false },
  genAI: { inputs: false, outputs: false },
  mcp: { inputs: false, outputs: false },
  databaseQueryData: false,
  queues: false,
  stackFrameVariables: false,
  frameContextLines: 5,
} satisfies ExhaustiveDataCollection;

/** Start reporting to the project `dsn`, as version `release` of the page. */
export function startMonitoring(dsn: string, release: string): void {
  init({
    dsn,
    ...(release === "" ? {} : { release }),
    dataCollection: COLLECTED,
    integrations: (defaults) => [
      // Console lines come from an integration of their own since version 11;
      // breadcrumbsIntegration has no option for them (monitoring.test.ts).
      ...defaults.filter(({ name }) => name !== "Console" && name !== "Breadcrumbs"),
      breadcrumbsIntegration({ dom: false }),
      browserTracingIntegration({
        enableInp: false, // it names the element clicked
        beforeStartSpan: (span) => ({ ...span, name: routeOf(window.location.hash) }),
      }),
    ],
    tracesSampleRate: 1, // a few users, each loading the page a few times a day
    tracePropagationTargets: [], // the sign-in provider refuses headers it does not know
  });
}

/** Name the signed-in user in reports, by the provider's ID, as it changes. */
export function followUser(scanner: ScannerStore): void {
  let known: string | null = null;
  const follow = () => {
    const { user } = scanner.session.connection;
    if (user === known) return;
    known = user;
    setUser(user === null ? null : { id: user });
  };
  scanner.subscribe(follow);
  follow();
}
