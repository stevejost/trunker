// The app's own native plugin (android/.../TrunkerPlugin.java and
// ios/.../TrunkerPlugin.swift), typed.

import { Capacitor, registerPlugin } from "@capacitor/core";
import type { PluginListenerHandle } from "@capacitor/core";

/** What the notification and the lock screen show. */
export type NowPlaying = { title: string; text: string; muted: boolean };

/** How the page is doing, sent every BEAT_MS. */
export type Beat = {
  /** How late this beat's timer ran, in ms. */
  lateMs: number;
  /** `document.visibilityState`. */
  page: string;
  /** The connection's state. */
  wire: string;
  /** Connections lost since the page started. */
  reconnects: number;
  /** The AudioContext's state; "none" before audio was started. */
  audio: string;
  /** Samples the output pulled since the last beat. */
  samples: number;
};

/** Why the page stops the service, for the log: these words and no others, as the log may be shared. */
export type StopReason = "signed out" | "sound failed" | "server changed";

/** What the native side tells the page. */
export type NativeEvents = {
  /** Play or pause: lock screen, notification, headset, or another app that took the sound for good. */
  control: { action: "play" | "pause" };
  /** Another app has the sound for a while (a call, a navigation prompt), or gave it back. */
  interrupted: { on: boolean };
  /** The service ended by itself; `why` is its word for the log. */
  stopped: { why: string };
  /** The phone moved to another network. */
  network: Record<string, never>;
  /** The app came to the front or left it. */
  visible: { on: boolean };
  /** The sign-in provider's answer, while the app runs. */
  signInAnswer: { url: string };
};

export interface TrunkerNative {
  /** A page begins: ends what an earlier page left playing. `launchUrl` is the sign-in answer that opened the app. */
  attach(): Promise<{ launchUrl: string | null; redirectUri: string }>;
  /** Start the media service, or update it when it runs. Rejects when the system does not allow it. */
  startPlayback(now: NowPlaying): Promise<void>;
  updatePlayback(now: NowPlaying): Promise<void>;
  /** Stop the service; no `stopped` event follows. */
  stopPlayback(options: { why: StopReason }): Promise<void>;
  /** Show the provider's page in the system browser. */
  openSignIn(options: { url: string }): Promise<void>;
  /** Sign in with Google's own account picker, through Clerk's SDK (ClerkSignIn.kt). Rejects, in words for the user, when that did not work. */
  clerkSignIn(options: { publishableKey: string }): Promise<void>;
  /** A token from the JWT template, never `replace`; null when nobody is signed in. Rejects when it cannot be had now. */
  clerkToken(options: { publishableKey: string; template: string; replace: string | null }): Promise<{ token: string | null }>;
  clerkSignOut(options: { publishableKey: string }): Promise<void>;
  secretGet(options: { key: string }): Promise<{ value: string | null }>;
  secretSet(options: { key: string; value: string }): Promise<void>;
  secretRemove(options: { key: string }): Promise<void>;
  /** Forget every secret. */
  secretClear(): Promise<void>;
  beat(beat: Beat): Promise<void>;
  /** The log, one JSON object a line, oldest first. */
  readDiagnostics(): Promise<{ log: string }>;
  clearDiagnostics(): Promise<void>;
  /** Offer the log to other apps. */
  shareDiagnostics(): Promise<void>;
  /** Android only: ask the user to exempt the app from battery optimisation. */
  askBatteryExemption(): Promise<void>;
  addListener<K extends keyof NativeEvents>(event: K, listener: (data: NativeEvents[K]) => void): Promise<PluginListenerHandle>;
}

/** Whether this is the iOS app. */
export const isIos = Capacitor.getPlatform() === "ios";

export const native = registerPlugin<TrunkerNative>("Trunker", {
  // `vite` in a desktop browser, to work on the screens; not in the build.
  ...(import.meta.env.DEV ? { web: async () => (await import("./native-dev.ts")).devNative() } : {}),
});
