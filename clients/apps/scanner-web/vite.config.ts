// scanner-web's build. `p25 --web` (web-ui feature) serves dist/ under
// BASE, and the page opens /wire/signal on its own origin. The dev server
// proxies /wire, a prefix of /wire/signal, and a gateway's /auth to a
// running p25 or gateway (see
// README.md): the browser's Origin and Host both stay the dev server's,
// which is what p25's same-origin check compares, so neither is
// rewritten.

import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

/** Where p25 --web serves the app; crates/p25/build.rs embeds dist/ there. */
const BASE = "/app/";

/** The p25 --web address the dev server forwards /wire to. */
const ENGINE = process.env["TRUNKER_WEB"] ?? "127.0.0.1:8080";

export default defineConfig({
  base: BASE,
  plugins: [react(), tailwindcss()],
  server: {
    proxy: {
      "/wire": { target: `ws://${ENGINE}`, ws: true },
      "/auth": { target: `http://${ENGINE}` },
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
  },
});
