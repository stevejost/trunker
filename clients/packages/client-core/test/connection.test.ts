// The connection against a fake socket and fake timers: decoding, the
// hello check, reconnect with backoff, the silence watchdog and stop.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, it } from "node:test";

import { encodeFrame, FRAME_KIND } from "@trunker/protocol";
import type { Message } from "@trunker/protocol";

import {
  INVESTIGATE_UNSUPPORTED,
  CLOSE_PROTOCOL_ERROR,
  CLOSE_SERVER_SILENT,
  CONNECT_TIMEOUT_MS,
  DEFAULT_BACKOFF,
  SIGNAL_WIRE_PATH,
  SILENCE_TIMEOUT_MS,
  WireConnection,
  backoffDelay,
  wireUrl,
} from "../src/index.ts";
import type { ConnectionStatus, SubscriptionCommand } from "../src/index.ts";

import { FakeServer, FakeSocket, FakeTimers, sentCommands } from "./fakes.ts";

const FIXTURES = join(import.meta.dirname, "..", "..", "protocol", "fixtures");

/** A golden frame as one WebSocket message's data. */
function fixture(name: string): ArrayBuffer {
  const bytes = readFileSync(join(FIXTURES, name));
  return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length);
}

function harness() {
  const sockets: FakeSocket[] = [];
  const messages: Message[] = [];
  const statuses: ConnectionStatus[] = [];
  const timers = new FakeTimers();
  const connection = new WireConnection({
    url: "ws://scanner.lan/wire",
    onMessage: (message) => messages.push(message),
    onStatus: (status) => statuses.push(status),
    createSocket: (url) => {
      const socket = new FakeSocket(url);
      sockets.push(socket);
      return socket;
    },
    timers,
    random: () => 0.999_999,
  });
  const socket = (index: number): FakeSocket => {
    const found = sockets[index];
    assert.ok(found, `socket ${index} was opened`);
    return found;
  };
  return { connection, sockets, socket, messages, statuses, timers };
}

describe("backoffDelay", () => {
  it("doubles from the initial delay up to the cap, jittered down to half", () => {
    const top = () => 0.999_999;
    assert.deepEqual([1, 2, 3, 4, 5, 6, 7].map((attempt) => backoffDelay(attempt, DEFAULT_BACKOFF, top)), [500, 1000, 2000, 4000, 8000, 15_000, 15_000]);
    assert.equal(backoffDelay(3, DEFAULT_BACKOFF, () => 0), 1000);
  });
});

describe("wireUrl", () => {
  it("is the page's own host, wss under https", () => {
    assert.equal(wireUrl({ protocol: "http:", host: "scanner.lan:8080" }), "ws://scanner.lan:8080/wire");
    assert.equal(wireUrl({ protocol: "https:", host: "example.org" }), "wss://example.org/wire");
  });

  it("names the signal-only endpoint", () => {
    assert.equal(wireUrl({ protocol: "http:", host: "scanner.lan:8080" }, SIGNAL_WIRE_PATH), "ws://scanner.lan:8080/wire/signal");
  });
});

describe("WireConnection", () => {
  it("decodes frames, sends commands once open, and asks for array buffers", () => {
    const { connection, socket, messages, statuses } = harness();
    connection.start();
    assert.equal(socket(0).binaryType, "arraybuffer");
    assert.equal(connection.send({ type: "subscribe", targets: [] }), false, "not open yet");
    socket(0).open();
    socket(0).receive(fixture("hello.bin"));
    socket(0).receive(fixture("signal_table.bin"));
    assert.deepEqual(messages.map((message) => message.kind), ["hello", "signal_event"]);
    assert.equal(connection.send({ type: "signal_tune_reset" }), true);
    assert.deepEqual(socket(0).sent[0], new Uint8Array(readFileSync(join(FIXTURES, "command_signal_tune_reset.bin"))));
    assert.deepEqual(statuses.map((status) => status.state), ["connecting", "open"]);
  });

  it("reconnects with growing delays, and a hello resets them", () => {
    const { connection, sockets, socket, statuses, timers } = harness();
    connection.start();
    socket(0).serverClose(1006);
    assert.deepEqual(statuses.at(-1), { state: "waiting", attempt: 1, retryInMs: 500, reason: "closed with code 1006" });
    timers.advance(499);
    assert.equal(sockets.length, 1);
    timers.advance(1);
    assert.equal(sockets.length, 2);
    socket(1).open();
    socket(1).serverClose(1006);
    assert.deepEqual(statuses.at(-1), { state: "waiting", attempt: 2, retryInMs: 1000, reason: "closed with code 1006" });
    timers.advance(1000);
    socket(2).open();
    socket(2).receive(fixture("hello.bin"));
    socket(2).serverClose(1001);
    assert.deepEqual(statuses.at(-1), { state: "waiting", attempt: 1, retryInMs: 500, reason: "closed with code 1001" });
  });

  it("drops a server that sends text, garbage or another protocol's hello", () => {
    const wrongHello = encodeFrame(FRAME_KIND.hello, new TextEncoder().encode('{"protocol":"other","version":1,"audio":{}}'));
    const cases: [string, unknown][] = [
      ["text", "hello"],
      ["garbage", new Uint8Array([0, 0, 0, 9, 1]).buffer],
      ["wrong hello", wrongHello.buffer],
    ];
    for (const [name, data] of cases) {
      const { connection, socket, messages, statuses } = harness();
      connection.start();
      socket(0).open();
      socket(0).receive(data);
      assert.equal(socket(0).closed?.code, CLOSE_PROTOCOL_ERROR, name);
      assert.equal(messages.length, 0, name);
      assert.equal(statuses.at(-1)?.state, "waiting", name);
    }
  });

  it("calls a silent server dead after two heartbeats, but not one that sends heartbeats", () => {
    const { connection, socket, sockets, timers } = harness();
    connection.start();
    socket(0).open();
    for (let second = 0; second < 120; second += 15) {
      timers.advance(15_000);
      socket(0).receive(fixture("heartbeat.bin"));
    }
    assert.equal(socket(0).closed, null);
    timers.advance(SILENCE_TIMEOUT_MS);
    assert.equal(socket(0).closed?.code, CLOSE_SERVER_SILENT);
    timers.advance(DEFAULT_BACKOFF.initialMs);
    assert.equal(sockets.length, 2);
  });

  it("gives up a socket that never opens, and retries", () => {
    const { connection, socket, sockets, statuses, timers } = harness();
    connection.start();
    timers.advance(CONNECT_TIMEOUT_MS - 1);
    assert.equal(socket(0).closed, null);
    timers.advance(1);
    assert.equal(socket(0).closed?.code, CLOSE_SERVER_SILENT);
    assert.equal(statuses.at(-1)?.state, "waiting");
    timers.advance(DEFAULT_BACKOFF.initialMs);
    assert.equal(sockets.length, 2);
    socket(1).open();
    timers.advance(CONNECT_TIMEOUT_MS);
    assert.equal(socket(1).closed, null, "an open socket answers to the silence watchdog only");
  });

  it("stops: closes the socket, cancels the retry and ignores the old socket's events", () => {
    const { connection, socket, sockets, statuses, timers, messages } = harness();
    connection.start();
    socket(0).serverClose(1006);
    connection.stop();
    timers.advance(60_000);
    assert.equal(sockets.length, 1);
    assert.equal(statuses.at(-1)?.state, "stopped");

    connection.start();
    socket(1).open();
    connection.stop();
    assert.equal(socket(1).closed?.code, 1000);
    socket(1).receive(fixture("hello.bin"));
    socket(1).serverClose(1000);
    assert.equal(messages.length, 0);
    assert.equal(statuses.at(-1)?.state, "stopped");
  });
});

describe("WireConnection subscriptions and investigate (#252)", () => {
  const SYSTEM = { name: "Synthetic", investigate: { window_s: 60 } };

  function served(subscription?: SubscriptionCommand) {
    const server = new FakeServer([SYSTEM]);
    const timers = new FakeTimers();
    const messages: Message[] = [];
    const connection = new WireConnection({
      url: "ws://scanner.lan/wire",
      onMessage: (message) => messages.push(message),
      createSocket: server.createSocket,
      timers,
      random: () => 0.999_999,
      ...(subscription === undefined ? {} : { subscription }),
    });
    connection.start();
    return { server, timers, messages, connection };
  }

  it("sends its subscription after every hello, and nothing without one", () => {
    const { server, timers, connection } = served({ type: "subscribe_all" });
    server.socket.open();
    assert.deepEqual(server.commands(), [], "nothing before the hello");
    assert.equal(connection.ready, false);
    server.accept();
    assert.equal(connection.ready, true);
    assert.deepEqual(server.commands(), [{ type: "subscribe_all" }]);
    server.drop();
    assert.equal(connection.ready, false);
    timers.advance(DEFAULT_BACKOFF.initialMs);
    server.accept();
    assert.equal(server.sockets.length, 2);
    assert.deepEqual(server.commands(), [{ type: "subscribe_all" }], "resubscribed after the reconnect");

    const quiet = served();
    quiet.server.accept();
    assert.deepEqual(quiet.server.commands(), [], "a signal-only client subscribes to nothing");
  });

  it("subscribe changes the subscription now and for every reconnect", () => {
    const { server, timers, connection } = served({ type: "subscribe_all" });
    const targets: SubscriptionCommand = { type: "subscribe", targets: [{ system: "Synthetic", talkgroup: 4101 }] };
    connection.subscribe(targets);
    assert.deepEqual(sentCommands(server.socket), [], "not sent before the hello");
    server.accept();
    assert.deepEqual(server.commands(), [targets]);
    connection.subscribe({ type: "subscribe_all" });
    assert.deepEqual(server.commands(), [targets, { type: "subscribe_all" }]);
    server.drop();
    timers.advance(DEFAULT_BACKOFF.initialMs);
    server.accept();
    assert.deepEqual(server.commands(), [{ type: "subscribe_all" }]);
  });

  it("retryNow reconnects at once with the backoff reset, only while waiting", () => {
    const { server, timers, connection } = served();
    connection.retryNow();
    assert.equal(server.sockets.length, 1, "not while connecting");
    for (let attempt = 1; attempt <= 4; attempt += 1) {
      server.drop();
      timers.advance(backoffDelay(attempt, DEFAULT_BACKOFF, () => 0.999_999));
    }
    server.drop();
    connection.retryNow();
    assert.equal(server.sockets.length, 6);
    server.drop();
    timers.advance(DEFAULT_BACKOFF.initialMs);
    assert.equal(server.sockets.length, 7, "the next delay starts from the first again");
  });

  it("investigate resolves with the reply for its own call", async () => {
    const { server, connection, messages } = served();
    server.accept();
    const first = connection.investigate(7);
    const second = connection.investigate(8);
    assert.deepEqual(server.commands(), [{ type: "investigate", call_id: 7 }, { type: "investigate", call_id: 8 }]);
    server.send({ type: "investigate_reply", call_id: 8, accepted: false, reason: "busy" });
    server.send({ type: "investigate_reply", call_id: 7, accepted: true, bundle: "b7", talkgroup: 4101 });
    assert.deepEqual(await second, { call_id: 8, accepted: false, reason: "busy" });
    assert.deepEqual(await first, { call_id: 7, accepted: true, bundle: "b7", talkgroup: 4101 });
    assert.equal(messages.filter((m) => m.kind === "event").length, 2, "replies still reach onMessage");
  });

  it("investigate is refused by a server without the command, and fails when the socket goes", async () => {
    const { server, connection } = served();
    await assert.rejects(connection.investigate(7), /not connected/);
    server.accept();
    const unsupported = connection.investigate(7);
    server.send({ type: "unsupported", command: "investigate" });
    assert.deepEqual(await unsupported, { call_id: 7, accepted: false, reason: INVESTIGATE_UNSUPPORTED });
    const pending = connection.investigate(9);
    server.drop();
    await assert.rejects(pending, /closed before the reply/);
  });
});
