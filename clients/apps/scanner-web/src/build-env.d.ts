// What vite.config.ts fills in from the build's environment.

/** The Sentry project to report to; empty to report nothing. */
declare const __SENTRY_DSN__: string;

/** The version named in reports; empty when the build was not told. */
declare const __RELEASE__: string;
