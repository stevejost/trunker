// The native plugin's stand-in under `vite dev` in a desktop browser:
// secrets in memory, and a service that always runs. Never in the APK.

import type { TrunkerNative } from "./native.ts";

export function devNative(): TrunkerNative {
  const secrets = new Map<string, string>();
  const nothing = async () => {};
  return {
    attach: async () => ({ launchUrl: null, redirectUri: "com.example.trunker://signed-in" }),
    startPlayback: nothing,
    updatePlayback: async (now) => console.info("now playing", now),
    stopPlayback: nothing,
    openSignIn: async ({ url }) => void window.open(url),
    clerkSignIn: () => Promise.reject(new Error("not in a browser")),
    clerkToken: async () => ({ token: null }),
    clerkSignOut: nothing,
    secretGet: async ({ key }) => ({ value: secrets.get(key) ?? null }),
    secretSet: async ({ key, value }) => void secrets.set(key, value),
    secretRemove: async ({ key }) => void secrets.delete(key),
    secretClear: async () => secrets.clear(),
    beat: nothing,
    readDiagnostics: async () => ({ log: "" }),
    clearDiagnostics: nothing,
    shareDiagnostics: nothing,
    askBatteryExemption: nothing,
    addListener: async () => ({ remove: nothing }),
  };
}
