// The browser's side of signing in (#204): the callback taken out of the
// address bar, sessionStorage, and what the panel and Sign out do.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { MemoryStorage } from "@trunker/client-core";

import { PeakHold } from "../src/audio/pull.ts";
import { browserAuth, takeCallback } from "../src/platform/browser-auth.ts";
import type { BrowserWindow } from "../src/platform/browser-auth.ts";
import { pageRole } from "../src/role.ts";
import { ScannerStore } from "../src/scanner/store.ts";
import { SignIn, readAuthConfig } from "../src/sign-in.ts";

function fakeWindow(href: string) {
  const { origin, pathname } = new URL(href);
  const visited: string[] = [];
  const replaced: string[] = [];
  const kept = new Map<string, string>();
  const window: BrowserWindow = {
    location: { href, origin, pathname, assign: (url) => visited.push(url) },
    history: { replaceState: (_data, _unused, url) => replaced.push(url) },
    sessionStorage: {
      getItem: (key) => kept.get(key) ?? null,
      setItem: (key, value) => void kept.set(key, value),
      removeItem: (key) => void kept.delete(key),
    },
  };
  return { window, visited, replaced };
}

describe("browserAuth", () => {
  it("comes back to the app's address without the route, and keeps strings in sessionStorage", async () => {
    const { window, visited } = fakeWindow("https://scanner.example/app/?x=1#/library");
    const { redirectUri, open, storage } = browserAuth(window);
    assert.equal(redirectUri, "https://scanner.example/app/");
    await open("https://id.example/authorize");
    assert.deepEqual(visited, ["https://id.example/authorize"]);
    await storage.set("k", "v");
    assert.equal(await storage.get("k"), "v");
    await storage.remove("k");
    assert.equal(await storage.get("k"), null);
  });

  it("reads nothing from blocked storage, and fails to write to it", async () => {
    const { window } = fakeWindow("https://scanner.example/app/");
    const { storage } = browserAuth({
      location: window.location,
      history: window.history,
      get sessionStorage(): never {
        throw new Error("storage is blocked");
      },
    });
    assert.equal(await storage.get("k"), null);
    await assert.rejects(storage.set("k", "v"), /blocked/);
  });
});

describe("takeCallback", () => {
  it("takes the code out of the address bar, and leaves any other address alone", () => {
    const back = fakeWindow("https://scanner.example/app/?code=c&state=s");
    assert.equal(takeCallback(back.window), "https://scanner.example/app/?code=c&state=s");
    assert.deepEqual(back.replaced, ["/app/"]);
    const visit = fakeWindow("https://scanner.example/app/#/library");
    assert.equal(takeCallback(visit.window), null);
    assert.deepEqual(visit.replaced, []);
  });
});

describe("readAuthConfig", () => {
  it("asks until the server answers, waiting longer each time", async () => {
    const config = { issuer: "https://id.example", client_id: "scanner", resource: "https://scanner.example" };
    for (const answer of [config, null]) {
      const waits: number[] = [];
      let failures = 0;
      const read = async () => {
        if (waits.length < 3) throw new Error("status 503");
        return answer;
      };
      const found = await readAuthConfig(read, () => void (failures += 1), async (ms) => void waits.push(ms));
      assert.deepEqual(found, answer);
      assert.equal(failures, 3);
      for (const [index, longest] of [500, 1000, 2000].entries()) {
        const wait = waits[index] ?? 0;
        assert.ok(wait >= longest / 2 && wait <= longest, `wait ${index + 1}: ${wait} ms`);
      }
    }
  });
});

describe("SignIn", () => {
  const auth = { signIn: async (_route: string) => {}, completeSignIn: async (_url: string) => "#/library", signOut: async () => {} };

  it("returns to the route the user left, the scanner when there was none", async () => {
    assert.equal(await new SignIn(auth, () => {}).complete("url"), "#/library");
    assert.equal(await new SignIn({ ...auth, completeSignIn: async () => "" }, () => {}).complete("url"), "#/");
  });

  it("says why signing in failed, else why the user is signed out", async () => {
    const failing = { ...auth, signIn: () => Promise.reject(new Error("no answer")), completeSignIn: () => Promise.reject(new Error("cancelled")) };
    const signIn = new SignIn(failing, () => {});
    assert.equal(signIn.message(null), "This scanner needs you to sign in.");
    assert.equal(signIn.message("account suspended"), "Signed out: account suspended.");
    assert.equal(await signIn.complete("url"), null);
    assert.equal(signIn.message(null), "Could not sign in: cancelled.");
    assert.equal(await signIn.start("#/"), false);
    assert.equal(signIn.message("account suspended"), "Could not sign in: no answer.");
  });

  it("signing out forgets the tokens, then the scanner ends signed out", async () => {
    let signedIn = true;
    const output = { running: false, peaks: new PeakHold(), start: async () => {}, setGain: () => {} };
    const sockets: string[] = [];
    const store = new ScannerStore({
      url: "wss://scanner.example/wire",
      storage: new MemoryStorage(),
      output: () => output,
      tokens: { token: async () => (signedIn ? { token: "t", expiresInMs: null } : null) },
      session: {
        timers: { set: () => null, clear: () => {} },
        createSocket: (url) => {
          sockets.push(url);
          return { binaryType: "", readyState: 0, send: () => {}, close: () => {}, onopen: null, onmessage: null, onclose: null, onerror: null };
        },
      },
    });
    const settle = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));
    store.start();
    await settle();
    assert.equal(sockets.length, 1);
    const signOut = async () => {
      signedIn = false;
    };
    await new SignIn({ ...auth, signOut }, () => store.signedOut()).signOut();
    await settle();
    assert.deepEqual(store.status, { state: "signed_out", reason: null });
    assert.equal(sockets.length, 1);
    store.stop();
  });
});

describe("pageRole", () => {
  it("is admin on the LAN, and what the gateway said behind one: a listener until it has", () => {
    assert.equal(pageRole(false, null), "admin");
    assert.equal(pageRole(true, null), "listener");
    assert.equal(pageRole(true, "operator"), "operator");
  });
});
