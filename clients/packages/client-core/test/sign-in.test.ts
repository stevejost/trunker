// Signing in to a gateway (#204): the connection and the session with a
// token source, against the fake server. Without one, nothing about
// signing in happens (the other tests cover the rest).

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { Event } from "@trunker/protocol";

import { DEFAULT_BACKOFF, MemoryStorage, ScannerSession, TOKEN_MARGIN_MS, TOKEN_RETRY_MS } from "../src/index.ts";
import type { AccessToken, ConnectionStatus, TokenSource } from "../src/index.ts";

import { FakeServer, FakeTimers, helloMessage } from "./fakes.ts";

const LIFETIME_MS = 10 * 60_000;
const SIGNED_IN: Event = { type: "signed_in", role: "operator" };
const CALL: Event = {
  type: "call_start", call_id: 1, system: "Synthetic", talkgroup: 4101, source: 1001,
  frequency_hz: 851_012_500, slot: null, timestamp_ms: 0,
};

const settle = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

/** Tokens "t1", "t2", ...: a new one whenever the last is to be replaced. */
class FakeTokens implements TokenSource {
  issued = 1;
  /** Every `replace` asked for. */
  readonly asked: (string | undefined)[] = [];
  /** What to answer instead: null (sign in again) or an error. */
  instead: null | Error | undefined;
  expiresInMs: number | null = LIFETIME_MS;

  async token(replace?: string): Promise<AccessToken | null> {
    this.asked.push(replace);
    if (this.instead === null) return null;
    if (this.instead !== undefined) throw this.instead;
    if (replace === `t${this.issued}`) this.issued += 1;
    return { token: `t${this.issued}`, expiresInMs: this.expiresInMs };
  }
}

function rig(options: { tokens?: FakeTokens } = {}) {
  const server = new FakeServer([{ name: "Synthetic" }]);
  const timers = new FakeTimers();
  const statuses: ConnectionStatus[] = [];
  let changes = 0;
  const session = new ScannerSession({
    url: "ws://scanner.lan/wire",
    storage: new MemoryStorage(),
    now: () => timers.now,
    createSocket: server.createSocket,
    timers,
    random: () => 0.999_999,
    onStatus: (status) => statuses.push(status),
    onChange: () => {
      changes += 1;
    },
    ...options,
  });
  session.start();
  /** Let time pass with a server that sends its heartbeats. */
  const pass = async (ms: number): Promise<void> => {
    for (let left = ms; left > 0; left -= 10_000) {
      timers.advance(Math.min(left, 10_000));
      server.heartbeat();
      await settle();
    }
  };
  return { server, timers, statuses, session, pass, changes: () => changes };
}

const authenticate = (token: string) => ({ type: "authenticate", token });

describe("a session with a token source", () => {
  it("authenticates after the hello, and is open, subscribed and has a role once signed in", async () => {
    const tokens = new FakeTokens();
    const { server, session, statuses } = rig({ tokens });
    assert.equal(server.sockets.length, 0, "the token comes first");
    await settle();
    server.accept();
    assert.deepEqual(server.commands(), [authenticate("t1")]);
    assert.equal(statuses.at(-1)?.state, "connecting");
    assert.equal(session.connection.ready, false);
    assert.equal(session.connection.role, null);
    server.send(SIGNED_IN);
    server.send(CALL);
    assert.deepEqual(server.commands(), [authenticate("t1"), { type: "subscribe", targets: [] }]);
    assert.equal(statuses.at(-1)?.state, "open");
    assert.equal(session.connection.role, "operator");
    assert.equal(session.scanner.currentId, 1);
    assert.equal(server.socket.url, "ws://scanner.lan/wire", "no token in the address");
  });

  it("takes the system from the hello that comes with signing in, on every connection (#326)", async () => {
    const { server, session, timers, statuses } = rig({ tokens: new FakeTokens() });
    const accept = async (): Promise<void> => {
      await settle();
      server.socket.open();
      server.socket.receive(helloMessage([]));
    };
    await accept();
    assert.deepEqual(server.commands(), [authenticate("t1")]);
    assert.equal(session.systemName, null, "the bare hello says nothing about the system");
    server.socket.receive(helloMessage([{ name: "Synthetic" }]));
    server.send(SIGNED_IN);
    server.send(CALL);
    assert.deepEqual(server.commands(), [authenticate("t1"), { type: "subscribe", targets: [] }], "authenticates once");
    assert.equal(statuses.at(-1)?.state, "open");
    assert.equal(session.systemName, "Synthetic");
    assert.equal(session.scanner.currentId, 1);

    server.drop();
    timers.advance(DEFAULT_BACKOFF.initialMs);
    await accept();
    assert.deepEqual(server.commands(), [authenticate("t1")]);
    assert.equal(session.systemName, "Synthetic", "the settings shown stay while it reconnects");
  });

  it("authenticates once when the first hello names the system too, and takes the rest from the full one (#326)", async () => {
    const { server, session } = rig({ tokens: new FakeTokens() });
    server.unsigned = [{ name: "Synthetic" }];
    server.systems = [{ name: "Synthetic", investigate: { window_s: 120 } }];
    server.onUnsigned = () => assert.equal(session.scanner.investigate.enabled, false);
    await settle();
    server.accept();
    server.send(SIGNED_IN);
    assert.deepEqual(server.commands(), [authenticate("t1"), { type: "subscribe", targets: [] }]);
    assert.equal(session.scanner.investigate.windowSeconds, 120);
  });

  it("replaces the token on the open connection before it expires, and takes a new role", async () => {
    const tokens = new FakeTokens();
    const { server, session, pass, statuses, changes } = rig({ tokens });
    await settle();
    server.accept();
    server.send(SIGNED_IN);
    server.send(CALL);
    await pass(LIFETIME_MS - TOKEN_MARGIN_MS - 1);
    assert.equal(server.commands().length, 2);
    await pass(1);
    assert.deepEqual(server.commands().at(-1), authenticate("t2"));
    const before = changes();
    server.send({ type: "signed_in", role: "listener" });
    assert.equal(session.connection.role, "listener");
    assert.ok(changes() > before, "the screen hears of the role");
    assert.equal(session.scanner.currentId, 1, "calls go on");
    assert.equal(server.commands().filter((command) => command.type === "subscribe").length, 1);
    assert.equal(statuses.filter((status) => status.state === "open").length, 1);
    await pass(LIFETIME_MS - TOKEN_MARGIN_MS);
    assert.deepEqual(server.commands().at(-1), authenticate("t3"), "and again");
    assert.equal(server.sockets.length, 1);
  });

  it("tries again when a token cannot be replaced for now, and leaves the connection be when signing in is needed", async () => {
    const tokens = new FakeTokens();
    const { server, pass, statuses } = rig({ tokens });
    await settle();
    server.accept();
    server.send(SIGNED_IN);
    tokens.instead = new Error("offline");
    await pass(LIFETIME_MS - TOKEN_MARGIN_MS);
    tokens.instead = undefined;
    await pass(TOKEN_RETRY_MS);
    assert.deepEqual(server.commands().at(-1), authenticate("t2"));
    server.send(SIGNED_IN);
    tokens.instead = null;
    await pass(LIFETIME_MS);
    assert.equal(statuses.at(-1)?.state, "open");
    server.send({ type: "auth_expired" });
    await pass(DEFAULT_BACKOFF.initialMs);
    assert.deepEqual(statuses.at(-1), { state: "signed_out", reason: "the sign-in expired" });
  });

  for (const refusal of [{ type: "auth_expired" }, { type: "auth_failed", reason: "bad token" }] satisfies Event[]) {
    it(`gets another token before it reconnects after ${refusal.type}`, async () => {
      const tokens = new FakeTokens();
      const { server, timers, statuses } = rig({ tokens });
      await settle();
      server.accept();
      server.send(refusal);
      assert.notEqual(server.socket.closed, null);
      assert.equal(statuses.at(-1)?.state, "waiting");
      timers.advance(DEFAULT_BACKOFF.initialMs);
      await settle();
      assert.deepEqual(tokens.asked, [undefined, "t1"]);
      server.accept();
      assert.deepEqual(server.commands(), [authenticate("t2")]);
      server.send(SIGNED_IN);
      assert.equal(statuses.at(-1)?.state, "open");
    });
  }

  it("stops when a second token in a row is refused, and says why", async () => {
    const { server, timers, statuses, session } = rig({ tokens: new FakeTokens() });
    for (const reason of ["first", "account suspended"]) {
      timers.advance(DEFAULT_BACKOFF.initialMs);
      await settle();
      server.accept();
      server.send({ type: "auth_failed", reason });
    }
    assert.deepEqual(statuses.at(-1), { state: "signed_out", reason: "account suspended" });
    assert.equal(session.connection.role, null);
    timers.advance(60 * 60_000);
    await settle();
    assert.equal(server.sockets.length, 2, "no reconnect loop");
  });

  it("keeps its token and backs off when the gateway hangs up without refusing it", async () => {
    const tokens = new FakeTokens();
    const { server, timers, statuses } = rig({ tokens });
    const delays = [500, 1000, 2000, 4000];
    for (const retryInMs of delays) {
      await settle();
      server.accept();
      server.drop();
      const status = statuses.at(-1);
      assert.equal(status?.state === "waiting" && status.retryInMs, retryInMs);
      timers.advance(retryInMs);
    }
    await settle();
    assert.deepEqual(tokens.asked, [undefined, undefined, undefined, undefined, undefined]);
    server.accept();
    server.send(SIGNED_IN);
    assert.equal(statuses.at(-1)?.state, "open");
  });

  it("without a token opens no socket, until it is started again", async () => {
    const tokens = new FakeTokens();
    tokens.instead = null;
    const { server, statuses, session } = rig({ tokens });
    await settle();
    assert.deepEqual(statuses.at(-1), { state: "signed_out", reason: null });
    assert.equal(server.sockets.length, 0);
    tokens.instead = undefined;
    session.connection.start();
    await settle();
    assert.equal(server.sockets.length, 1);
  });

  it("backs off while the provider cannot be reached, and opens nothing once stopped", async () => {
    const tokens = new FakeTokens();
    tokens.instead = new Error("offline");
    const { server, timers, statuses, session } = rig({ tokens });
    await settle();
    assert.deepEqual(statuses.at(-1), { state: "waiting", attempt: 1, retryInMs: 500, reason: "could not renew the sign-in: offline" });
    tokens.instead = undefined;
    timers.advance(DEFAULT_BACKOFF.initialMs);
    session.stop();
    await settle();
    assert.equal(server.sockets.length, 0);
    assert.equal(statuses.at(-1)?.state, "stopped");
  });

  it("a token of unknown or very long life sets no runaway timer", async () => {
    for (const expiresInMs of [null, 400 * 24 * 60 * 60_000]) {
      const tokens = new FakeTokens();
      tokens.expiresInMs = expiresInMs;
      const { server, pass } = rig({ tokens });
      await settle();
      server.accept();
      server.send(SIGNED_IN);
      await pass(LIFETIME_MS);
      assert.equal(tokens.asked.length, 1);
    }
  });
});

describe("a session without a token source", () => {
  it("never authenticates: it is open at once, and events about signing in change nothing", () => {
    const { server, session, statuses } = rig();
    server.socket.open();
    assert.equal(statuses.at(-1)?.state, "open", "before the hello, as ever");
    server.accept();
    assert.deepEqual(server.commands(), [{ type: "subscribe", targets: [] }]);
    server.send({ type: "auth_failed", reason: "sign in" });
    assert.equal(server.socket.closed, null);
    assert.equal(session.connection.role, null);
    server.drop();
    assert.equal(statuses.at(-1)?.state, "waiting");
  });
});
