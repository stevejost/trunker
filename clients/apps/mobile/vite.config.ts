// The Android app's page. `cap sync` copies dist/ into the APK, which
// serves it at https://localhost/. TRUNKER_SERVER prefills the server
// screen; it ends up in the APK, so an APK built with it is not for others.
// TRUNKER_CLERK_ISSUER is the one Clerk instance whose native sign-in the
// app may use (clerk-auth.ts); without it, every sign-in is in the browser.

import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

import { parseServer } from "./src/server.ts";

const server = process.env["TRUNKER_SERVER"];
const clerkIssuer = process.env["TRUNKER_CLERK_ISSUER"] ?? "";
if (clerkIssuer !== "" && clerkIssuer !== new URL(clerkIssuer).origin) throw new Error("TRUNKER_CLERK_ISSUER must be an origin, https://HOST");

export default defineConfig({
  base: "./",
  envDir: false, // no .env file decides what is in the APK
  define: {
    __DEFAULT_SERVER__: JSON.stringify(server ? parseServer(server).origin : ""),
    __CLERK_ISSUER__: JSON.stringify(clerkIssuer),
  },
  plugins: [react(), tailwindcss()],
  build: { outDir: "dist", emptyOutDir: true },
});
