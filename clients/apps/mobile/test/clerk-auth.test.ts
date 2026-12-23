// Signing in with Clerk's native SDK, as the web app sees it.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { clerkAuth, publishableKey } from "../src/clerk-auth.ts";

const CONFIG = { issuer: "https://clerk.scanner.example", client_id: "app", resource: "https://scanner.example", token_template: "trunker" };

function jwt(claims: object): string {
  return `h.${Buffer.from(JSON.stringify(claims)).toString("base64url")}.s`;
}

function fake(token: string | null) {
  const calls: unknown[] = [];
  return {
    calls,
    clerkSignIn: async (options: object) => void calls.push(["in", options]),
    clerkToken: async (options: object) => (calls.push(["token", options]), { token }),
    clerkSignOut: async (options: object) => void calls.push(["out", options]),
  };
}

describe("clerkAuth", () => {
  it("is for servers that take the SDK's tokens only", () => {
    const { token_template: _, ...without } = CONFIG;
    assert.equal(clerkAuth(without, CONFIG.issuer, fake(null), () => {}), null);
  });

  it("never lets a server choose the Clerk instance: it would be sent the user's Google sign-in", () => {
    for (const issuer of ["https://clerk.evil.example", `${CONFIG.issuer}/`, "http://clerk.scanner.example"]) {
      assert.equal(clerkAuth({ ...CONFIG, issuer }, CONFIG.issuer, fake(null), () => {}), null, issuer);
    }
    assert.equal(clerkAuth(CONFIG, "", fake(null), () => {}), null, "a build for no instance");
  });

  it("encodes the issuer's host in the key, as Clerk does", () => {
    assert.equal(publishableKey(CONFIG.issuer), `pk_live_${btoa("clerk.scanner.example$")}`);
    assert.equal(publishableKey("https://a-1.clerk.accounts.dev"), `pk_test_${btoa("a-1.clerk.accounts.dev$")}`);
  });

  it("signs in, then gives the route back", async () => {
    let signedIn = 0;
    const auth = clerkAuth(CONFIG, CONFIG.issuer, fake(null), () => (signedIn += 1));
    await auth?.signIn("#/library");
    assert.equal(signedIn, 1);
    assert.equal(await auth?.completeSignIn(""), "#/library");
  });

  it("says nothing of a sign-in that failed, but fails", async () => {
    let signedIn = 0;
    const native = { ...fake(null), clerkSignIn: () => Promise.reject(new Error("it was cancelled")) };
    await assert.rejects(async () => clerkAuth(CONFIG, CONFIG.issuer, native, () => (signedIn += 1))?.signIn("#/"), /cancelled/);
    assert.equal(signedIn, 0);
  });

  it("hands out a token with its time and user, and passes on the one to replace", async () => {
    const token = jwt({ aud: CONFIG.resource, exp: 100, sub: "user-1" });
    const native = fake(token);
    const auth = clerkAuth(CONFIG, CONFIG.issuer, native, () => {}, () => 40_000);
    assert.deepEqual(await auth?.token("old"), { token, expiresInMs: 60_000, subject: "user-1" });
    assert.deepEqual(native.calls, [["token", { publishableKey: publishableKey(CONFIG.issuer), template: "trunker", replace: "old" }]]);
    assert.equal(await clerkAuth(CONFIG, CONFIG.issuer, fake(null), () => {})?.token(), null);
  });

  it("never hands a server a token for another one", async () => {
    for (const claims of [{ aud: "https://other.example", sub: "u" }, { sub: "u" }, { aud: ["https://other.example"] }]) {
      await assert.rejects(async () => clerkAuth(CONFIG, CONFIG.issuer, fake(jwt(claims)), () => {})?.token(), /another server/);
    }
    await assert.rejects(async () => clerkAuth(CONFIG, CONFIG.issuer, fake("opaque"), () => {})?.token(), /another server/);
  });
});
