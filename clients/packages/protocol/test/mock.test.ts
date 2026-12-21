// The no-radio mock (tools/web_mock.mjs) serves trunker-wire at /wire, and
// this package decodes it as it decodes the engine's golden frames: one
// codec for the engine, the mock and every client (#250).

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import type { ChildProcess } from "node:child_process";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { after, before, describe, it } from "node:test";

import { decodeFrame, encodeCommand, frameFromMessage } from "../src/index.ts";
import type { Message } from "../src/index.ts";

const ROOT = join(import.meta.dirname, "..", "..", "..", "..");
const MOCK = join(ROOT, "tools", "web_mock.mjs");
const FIXTURES = join(import.meta.dirname, "..", "fixtures");

/** Bytes before the Opus packet in the audio fixture: frame header, call id, sequence. */
const AUDIO_FIXTURE_HEADER_BYTES = 4 + 1 + 8 + 4;

/** Close code for a protocol violation (RFC 6455 §7.4.1). */
const CLOSE_PROTOCOL_ERROR = 1002;

/** Longest a test waits for the mock. */
const TIMEOUT_MS = 10_000;

/** Start the mock on a free port and resolve with that port. */
function startMock(): Promise<{ child: ChildProcess; port: number }> {
  const child = spawn(process.execPath, [MOCK, "--port", "0"], { stdio: ["ignore", "pipe", "inherit"] });
  return new Promise((resolve, reject) => {
    let output = "";
    child.stdout?.setEncoding("utf8");
    child.stdout?.on("data", (chunk: string) => {
      output += chunk;
      const port = /:(\d+)\//.exec(output)?.[1];
      if (port !== undefined) resolve({ child, port: Number(port) });
    });
    child.on("exit", (code) => reject(new Error(`mock exited with ${code}: ${output}`)));
  });
}

/** A connection to `path` and a reader of its decoded messages, in order. */
async function connect(port: number, path = "/wire"): Promise<{ socket: WebSocket; next: () => Promise<Message> }> {
  const socket = new WebSocket(`ws://127.0.0.1:${port}${path}`);
  socket.binaryType = "arraybuffer";
  const queue: Message[] = [];
  const waiting: ((message: Message) => void)[] = [];
  socket.addEventListener("message", (event) => {
    const message = decodeFrame(frameFromMessage(new Uint8Array(event.data as ArrayBuffer)));
    const waiter = waiting.shift();
    if (waiter) waiter(message);
    else queue.push(message);
  });
  await once(socket, "open");
  const next = (): Promise<Message> => {
    const message = queue.shift();
    return message ? Promise.resolve(message) : new Promise((resolve) => waiting.push(resolve));
  };
  return { socket, next };
}

describe("the mock's /wire", { timeout: TIMEOUT_MS }, () => {
  let mock: { child: ChildProcess; port: number };

  before(async () => {
    mock = await startMock();
  });

  after(() => {
    mock.child.kill();
  });

  it("says hello as the engine does: its system and investigate window, then the table in parts, then the open patch", async () => {
    const { socket, next } = await connect(mock.port);
    const golden = decodeFrame(frameFromMessage(new Uint8Array(readFileSync(join(FIXTURES, "hello.bin")))));
    assert.ok(golden.kind === "hello");
    assert.deepEqual(await next(), {
      kind: "hello",
      hello: { ...golden.hello, systems: [{ name: "Synthetic County", investigate: { window_s: 120 } }] },
    });
    const talkgroups: number[] = [];
    for (let part = 0; ; part += 1) {
      const message = await next();
      assert.ok(message.kind === "event" && message.event.type === "talkgroups", JSON.stringify(message));
      assert.equal(message.event.system, "Synthetic County");
      assert.equal(message.event.part, part);
      talkgroups.push(...message.event.talkgroups.map((info) => info.talkgroup));
      if (part === message.event.parts - 1) break;
    }
    assert.ok(talkgroups.length > 0 && talkgroups.includes(4101), `table: ${talkgroups.join(",")}`);
    const patch = await next();
    assert.ok(patch.kind === "event" && patch.event.type === "patch_started", JSON.stringify(patch));
    socket.close();
  });

  it("answers investigate on the socket that asked", async () => {
    const { socket, next } = await connect(mock.port);
    let callId: number | null = null;
    while (callId === null) {
      const message = await next();
      if (message.kind === "event" && message.event.type === "call_start") callId = message.event.call_id;
    }
    socket.send(encodeCommand({ type: "investigate", call_id: callId }));
    for (;;) {
      const message = await next();
      if (message.kind !== "event" || message.event.type !== "investigate_reply") continue;
      assert.equal(message.event.call_id, callId);
      assert.equal(typeof message.event.accepted, "boolean");
      break;
    }
    socket.close();
  });

  it("refuses the signal feed on /wire/signal, after a hello", async () => {
    const { socket, next } = await connect(mock.port, "/wire/signal");
    assert.equal((await next()).kind, "hello");
    socket.send(encodeCommand({ type: "signal_subscribe", window: "30s" }));
    const refusal = await next();
    assert.deepEqual(refusal, { kind: "signal_event", event: { type: "refused", reason: "not_enabled" } });
    socket.close();
  });

  it("sends Opus audio for a started call, under its id", async () => {
    const { socket, next } = await connect(mock.port);
    const opus = new Uint8Array(readFileSync(join(FIXTURES, "audio.bin"))).subarray(AUDIO_FIXTURE_HEADER_BYTES);
    const started = new Set<number>();
    for (;;) {
      const message = await next();
      if (message.kind === "event" && message.event.type === "call_start") started.add(message.event.call_id);
      if (message.kind === "audio") {
        assert.ok(started.has(message.audio.call_id), `audio for call ${message.audio.call_id} before its start`);
        assert.deepEqual(message.audio.data, opus);
        break;
      }
    }
    socket.close();
  });

  it("takes commands and heartbeats, and closes on a text message", async () => {
    const { socket, next } = await connect(mock.port);
    socket.send(encodeCommand({ type: "subscribe", targets: [] }));
    socket.send(new Uint8Array(readFileSync(join(FIXTURES, "heartbeat.bin"))));
    socket.send(encodeCommand({ type: "subscribe_all" }));
    // Still connected, and hearing every call again: the loop always has a
    // call with audio in its first seconds.
    while ((await next()).kind !== "audio");
    const closed = once(socket, "close");
    socket.send('{"type":"subscribe_all"}');
    const [event] = (await closed) as [CloseEvent];
    assert.equal(event.code, CLOSE_PROTOCOL_ERROR);
  });
});
