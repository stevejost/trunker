// The session with Clerk when things go wrong: no network, a sign-in left
// half way, a session ended elsewhere, a sign-out Clerk never heard of.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { ClerkSession } from "../src/clerk-session.ts";
import type { ClerkObject, Presented } from "../src/clerk-session.ts";
import { presented, withGoogle } from "../src/present.ts";

const NEVER = new Promise<never>(() => {});

function jwt(exp: number, id = 0): string {
  return `h.${Buffer.from(JSON.stringify({ exp, id })).toString("base64url")}.s`;
}

type Phone = { session: ClerkObject["session"]; client: { id: string; signedInSessions?: unknown[] } | undefined; loaded: boolean; started: boolean; credential: boolean; signedOut: boolean; accountForgotten: boolean };

/** A phone signed in, with a clock that jumps instead of waiting. */
function rig(change: Partial<Phone> = {}) {
  const fetched: boolean[] = [];
  const phone: Phone = {
    session: { getToken: async ({ skipCache }) => (fetched.push(skipCache ?? false), jwt(3600, skipCache ? 2 : 1)) },
    client: { id: "client_1" }, loaded: true, started: true, credential: true, signedOut: false, accountForgotten: false, ...change,
  };
  const steps = {
    present: async (): Promise<Presented> => ({ sessionId: "s2" }),
    signOut: async () => void (phone.session = null),
    setActive: async (session: string) => {
      activated.push(session);
      phone.session = { getToken: async () => jwt(3600, 3) };
    },
  };
  const activated: string[] = [];
  const clerk: ClerkObject = {
    get loaded() { return phone.loaded; },
    get client() { return phone.client; },
    get session() { return phone.session; },
    setActive: ({ session }) => steps.setActive(session),
    signOut: () => steps.signOut(),
  };
  const session = new ClerkSession({
    clerk: () => (phone.started ? clerk : null),
    present: () => steps.present(),
    hasCredential: async () => phone.credential,
    forgetCredential: async () => void (phone.credential = false),
    forgetAccount: async () => void (phone.accountForgotten = true),
    signedOut: { get: async () => phone.signedOut, set: async (on) => void (phone.signedOut = on) },
    wait: () => new Promise((resolve) => setImmediate(resolve)),
    now: () => 0,
  });
  return { phone, steps, activated, fetched, session };
}

/** The phone as the SDK starts it without a network and without a stored client. */
const OFFLINE = { session: null, client: { id: "client_DUMMY_ID" } };

describe("ClerkSession.token", () => {
  it("gives the kept token, and a new one for one refused", async () => {
    const { session, fetched } = rig();
    const kept = await session.token("trunker", null);
    assert.equal(kept, jwt(3600, 1));
    assert.equal(await session.token("trunker", kept), jwt(3600, 2));
    assert.deepEqual(fetched, [false, false, true]);
  });

  it("replaces a token about to expire", async () => {
    const { session, phone } = rig();
    phone.session = { getToken: async ({ skipCache }) => jwt(skipCache ? 3600 : 20) };
    assert.equal(await session.token("trunker", null), jwt(3600));
  });

  it("never gives a refused token again", async () => {
    const { session, phone } = rig();
    phone.session = { getToken: async () => jwt(3600) };
    await assert.rejects(session.token("trunker", jwt(3600)), /same token/);
  });

  it("is null when Clerk says nobody is signed in", async () => {
    assert.equal(await rig({ session: null }).session.token("trunker", null), null);
  });

  it("does not take having no network for being signed out", async () => {
    await assert.rejects(rig(OFFLINE).session.token("trunker", null), /does not answer/);
    await assert.rejects(rig({ ...OFFLINE, client: undefined }).session.token("trunker", null), /does not answer/);
    await assert.rejects(rig({ loaded: false }).session.token("trunker", null), /does not answer/);
    await assert.rejects(rig({ started: false }).session.token("trunker", null), /does not answer/);
    await assert.rejects(rig({ session: undefined }).session.token("trunker", null), /changing/);
  });

  it("asks for a sign-in, not for a network, on a phone that never signed in", async () => {
    assert.equal(await rig({ ...OFFLINE, credential: false }).session.token("trunker", null), null);
    assert.equal(await rig({ loaded: false, credential: false }).session.token("trunker", null), null);
  });

  it("stays signed in when Clerk fails, sends nothing or never answers", async () => {
    const { session, phone } = rig();
    phone.session = { getToken: () => Promise.reject(new Error("Network request failed")) };
    await assert.rejects(session.token("trunker", null), /Network request failed/);
    phone.session = { getToken: async () => null };
    await assert.rejects(session.token("trunker", null), /no token/);
    phone.session = { getToken: () => NEVER };
    await assert.rejects(session.token("trunker", null), /does not answer/);
  });

  it("is null when Clerk ended the session while asked", async () => {
    const { session, phone } = rig();
    phone.session = { getToken: async () => { phone.session = null; throw new Error("Unauthenticated"); } };
    assert.equal(await session.token("trunker", null), null);
  });

  it("is null when the user signed out while Clerk answered", async () => {
    const { session, phone, steps } = rig();
    let answer!: (token: string) => void;
    phone.session = { getToken: () => new Promise((resolve) => (answer = resolve)) };
    steps.signOut = async () => {}; // the session lingers in memory
    const token = session.token("trunker", null);
    while (answer === undefined) await new Promise((resolve) => setImmediate(resolve));
    await session.signOut();
    answer(jwt(3600));
    assert.equal(await token, null);
  });
});

describe("ClerkSession.signOut", () => {
  it("ends the session at Clerk, and lets the picker ask again", async () => {
    const { session, phone } = rig();
    await session.signOut();
    assert.equal(phone.session, null);
    assert.equal(phone.accountForgotten, true);
    assert.equal(await session.token("trunker", null), null);
  });

  it("works without a network, and lasts, though the SDK still has the session", async () => {
    const { session, phone, steps } = rig();
    for (const signOut of [() => Promise.reject(new Error("offline")), () => NEVER]) {
      steps.signOut = signOut;
      Object.assign(phone, { credential: true, signedOut: false });
      await session.signOut();
      assert.equal(phone.credential, false);
      assert.notEqual(phone.session, null);
      assert.equal(await session.token("trunker", null), null);
    }
  });

  it("forgets the credential when the SDK, without a network, only seems to sign out", async () => {
    const { session, phone, steps } = rig({ client: { id: "client_1", signedInSessions: ["s1"] } });
    await session.signOut(); // the session is null after it, and the client still has it
    assert.deepEqual([phone.session, phone.credential, phone.signedOut], [null, false, true]);
    let ended = 0;
    steps.signOut = async () => void (ended += 1);
    await session.signIn();
    assert.equal(ended, 1, "the one Clerk still has goes first");
    assert.equal(await session.token("trunker", null), jwt(3600, 3));
  });

  it("ends the session of a sign-in that comes in after it", async () => {
    const { session, phone, steps, activated } = rig({ session: null });
    let late!: (result: Presented) => void;
    steps.present = () => new Promise((resolve) => (late = resolve));
    const signIn = session.signIn();
    while (late === undefined) await new Promise((resolve) => setImmediate(resolve));
    await session.signOut();
    Object.assign(phone, { credential: true, client: { id: "client_1", signedInSessions: ["late"] } });
    late({ sessionId: "late" });
    await assert.rejects(signIn, /not finished/);
    assert.deepEqual([activated, phone.credential, phone.signedOut], [[], false, true]);
  });

  it("forgets the credential when the SDK has not loaded", async () => {
    const { session, phone } = rig({ loaded: false });
    await session.signOut();
    assert.deepEqual([phone.credential, phone.signedOut], [false, true]);
  });
});

describe("ClerkSession.signIn", () => {
  it("activates the new session, also after a sign-out Clerk never heard of", async () => {
    const { session, phone, activated } = rig({ signedOut: true });
    await session.signIn();
    assert.deepEqual(activated, ["s2"]);
    assert.equal(phone.signedOut, false);
    assert.equal(await session.token("trunker", null), jwt(3600, 3));
  });

  it("says why not, and stays signed out", async () => {
    const { session, steps, phone, activated } = rig({ session: null, signedOut: true });
    steps.present = async () => ({ why: "cancelled" });
    await assert.rejects(session.signIn(), /it was cancelled/);
    steps.present = async () => ({ why: "another step" });
    await assert.rejects(session.signIn(), /another step/);
    steps.present = () => Promise.reject({ errors: [{ longMessage: "This account may not sign in." }] });
    await assert.rejects(session.signIn(), /^Error: This account may not sign in$/);
    assert.deepEqual([activated, phone.signedOut], [[], true]);
  });

  it("can be tried again when the new session could not be activated", async () => {
    const { session, steps, phone, activated } = rig({ session: null, signedOut: true });
    const { setActive } = steps;
    steps.setActive = async () => {
      phone.client = { id: "client_1", signedInSessions: ["s2"] };
      throw Object.assign(new Error("Network error at https://id.example/v1/client?x=1"), { code: "network_error" });
    };
    await assert.rejects(session.signIn(), /^Error: the sign-in service does not answer$/);
    assert.equal(phone.signedOut, true);
    steps.setActive = setActive;
    steps.signOut = async () => void (phone.client = { id: "client_1", signedInSessions: [] });
    steps.present = async () => {
      assert.deepEqual(phone.client?.signedInSessions, [], "Clerk allows no second session");
      return { sessionId: "s3" };
    };
    await session.signIn();
    assert.deepEqual([activated, phone.signedOut], [["s3"], false]);
  });

  it("does not wait for ever for an SDK that never loads", async () => {
    await assert.rejects(rig({ loaded: false }).session.signIn(), /does not answer/);
  });

  it("lets a new sign-in take the place of one left half way", async () => {
    const { session, steps, activated } = rig({ session: null });
    let late!: (result: Presented) => void;
    steps.present = () => new Promise((resolve) => (late = resolve));
    const first = session.signIn();
    while (late === undefined) await new Promise((resolve) => setImmediate(resolve));
    steps.present = async () => ({ sessionId: "second" });
    await session.signIn();
    late({ sessionId: "first" });
    await assert.rejects(first, /not finished/);
    assert.deepEqual(activated, ["second"]);
  });
});

describe("a provider's sign-in", () => {
  const nothing = { createdSessionId: null };

  it("is a session, a cancel or a step this app lacks", () => {
    assert.deepEqual(presented({ createdSessionId: "s" }), { sessionId: "s" });
    assert.deepEqual(presented(nothing), { why: "cancelled" });
    assert.deepEqual(presented({ ...nothing, signIn: { status: "needs_second_factor" } }), { why: "another step" });
    assert.deepEqual(presented({ ...nothing, signUp: { status: "missing_requirements" } }), { why: "another step" });
    assert.deepEqual(presented({ ...nothing, signUp: { status: "missing_requirements" }, authSessionResult: { type: "dismiss" } }), { why: "cancelled" });
  });

  it("goes to the browser when Google's picker fails, and only then", async () => {
    const why: string[] = [];
    const browser = async () => ({ createdSessionId: "browser" });
    const failed = (code: string) => () => Promise.reject(Object.assign(new Error("no provider"), { code }));
    assert.deepEqual(await withGoogle(failed("GOOGLE_SIGN_IN_ERROR"), browser, (text) => why.push(text)), { sessionId: "browser" });
    assert.deepEqual(why, ["no provider"]);
    await assert.rejects(withGoogle(failed("other"), browser, () => assert.fail()), /no provider/);
    assert.deepEqual(await withGoogle(async () => nothing, browser, () => assert.fail()), { why: "cancelled" });
  });
});
