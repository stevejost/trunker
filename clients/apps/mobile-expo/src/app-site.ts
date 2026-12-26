// The one SiteStore of the app, joined to the phone: the chosen server on
// disk, the sign-ins in the secure storage, and the scanner.

import * as Crypto from "expo-crypto";
import Constants from "expo-constants";
import { reloadAppAsync } from "expo";
import * as Linking from "expo-linking";
import Storage from "expo-sqlite/kv-store";
import * as WebBrowser from "expo-web-browser";
import { Alert } from "react-native";

import { AUTH_CONFIG_PATH, AuthClient, fetchAuthConfig } from "@trunker/auth";
import type { AuthConfig } from "@trunker/auth";
import { wireUrl } from "@trunker/client-core";
import { SignIn, completeWhileRunning } from "@trunker/scanner-web/sign-in.ts";

import { native } from "../modules/trunker-audio";
import { browserAuth, redirectUriOf, signInAnswer } from "./browser-auth.ts";
import { readBuild } from "./build.ts";
import { clerkAuth } from "./clerk-auth.ts";
import { clerkItems, forgetOldClerkCache } from "./clerk-cache.ts";
import { clerkSession } from "./clerk.tsx";
import { createScanner } from "./scanner.ts";
import { PLACES, SecretStore } from "./secrets.ts";
import { secureItems } from "./secure-items.ts";
import { upgradeSecureItems } from "./secure-upgrade.ts";
import { pageToTell } from "./server.ts";
import { SiteStore } from "./site.ts";
import type { RunningSite } from "./site.ts";
import { PhoneStorage } from "./storage.ts";

export const build = readBuild();

const storage = new PhoneStorage(Storage);
const secrets = new SecretStore(secureItems);

const own = build.kind === "app" ? { server: build.server, issuer: build.issuer } : { server: "", issuer: "" };
const { issuer } = own;
const session = issuer === "" ? null : clerkSession(issuer);

/** Settles once the secure storage is as this version keeps it: nothing may use it before. If that fails: again at the next start. */
const upgraded = upgradeSecureItems(storage, secureItems, issuer === "" ? PLACES : [...PLACES, ...clerkItems(issuer)], async () => {
  if (issuer !== "") await forgetOldClerkCache(secureItems, issuer);
}).catch(() => {});

const { scheme } = Constants.expoConfig ?? {};
const redirectUri = redirectUriOf(typeof scheme === "string" ? scheme : "");

async function run(server: URL, config: AuthConfig): Promise<RunningSite> {
  await upgraded;
  // Before the scanner is made: whatever fails must not leave one behind.
  const launch = signInAnswer(await Linking.getInitialURL().catch(() => null), redirectUri);
  const clerk = session !== null ? clerkAuth(config, issuer, session) : null;
  const browser = new AuthClient({
    server: server.origin,
    config,
    platform: browserAuth({
      secrets,
      redirectUri,
      openBrowser: (url, back) => WebBrowser.openAuthSessionAsync(url, back),
      answered: (url) => answered(url),
      sha256: (bytes) => Crypto.digest(Crypto.CryptoDigestAlgorithm.SHA256, bytes),
    }),
  });
  // A sign-in made in the browser, before this server offered the SDK's. If the storage fails: again at the next start.
  if (clerk !== null) void browser.signOut().catch(() => {});
  const auth = clerk ?? browser;
  const store = createScanner(wireUrl(server), storage, auth);
  const signIn = new SignIn(auth, {
    save: () => store.session.saveNow(),
    confirm: () => false, // the phone's question cannot be waited for here: SiteStore asks
    signedOut: () => store.signedOut(),
  });

  let last: { url: string | null; done: Promise<void> } = { url: null, done: Promise.resolve() };
  /** Finish with the provider's answer at the app's own address, once: the browser may give it too. */
  const answered = (url: string | null): Promise<void> => {
    const answer = signInAnswer(url, redirectUri);
    if (answer !== null && answer !== last.url) last = { url: answer, done: complete(answer) };
    return last.done;
  };
  const complete = async (answer: string) => {
    // Any app can open the address: perhaps nothing was asked, or it was answered before.
    if (await secrets.pending()) await completeWhileRunning(store, signIn, answer, () => {});
  };
  if (clerk === null) {
    Linking.addEventListener("url", ({ url }) => void answered(url));
    // Android may have ended the app behind the browser; the answer then starts it.
    if (launch !== null && (await secrets.pending())) {
      await signIn.complete(launch);
    }
  }
  store.start();
  return {
    server,
    store,
    signIn,
    auth,
    native: clerk !== null,
    page: clerk === null ? pageToTell(server, config, own) : null,
    start: async (provider) => {
      if (session !== null) session.provider = provider;
      const done = await signIn.start("#/");
      // In the browser, the answer completes it.
      if (done && clerk !== null) await completeWhileRunning(store, signIn, "", () => {});
    },
  };
}

function ask(question: string, yes: string): Promise<boolean> {
  return new Promise((resolve) => {
    Alert.alert(yes, question, [
      { text: "Stay", style: "cancel", onPress: () => resolve(false) },
      { text: yes, style: "destructive", onPress: () => resolve(true) },
    ], { cancelable: true, onDismiss: () => resolve(false) });
  });
}

export const siteStore = new SiteStore({
  storage,
  own,
  readConfig: (server) => fetchAuthConfig(new URL(AUTH_CONFIG_PATH, server).href),
  run,
  ask,
  tell: (title, message) => Alert.alert(title, message),
  forget: async () => {
    native.stopPlayback("server changed");
    await upgraded; // or it would write back what is deleted here
    await session?.signOut(); // the running site may not have used it
    await secrets.clear();
  },
  reload: () => reloadAppAsync("server changed"),
  wait: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
});

let begun = false;

/** Start the app's work: once per run, however often its screens are made. */
export function begin(): void {
  if (begun) return;
  begun = true;
  if (build.kind === "app") return void siteStore.begin();
  const store = createScanner(build.url, storage);
  store.start();
  siteStore.show({ at: "running", site: { server: null, store, signIn: null, auth: null, native: false, page: null, start: async () => {} } });
}
