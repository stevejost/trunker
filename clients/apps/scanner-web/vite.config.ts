// scanner-web's build. `p25 --web` (web-ui feature) serves dist/ under
// BASE, and the page opens /wire/signal on its own origin. The dev server
// proxies /wire, a prefix of /wire/signal, and a gateway's /auth to a
// running p25 or gateway (see
// README.md): the browser's Origin and Host both stay the dev server's,
// which is what p25's same-origin check compares, so neither is
// rewritten.

import { sentryVitePlugin } from "@sentry/bundler-plugins/vite";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

/** Where p25 --web serves the app; crates/p25/build.rs embeds dist/ there. */
const BASE = "/app/";

/** The p25 --web address the dev server forwards /wire to. */
const ENGINE = process.env["TRUNKER_WEB"] ?? "127.0.0.1:8080";

/** The Sentry project the page reports errors to; without one it holds no Sentry at all. */
const SENTRY_DSN = process.env["SENTRY_DSN"] ?? "";
const RELEASE = process.env["SENTRY_RELEASE"] ?? "";

/**
 * Marks each file and its source map with an ID by which Sentry pairs
 * them. The maps are uploaded apart from the build, which needs no token.
 */
const markFiles = () => sentryVitePlugin({ telemetry: false, sourcemaps: { disable: "disable-upload" }, release: { create: false, inject: false } });

export default defineConfig({
  base: BASE,
  plugins: [react(), tailwindcss(), ...(SENTRY_DSN === "" ? [] : [markFiles()])],
  define: { __SENTRY_DSN__: JSON.stringify(SENTRY_DSN), __RELEASE__: JSON.stringify(RELEASE) },
  server: {
    proxy: {
      "/wire": { target: `ws://${ENGINE}`, ws: true },
      "/auth": { target: `http://${ENGINE}` },
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    // Beside the files but not named in them: not for the server to serve.
    sourcemap: SENTRY_DSN === "" ? false : "hidden",
  },
});
