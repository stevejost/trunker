// The app's screens and their addresses. Hash routes: `p25 --web` serves
// one index.html at /app/, so a route never needs the server; the scanner
// is the landing screen (#253).

/** A screen of the app. */
export type Route = "scanner" | "library" | "signal" | "status";

/** The address of each screen, relative to the app's index. */
export const ROUTE_HREF: Readonly<Record<Route, string>> = {
  scanner: "#/",
  library: "#/library",
  signal: "#/signal",
  status: "#/status",
};

/** The screen a location hash names; anything unknown is the scanner. */
export function routeOf(hash: string): Route {
  const path = hash.replace(/^#\/?/, "").split(/[/?]/)[0] ?? "";
  return path === "signal" || path === "library" || path === "status" ? path : "scanner";
}
