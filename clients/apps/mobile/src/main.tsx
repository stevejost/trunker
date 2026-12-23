// The app's page, on Android and iOS: choose a server once, then the web app's own
// screens, joined to the phone: the media service, the lock screen, the
// system browser for signing in, and the network.

import { CapacitorHttp } from "@capacitor/core";
import { createRoot } from "react-dom/client";

import { AUTH_CONFIG_PATH, AuthClient, fetchAuthConfig } from "@trunker/auth";
import type { AuthConfig, ServerAuth } from "@trunker/auth";
import { AudioOutput } from "@trunker/scanner-web/audio/output.ts";
import { LocalStorage } from "@trunker/scanner-web/platform/local-storage.ts";
import { startApp } from "@trunker/scanner-web/start.tsx";
import type { StartedApp } from "@trunker/scanner-web/start.tsx";

import { appAuth, signInAnswer } from "./app-auth.ts";
import { clerkAuth, publishableKey } from "./clerk-auth.ts";
import "./app.css";
import { BackgroundOutput, CountingSource } from "./background-output.ts";
import { changeServer } from "./change-server.ts";
import { Footer } from "./components/Footer.tsx";
import { ServerScreen } from "./components/ServerScreen.tsx";
import { BEAT_MS, Heart } from "./diagnostics.ts";
import { Lifecycle, nowPlayingText, playWhenConnected } from "./lifecycle.ts";
import { isIos, native } from "./native.ts";
import { nativeFetch } from "./native-fetch.ts";
import { declarePlayback } from "./playback-session.ts";
import { checkConfig, parseServer, saveServer, savedServer } from "./server.ts";

/** The build's TRUNKER_SERVER, or "" (vite.config.ts). */
declare const __DEFAULT_SERVER__: string;
/** The build's TRUNKER_CLERK_ISSUER, or "" (vite.config.ts). */
declare const __CLERK_ISSUER__: string;
/** Clerk's SDK is in the Android app only, so far. */
const clerkIssuer = isIos ? "" : __CLERK_ISSUER__;

const storage = new LocalStorage();
const fetch = nativeFetch(CapacitorHttp);

function element(id: string): HTMLElement {
  const found = document.getElementById(id);
  if (found === null) throw new Error(`index.html has no #${id} element`);
  return found;
}

/** Ask for the server until one will do. */
function chooseServer(root: HTMLElement, address: string, error: string | null): Promise<URL> {
  const screen = createRoot(root);
  return new Promise((resolve) => {
    const connect = async (typed: string) => {
      const server = parseServer(typed);
      const config = await fetchAuthConfig(new URL(AUTH_CONFIG_PATH, server).href, fetch).catch(() => {
        throw new Error("The server does not answer");
      });
      checkConfig(server, config);
      saveServer(storage, server);
      screen.unmount();
      resolve(server);
    };
    screen.render(<ServerScreen address={address} error={error} connect={connect} />);
  });
}

/** Connect the running app to what the phone tells it, and report how the page does. */
async function join(app: StartedApp, output: BackgroundOutput, redirectUri: string): Promise<void> {
  const { scanner } = app;
  const lifecycle = new Lifecycle(scanner, output, native);
  const heart = new Heart(() => performance.now(), () => ({
    page: document.visibilityState,
    wire: scanner.status.state,
    audio: output.state,
    samples: output.source.take(),
  }));
  // The app's WebView needs no tap before sound, unlike a browser.
  const play = playWhenConnected(scanner, () => document.visibilityState === "visible");
  scanner.subscribe(() => {
    heart.wire(scanner.status.state);
    lifecycle.changed();
    play();
  });
  setInterval(() => {
    void native.beat(heart.beat());
    void output.revive().catch(() => {}); // tried again at the next beat
  }, BEAT_MS);
  await native.addListener("control", ({ action }) => lifecycle.control(action));
  await native.addListener("interrupted", ({ on }) => output.setInterrupted(on));
  await native.addListener("stopped", () => void lifecycle.serviceStopped());
  await native.addListener("network", () => lifecycle.networkChanged());
  await native.addListener("visible", ({ on }) => lifecycle.setVisible(on));
  await native.addListener("signInAnswer", ({ url }) => {
    const answer = signInAnswer(url, redirectUri);
    if (answer !== null) void app.completeSignIn(answer);
  });
}

/** Native sign-in to `server`, or null. Ends a sign-in made in the browser by an earlier version of the app. */
function nativeAuth(server: URL, config: AuthConfig, redirectUri: string, signedIn: () => void): ServerAuth | null {
  const auth = clerkAuth(config, clerkIssuer, native, signedIn);
  if (auth !== null) {
    const browser = new AuthClient({ server: server.origin, config, platform: appAuth(native, redirectUri), fetch });
    void browser.signOut().catch(() => {}); // tried again at the next start
  }
  return auth;
}

/** Forget the SDK's session, which outlives the page and is not among the app's secrets. */
async function forgetNativeSignIn(): Promise<void> {
  if (clerkIssuer !== "") await native.clerkSignOut({ publishableKey: publishableKey(clerkIssuer) });
}

/** Start the web app on `server`. Rejects when its sign-in is not one the app may use. */
async function start(root: HTMLElement, server: URL, launchUrl: string | null, redirectUri: string): Promise<StartedApp> {
  const app: StartedApp = await startApp(root, {
    server,
    fetch,
    auth: appAuth(native, redirectUri),
    nativeAuth: (config) => nativeAuth(server, config, redirectUri, () => void app.completeSignIn("")),
    callback: signInAnswer(launchUrl, redirectUri),
    checkConfig: (config) => checkConfig(server, config),
    output: (store) => {
      const source = new CountingSource(store.session.audio);
      const onChange = () => store.outputChanged();
      return new BackgroundOutput({ source, sound: new AudioOutput(source, onChange), service: native, nowPlaying: () => nowPlayingText(store), onChange });
    },
  });
  await join(app, app.scanner.output as BackgroundOutput, redirectUri);
  return app;
}

declarePlayback(navigator);
const root = element("root");
const { launchUrl, redirectUri } = await native.attach();
let app: StartedApp | null = null;

const onChangeServer = () => changeServer({
  app,
  native,
  confirm: (question) => window.confirm(question),
  alert: (message) => window.alert(message),
  forgetNativeSignIn,
  forgetServer: () => saveServer(storage, null),
  reload: () => window.location.reload(),
  wait: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
});

let server = savedServer(storage) ?? (await chooseServer(root, __DEFAULT_SERVER__, null));
createRoot(element("footer")).render(<Footer native={native} changeServer={onChangeServer} />);
while (app === null) {
  try {
    app = await start(root, server, launchUrl, redirectUri);
  } catch (error) {
    root.textContent = "";
    await forgetNativeSignIn().catch(() => {}); // a token is only ever sent to the server it names
    server = await chooseServer(root, server.origin, error instanceof Error ? error.message : String(error));
  }
}
