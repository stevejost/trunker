// Signing in through the system browser: which links are an answer, what
// the secure storage holds, and a whole sign-in through @trunker/auth.

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { describe, it } from "node:test";

import { AuthClient } from "@trunker/auth";

import { browserAuth, redirectUriOf, signInAnswer } from "../src/browser-auth.ts";
import type { BrowserResult } from "../src/browser-auth.ts";
import { SecretStore } from "../src/secrets.ts";

const REDIRECT = redirectUriOf("com.example.trunker.dev");
const SERVER = "https://scanner.example";
const CONFIG = { issuer: "https://id.example", client_id: "app", resource: SERVER };

/** The secure storage, as strict about names as expo-secure-store. */
function secure() {
  const kept = new Map<string, string>();
  const check = (name: string) => assert.match(name, /^[\w.-]+$/);
  return {
    kept,
    getItemAsync: async (name: string) => (check(name), kept.get(name) ?? null),
    setItemAsync: async (name: string, value: string) => (check(name), void kept.set(name, value)),
    deleteItemAsync: async (name: string) => (check(name), void kept.delete(name)),
  };
}

const provider = async (url: string, init?: RequestInit): Promise<Response> => {
  if (!url.endsWith("/token")) return Response.json({ issuer: CONFIG.issuer, authorization_endpoint: `${CONFIG.issuer}/authorize`, token_endpoint: `${CONFIG.issuer}/token` });
  const form = init?.body as URLSearchParams;
  assert.equal(form.get("redirect_uri"), REDIRECT);
  return Response.json({ access_token: "access", token_type: "bearer", refresh_token: "refresh", expires_in: 60 });
};

function client(items: ReturnType<typeof secure>, openBrowser: (url: string) => Promise<BrowserResult>, answered: (url: string) => Promise<void> = async () => {}, server = SERVER) {
  const secrets = new SecretStore(items);
  const sha256 = async (bytes: Uint8Array) => new Uint8Array(createHash("sha256").update(bytes).digest()).buffer;
  return new AuthClient({ server, config: CONFIG, platform: browserAuth({ secrets, redirectUri: REDIRECT, openBrowser, answered, sha256 }), fetch: provider });
}

const answerTo = (url: string) => `${REDIRECT}?code=c&state=${new URL(url).searchParams.get("state")}`;

describe("signInAnswer", () => {
  it("takes the provider's answer at the exact address only", () => {
    for (const answer of [`${REDIRECT}?code=c&state=s`, `${REDIRECT}?error=access_denied&state=s`]) assert.equal(signInAnswer(answer, REDIRECT), answer);
    for (const other of [null, "", REDIRECT, `${REDIRECT}?code=c`, `${REDIRECT}/x?code=c&state=s`, "com.example.trunker.dev://sso-callback?code=c&state=s", "https://a.example/signed-in?code=c&state=s"]) {
      assert.equal(signInAnswer(other, REDIRECT), null, String(other));
    }
  });
});

describe("signing in through the browser", () => {
  it("is remembered over a restart, with the answer from the browser itself", async () => {
    const items = secure();
    const auth: AuthClient = client(items, async (url) => {
      assert.equal(new URL(url).searchParams.get("code_challenge")?.length, 43);
      return { type: "success", url: answerTo(url) };
    }, async (url) => void (await auth.completeSignIn(url)));
    await auth.signIn("#/");
    assert.equal((await auth.token())?.token, "access");
    const restarted = client(items, async () => ({ type: "dismiss" }));
    assert.equal((await restarted.token())?.token, "access");
    await restarted.signOut();
    assert.equal(items.kept.size, 0);
  });

  it("is finished by the next run, when Android ended the app behind the browser", async () => {
    const items = secure();
    let opened = "";
    await client(items, async (url) => ((opened = url), { type: "dismiss" })).signIn("#/");
    assert.equal(await new SecretStore(items).pending(), true);
    const restarted = client(items, async () => ({ type: "dismiss" }));
    await assert.rejects(restarted.completeSignIn(`${REDIRECT}?code=c&state=forged`), /not to a sign-in begun here/);
    await restarted.completeSignIn(answerTo(opened));
    assert.equal((await restarted.token())?.token, "access");
    assert.equal(await new SecretStore(items).pending(), false);
  });

  it("never gives a server another one's tokens", async () => {
    const items = secure();
    const auth: AuthClient = client(items, async (url) => ({ type: "success", url: answerTo(url) }), async (url) => void (await auth.completeSignIn(url)));
    await auth.signIn("#/");
    const other = client(items, async () => ({ type: "dismiss" }), undefined, "https://other.example");
    assert.equal(await other.token(), null);
    await other.signOut();
    assert.equal((await client(items, async () => ({ type: "dismiss" })).token())?.token, "access", "nor may it remove them");
  });
});

describe("SecretStore", () => {
  it("is signed out while the secure storage fails, and says so when it must forget", async () => {
    const fail = () => Promise.reject(new Error("keystore"));
    const store = new SecretStore({ getItemAsync: fail, setItemAsync: fail, deleteItemAsync: fail });
    assert.equal(await store.get("trunker.auth.v1.tokens.[]"), null);
    assert.equal(await store.pending(), false);
    await assert.rejects(store.set("trunker.auth.v1.tokens.[]", "x"), /keystore/);
    await assert.rejects(store.clear(), /keystore/);
  });

  it("forgets every server's secrets at once", async () => {
    const items = secure();
    const store = new SecretStore(items);
    await store.set('trunker.auth.v1.tokens.["a"]', "1");
    await store.set('trunker.auth.v1.pending.["b"]', "2");
    await store.clear();
    assert.equal(items.kept.size, 0);
    await assert.rejects(store.set("elsewhere", "3"), /no place/);
  });
});
