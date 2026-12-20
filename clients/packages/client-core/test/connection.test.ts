// The connection against a fake socket and fake timers: decoding, the
// hello check, reconnect with backoff, the silence watchdog and stop.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, it } from "node:test";

import { encodeFrame, FRAME_KIND } from "@trunker/protocol";
import type { Message } from "@trunker/protocol";

import {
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
import type { ConnectionStatus, SocketLike, Timers } from "../src/index.ts";

const FIXTURES = join(import.meta.dirname, "..", "..", "protocol", "fixtures");

/** A golden frame as one WebSocket message's data. */
function fixture(name: string): ArrayBuffer {
  const bytes = readFileSync(join(FIXTURES, name));
  return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length);
}

class FakeSocket implements SocketLike {
  binaryType = "blob";
  readyState = 0;
  sent: Uint8Array[] = [];
  closed: { code: number | undefined; reason: string | undefined } | null = null;
  onopen: ((event: unknown) => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onclose: ((event: { code: number; reason: string }) => void) | null = null;
  onerror: ((event: unknown) => void) | null = null;
  readonly url: string;

  constructor(url: string) {
    this.url = url;
  }
  send(data: Uint8Array): void {
    this.sent.push(data);
  }
  close(code?: number, reason?: string): void {
    this.closed = { code, reason };
    this.readyState = 3;
  }
  open(): void {
    this.readyState = 1;
    this.onopen?.({});
  }
  receive(data: unknown): void {
    this.onmessage?.({ data });
  }
  serverClose(code: number): void {
    this.readyState = 3;
    this.onclose?.({ code, reason: "" });
  }
}

/** Timers run by hand: `advance` fires what is due, in order. */
class FakeTimers implements Timers {
  now = 0;
  #next = 1;
  #pending = new Map<number, { at: number; callback: () => void }>();
  set(callback: () => void, ms: number): unknown {
    const handle = this.#next++;
    this.#pending.set(handle, { at: this.now + ms, callback });
    return handle;
  }
  clear(handle: unknown): void {
    this.#pending.delete(handle as number);
  }
  advance(ms: number): void {
    const until = this.now + ms;
    for (;;) {
      const due = [...this.#pending.entries()].filter(([, timer]) => timer.at <= until).sort((a, b) => a[1].at - b[1].at)[0];
      if (due === undefined) break;
      this.#pending.delete(due[0]);
      this.now = due[1].at;
      due[1].callback();
    }
    this.now = until;
  }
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
