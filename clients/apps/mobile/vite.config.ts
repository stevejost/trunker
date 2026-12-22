// The Android app's page. `cap sync` copies dist/ into the APK, which
// serves it at https://localhost/. TRUNKER_SERVER prefills the server
// screen; it ends up in the APK, so an APK built with it is not for others.

import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

import { parseServer } from "./src/server.ts";

const server = process.env["TRUNKER_SERVER"];

export default defineConfig({
  base: "./",
  envDir: false, // no .env file decides what is in the APK
  define: { __DEFAULT_SERVER__: JSON.stringify(server ? parseServer(server).origin : "") },
  plugins: [react(), tailwindcss()],
  build: { outDir: "dist", emptyOutDir: true },
});
