/**
 * The app has no links into its screens: what opens its scheme is the end
 * of a sign-in, which app-site.ts and Clerk's SDK listen for themselves.
 */
export function redirectSystemPath({ initial }: { path: string; initial: boolean }): string | null {
  return initial ? "/" : null;
}
