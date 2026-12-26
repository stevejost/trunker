// Signing in against an in-memory provider: what is sent, what is refused,
// and how tokens are kept, refreshed, rotated and forgotten.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { EXPIRY_MARGIN_MS, INSECURE_CONTEXT, fetchAuthConfig, isSignInCallback, subjectOf } from "../src/index.ts";
import { codeChallenge, randomString } from "../src/pkce.ts";

import { CONFIG, LIFETIME_S, REDIRECT_URI, callback, rig } from "./fakes.ts";

/** A JWT as this package sees it: only its claims are read. */
const jwt = (payload: string) => `e30.${Buffer.from(payload).toString("base64url")}.c2ln`;

const settle = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

describe("PKCE", () => {
  it("makes RFC 7636 appendix B's challenge from its verifier", async () => {
    assert.equal(await codeChallenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    assert.equal(await codeChallenge("any", async () => new Uint8Array([1, 2, 3]).buffer), "AQID", "the platform's own digest");
  });

  it("makes verifiers of the allowed length and characters, never twice the same", () => {
    assert.match(randomString(), /^[A-Za-z0-9_-]{43}$/);
    assert.notEqual(randomString(), randomString());
  });

  it("refuses to sign in without a secure context, and opens nothing", async (t) => {
    const { client, opened, provider } = rig();
    t.mock.getter(globalThis, "crypto", () => ({ getRandomValues: (bytes: Uint8Array) => bytes }));
    await assert.rejects(client().signIn("#/"), new Error(INSECURE_CONTEXT));
    assert.deepEqual([opened, provider.fetched], [[], []]);
  });
});

describe("fetchAuthConfig", () => {
  const answer = (response: () => Response) => fetchAuthConfig("https://scanner.example/auth/config", async () => response());

  it("reads the contract's configuration", async () => {
    assert.deepEqual(await answer(() => Response.json({ ...CONFIG, later: 1 })), CONFIG);
  });

  it("takes anything else as no signing in", async () => {
    assert.equal(await answer(() => new Response("not found", { status: 404 })), null);
    assert.equal(await answer(() => new Response("<!doctype html>", { headers: { "content-type": "text/html" } })), null);
    assert.equal(await answer(() => Response.json(null)), null);
    assert.equal(await answer(() => Response.json({ issuer: CONFIG.issuer, client_id: "" })), null);
  });

  it("does not take a failure for no signing in", async () => {
    for (const status of [500, 502, 503]) {
      await assert.rejects(answer(() => Response.json(CONFIG, { status })), new RegExp(`status ${status}`));
    }
    await assert.rejects(fetchAuthConfig("https://scanner.example/auth/config", () => Promise.reject(new TypeError("offline"))), /offline/);
    const cutOff = new ReadableStream({ start: (controller) => controller.error(new TypeError("cut off")) });
    await assert.rejects(answer(() => new Response(cutOff)), /cut off/);
  });
});

describe("signing in", () => {
  it("asks for a code with PKCE, state and resource, then trades it, and returns the route left", async () => {
    const { provider, client, page } = rig();
    await client().signIn("#/library");
    const asked = new URL(page());
    assert.equal(asked.origin + asked.pathname, `${CONFIG.issuer}/authorize`);
    const { state, code_challenge, ...rest } = Object.fromEntries(asked.searchParams);
    assert.match(state ?? "", /^.{43}$/);
    assert.match(code_challenge ?? "", /^.{43}$/);
    assert.deepEqual(rest, {
      response_type: "code", client_id: CONFIG.client_id, redirect_uri: REDIRECT_URI,
      scope: "openid offline_access", code_challenge_method: "S256", resource: CONFIG.resource,
    });

    const back = client();
    assert.equal(await back.completeSignIn(provider.approve(page(), { iss: CONFIG.issuer })), "#/library");
    const form = provider.posted[0]?.form;
    assert.equal(form?.["grant_type"], "authorization_code");
    assert.equal(form?.["resource"], CONFIG.resource);
    assert.equal(form?.["client_id"], CONFIG.client_id);
    const token = await back.token();
    assert.match(token?.token ?? "", /^access-/);
    assert.equal(token?.expiresInMs, LIFETIME_S * 1000);
    assert.deepEqual(await client().token(), token, "a reload keeps it");
    assert.equal(await client({ ...CONFIG, resource: "https://other.example" }).token(), null, "another gateway does not get it");
    assert.equal(await client(CONFIG, "https://evil.example").token(), null, "nor does a server that claims this one's configuration");
  });

  it("does not ask for offline_access of a provider that does not list it", async () => {
    const { provider, client, page } = rig();
    provider.metadata["scopes_supported"] = ["openid", "profile"];
    await client().signIn("#/");
    assert.equal(new URL(page()).searchParams.get("scope"), "openid");
  });

  it("knows a callback from any other address", () => {
    assert.equal(isSignInCallback(callback(REDIRECT_URI, { code: "c", state: "s" })), true);
    assert.equal(isSignInCallback(callback(REDIRECT_URI, { error: "e", state: "s" })), true);
    assert.equal(isSignInCallback(`${REDIRECT_URI}?code=c`), false);
    assert.equal(isSignInCallback(`${REDIRECT_URI}#/library`), false);
  });

  it("refuses an answer with another state, or to no sign-in, or given twice, and still takes the right one", async () => {
    const { provider, client, page } = rig();
    await assert.rejects(client().completeSignIn(callback(REDIRECT_URI, { code: "c", state: "s" })), /not to a sign-in begun here/);
    await client().signIn("#/");
    const good = provider.approve(page());
    await assert.rejects(client().completeSignIn(callback(REDIRECT_URI, { code: "c", state: "forged" })), /not to a sign-in begun here/);
    assert.deepEqual(provider.posted, []);
    assert.equal(await client().token(), null);
    assert.equal(await client().completeSignIn(good), "#/", "the forged answer did not end the sign-in");
    await assert.rejects(client().completeSignIn(good), /not to a sign-in begun here/);
    assert.equal(provider.posted.length, 1);
  });

  it("refuses an answer from another issuer, or from none when the provider always says", async () => {
    const { provider, client, page } = rig();
    await client().signIn("#/");
    await assert.rejects(client().completeSignIn(provider.approve(page(), { iss: "https://evil.example" })), /another sign-in provider/);
    provider.metadata["authorization_response_iss_parameter_supported"] = true;
    await client().signIn("#/");
    await assert.rejects(client().completeSignIn(provider.approve(page())), /another sign-in provider/);
    assert.deepEqual(provider.posted, []);
  });

  it("refuses a discovery document of another issuer, or with a plain http endpoint", async () => {
    const { provider, client, opened } = rig();
    provider.metadata["issuer"] = `${CONFIG.issuer}/`;
    await assert.rejects(client().signIn("#/"), /names another issuer/);
    provider.metadata["issuer"] = CONFIG.issuer;
    provider.metadata["token_endpoint"] = "http://id.example/token";
    await assert.rejects(client().signIn("#/"), /token endpoint is not an https address/);
    assert.deepEqual(opened, []);
  });

  it("reports the provider's refusals, on the way back and for the code", async () => {
    const { provider, client, page } = rig();
    const refusal = (error: string) => callback(REDIRECT_URI, { error, state: new URL(page()).searchParams.get("state") ?? "" });
    await client().signIn("#/");
    await assert.rejects(client().completeSignIn(refusal("access_denied")), /cancelled or not allowed/);
    await client().signIn("#/");
    await assert.rejects(client().completeSignIn(refusal("invalid_scope")), /refused \(invalid_scope\)/);
    await client().signIn("#/");
    provider.answer = { status: 400, body: { error: "invalid_target" } };
    await assert.rejects(client().completeSignIn(provider.approve(page())), /refused \(invalid_target\)/);
    await client().signIn("#/");
    provider.answer = { status: 200, body: { access_token: "a", token_type: "DPoP" } };
    await assert.rejects(client().completeSignIn(provider.approve(page())), /no bearer token/);
    assert.equal(await client().token(), null);
  });
});

describe("tokens", () => {
  const refreshes = (provider: ReturnType<typeof rig>["provider"]) => provider.posted.filter(({ form }) => form["grant_type"] === "refresh_token");

  it("refreshes near expiry, with the resource, and uses each rotated refresh token once", async () => {
    const { provider, clock, client, signedIn } = rig();
    const auth = await signedIn();
    const first = await auth.token();
    clock.now += LIFETIME_S * 1000 - EXPIRY_MARGIN_MS - 1;
    assert.equal((await auth.token())?.token, first?.token);
    clock.now += 1;
    const second = await auth.token();
    assert.notEqual(second?.token, first?.token);
    assert.equal(second?.expiresInMs, LIFETIME_S * 1000);
    assert.equal(refreshes(provider)[0]?.form["resource"], CONFIG.resource);
    clock.now += LIFETIME_S * 1000;
    const third = await client().token();
    assert.notEqual(third, null, "the rotated token was kept across a reload");
    assert.notEqual(refreshes(provider)[0]?.form["refresh_token"], refreshes(provider)[1]?.form["refresh_token"]);
  });

  it("keeps a refresh token the provider does not rotate", async () => {
    const { provider, clock, signedIn } = rig();
    provider.rotates = false;
    const auth = await signedIn();
    for (let turn = 0; turn < 2; turn += 1) {
      clock.now += LIFETIME_S * 1000;
      assert.notEqual(await auth.token(), null);
    }
    assert.equal(refreshes(provider)[0]?.form["refresh_token"], refreshes(provider)[1]?.form["refresh_token"]);
  });

  it("replaces the token it is told to, sharing one request among all who ask at once", async () => {
    const { provider, signedIn } = rig();
    const auth = await signedIn();
    const old = await auth.token();
    const [a, b] = await Promise.all([auth.token(old?.token), auth.token(old?.token)]);
    assert.notEqual(a?.token, old?.token);
    assert.deepEqual(a, b);
    assert.deepEqual(await auth.token(old?.token), a, "already replaced");
    assert.equal(refreshes(provider).length, 1);
  });

  it("needs a new sign-in when the refresh token is refused, or there is none", async () => {
    const refused = rig();
    const auth = await refused.signedIn();
    refused.clock.now += LIFETIME_S * 1000;
    refused.provider.answer = { status: 400, body: { error: "invalid_grant" } };
    assert.equal(await auth.token(), null);
    assert.equal(refused.storage.values.size, 0);

    const online = rig();
    online.provider.offline = false;
    const short = await online.signedIn();
    assert.notEqual(await short.token(), null);
    online.clock.now += LIFETIME_S * 1000;
    assert.equal(await short.token(), null);
    assert.equal(refreshes(online.provider).length, 0);
  });

  it("keeps the sign-in when the provider only fails for now", async () => {
    const { provider, clock, signedIn } = rig();
    const auth = await signedIn();
    clock.now += LIFETIME_S * 1000;
    provider.answer = { status: 503, body: "busy" };
    await assert.rejects(auth.token(), /status 503/);
    provider.answer = null;
    assert.notEqual(await auth.token(), null);
  });

  it("signs out: forgets the tokens, revokes the refresh token, and a refresh under way does not undo it", async () => {
    const { provider, storage, signedIn, client } = rig();
    const auth = await signedIn();
    const old = await auth.token();
    const underWay = auth.token(old?.token);
    await auth.signOut();
    assert.equal(await underWay, null);
    await settle();
    assert.equal(storage.values.size, 0);
    assert.equal(await auth.token(), null);
    assert.equal(await client().token(), null);
    const [revoked, unused, ...more] = provider.posted.filter(({ path }) => path === "/revoke").map(({ form }) => form);
    assert.equal(revoked?.["token"], refreshes(provider)[0]?.form["refresh_token"]);
    assert.equal(revoked?.["client_id"], CONFIG.client_id);
    assert.match(unused?.["token"] ?? "", /^refresh-/);
    assert.notEqual(unused?.["token"], revoked?.["token"], "the one the refresh brought is revoked too");
    assert.deepEqual(more, []);
  });

  it("tells when the revocations are over, the provider not asked for anything before", async () => {
    const { provider, signedIn, client } = rig();
    await signedIn();
    const revocations = () => provider.posted.filter(({ path }) => path === "/revoke").length;
    const reloaded = client();
    await reloaded.revoked(); // nothing to wait for
    await reloaded.signOut();
    assert.equal(revocations(), 0, "signing out does not wait");
    await reloaded.revoked();
    assert.equal(revocations(), 1);

    const again = await signedIn();
    const underWay = again.token((await again.token())?.token);
    await again.signOut();
    await again.revoked();
    assert.equal(revocations(), 3, "and the token a refresh under way brought");
    assert.equal(await underWay, null);

    await signedIn();
    provider.metadata = {};
    const cut = client();
    await cut.signOut();
    await cut.revoked(); // the provider cannot be asked: no error
    assert.equal(revocations(), 3);
  });

  it("never puts a token in an address", async () => {
    const { provider, opened, clock, signedIn } = rig();
    const auth = await signedIn();
    clock.now += LIFETIME_S * 1000;
    await auth.token();
    await auth.signOut();
    await settle();
    assert.doesNotMatch([...provider.fetched, ...opened].join(" "), /access-|refresh-/);
  });
});

describe("whom a token is for", () => {
  const token = (aud?: unknown) => jwt(JSON.stringify({ sub: "user-1", aud }));
  const OTHER = "https://other.example";

  it("hands out a JWT for this server, among others too, and a token that does not say", async () => {
    for (const good of [token(CONFIG.resource), token([OTHER, CONFIG.resource]), token(), "opaque"]) {
      const { provider, signedIn } = rig();
      provider.accessTokens.push(good);
      assert.equal((await (await signedIn()).token())?.token, good);
    }
  });

  it("never keeps or hands out a JWT for another server only", async () => {
    for (const bad of [token(OTHER), token([OTHER]), token([]), token(null), token(`${CONFIG.resource}/`)]) {
      const { provider, storage, client, page } = rig();
      provider.accessTokens.push(bad);
      await client().signIn("#/");
      const back = client();
      await assert.rejects(back.completeSignIn(provider.approve(page())), /for another server/);
      assert.equal(await back.token(), null);
      assert.equal(storage.values.size, 0);
    }
  });

  it("refuses one that a refresh brings", async () => {
    const { provider, clock, signedIn } = rig();
    const auth = await signedIn();
    provider.accessTokens.push(token(OTHER));
    clock.now += LIFETIME_S * 1000;
    await assert.rejects(auth.token(), /for another server/);
  });

  it("does not hand out one kept by an earlier version", async () => {
    const { storage, client, signedIn } = rig();
    await signedIn();
    const [[key, kept] = ["", ""]] = [...storage.values];
    storage.values.set(key, JSON.stringify({ ...JSON.parse(kept), accessToken: token(OTHER) }));
    assert.equal(await client().token(), null);
  });
});

describe("subjectOf", () => {
  it("reads the user of a JWT, whatever its alphabet", () => {
    assert.equal(subjectOf(jwt('{"sub":"user-1"}')), "user-1");
    assert.equal(subjectOf(jwt('{"sub":"\u00fc\u00ff\u00fe?>~"}')), "\u00fc\u00ff\u00fe?>~");
  });

  it("gives null for anything else", () => {
    for (const token of ["", "opaque", "a.b", "a.!!.c", jwt("null"), jwt("nonsense"), jwt('{"sub":7}'), jwt("{}")]) assert.equal(subjectOf(token), null, token);
  });
});
