// The adapter from Clerk's session to the shared sign-in, and what the app accepts of a server.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { readBuild } from "../src/build.ts";
import { checkConfig, clerkAuth, publishableKey } from "../src/clerk-auth.ts";

const CONFIG = { issuer: "https://clerk.scanner.example", client_id: "app", resource: "https://scanner.example", token_template: "trunker" };

function jwt(claims: object): string {
  return `h.${Buffer.from(JSON.stringify(claims)).toString("base64url")}.s`;
}

function fake(token: string | null) {
  const calls: unknown[] = [];
  return {
    calls,
    signIn: async () => void calls.push("in"),
    token: async (template: string, replace: string | null) => (calls.push(["token", template, replace]), token),
    signOut: async () => void calls.push("out"),
  };
}

describe("clerkAuth", () => {
  it("is for servers that take the SDK's tokens only", () => {
    const { token_template: _, ...without } = CONFIG;
    assert.equal(clerkAuth(without, CONFIG.issuer, fake(null)), null);
  });

  it("never lets a server choose the Clerk instance", () => {
    for (const issuer of ["https://clerk.evil.example", `${CONFIG.issuer}/`, "http://clerk.scanner.example"]) {
      assert.equal(clerkAuth({ ...CONFIG, issuer }, CONFIG.issuer, fake(null)), null, issuer);
    }
    assert.equal(clerkAuth(CONFIG, "", fake(null)), null, "a build for no instance");
  });

  it("encodes the issuer's host in the key, as Clerk does", () => {
    assert.equal(publishableKey(CONFIG.issuer), `pk_live_${btoa("clerk.scanner.example$")}`);
    assert.equal(publishableKey("https://a-1.clerk.accounts.dev"), `pk_test_${btoa("a-1.clerk.accounts.dev$")}`);
  });

  it("hands out a token with its time and user, and passes on the one to replace", async () => {
    const token = jwt({ aud: CONFIG.resource, exp: 100, sub: "user-1" });
    const session = fake(token);
    const auth = clerkAuth(CONFIG, CONFIG.issuer, session, () => 40_000);
    assert.deepEqual(await auth?.token("old"), { token, expiresInMs: 60_000, subject: "user-1" });
    assert.deepEqual(session.calls, [["token", "trunker", "old"]]);
    assert.equal(await clerkAuth(CONFIG, CONFIG.issuer, fake(null))?.token(), null);
  });

  it("never hands a server a token for another one", async () => {
    for (const token of [jwt({ aud: "https://other.example", sub: "u" }), jwt({ sub: "u" }), jwt({ aud: ["https://other.example"] }), "opaque"]) {
      await assert.rejects(async () => clerkAuth(CONFIG, CONFIG.issuer, fake(token))?.token(), /another server/);
    }
  });

  it("passes on why a sign-in failed", async () => {
    const session = { ...fake(null), signIn: () => Promise.reject(new Error("it was cancelled")) };
    await assert.rejects(async () => clerkAuth(CONFIG, CONFIG.issuer, session)?.signIn("#/"), /cancelled/);
  });
});

describe("checkConfig", () => {
  const server = new URL("https://scanner.example");

  it("takes the server's own configuration only", () => {
    checkConfig(server, CONFIG);
    for (const resource of ["https://other.example", "http://scanner.example", "nonsense"]) {
      assert.throws(() => checkConfig(server, { ...CONFIG, resource }), /another server/, resource);
    }
    assert.throws(() => checkConfig(server, null), /no sign-in/);
  });
});

describe("readBuild", () => {
  const values = { wireUrl: "", server: "https://scanner.example", issuer: CONFIG.issuer };

  it("is for a server with its Clerk instance, or for the audio test", () => {
    assert.deepEqual(readBuild(values), { kind: "server", server: new URL(values.server), issuer: CONFIG.issuer });
    assert.deepEqual(readBuild({ wireUrl: "ws://lan.example/wire", server: "", issuer: "" }), { kind: "wire", url: "ws://lan.example/wire" });
  });

  it("refuses what would go wrong on the phone", () => {
    for (const change of [{ server: "" }, { issuer: "" }, { server: "http://scanner.example" }, { issuer: `${CONFIG.issuer}/` }, { wireUrl: "ws://lan.example/wire" }]) {
      assert.throws(() => readBuild({ ...values, ...change }), /EXPO_PUBLIC/, JSON.stringify(change));
    }
  });
});
