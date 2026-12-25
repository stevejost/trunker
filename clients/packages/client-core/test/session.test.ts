// A scanner session against an in-process trunker-wire server (fake
// sockets, fake timers, fake Opus decoders; no network): hello, subscribe,
// the talkgroup table, calls and their audio, settings per system,
// reconnect and resubscribe, investigate, and the Delay timer (#252).
// Synthetic talkgroups and unit IDs only.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { Event, TalkgroupInfo } from "@trunker/protocol";

import { DEFAULT_BACKOFF, LIBRARY_PREFIX, MemoryStorage, OPUS_FRAME_SAMPLES, STORAGE_PREFIX, ScannerSession, TICK_MS, addList, loadLibrary } from "../src/index.ts";
import type { ConnectionStatus, OpusCallDecoder, OpusDecoderOptions } from "../src/index.ts";

import { FakeServer, FakeTimers } from "./fakes.ts";

const T0 = Date.UTC(2026, 0, 15, 12, 0, 0);
const SYSTEM = "Synthetic";

const TABLE: TalkgroupInfo[] = [
  { talkgroup: 4101, alpha_tag: "Sheriff Dispatch", description: "", tag: "Law Dispatch", category: "Sheriff", mode: "D" },
  { talkgroup: 5201, alpha_tag: "Fire Dispatch", description: "", tag: "Fire Dispatch", category: "Fire", mode: "D" },
];

/** A decoder that turns each packet into a block of `packet[0] / 100` at once. */
function fakeDecoder(options: OpusDecoderOptions): Promise<OpusCallDecoder> {
  return Promise.resolve({
    backend: "wasm",
    decode: (packet) => options.onPcm(new Float32Array(OPUS_FRAME_SAMPLES).fill((packet[0] ?? 0) / 100)),
    flush: () => Promise.resolve(),
    close: () => {},
  });
}

const settle = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

function callStart(callId: number, talkgroup: number, at: number, system = SYSTEM): Event {
  return {
    type: "call_start", call_id: callId, system, talkgroup, source: 1000 + callId,
    frequency_hz: 851_012_500, slot: null, timestamp_ms: at,
  };
}

function callEnd(callId: number, at: number): Event {
  return { type: "call_end", call_id: callId, reason: "terminator", frame_count: 10, timestamp_ms: at };
}

function rig(options: { storage?: MemoryStorage; investigate?: boolean } = {}) {
  const server = new FakeServer([options.investigate === false ? { name: SYSTEM } : { name: SYSTEM, investigate: { window_s: 60 } }]);
  const timers = new FakeTimers();
  const storage = options.storage ?? new MemoryStorage();
  const statuses: ConnectionStatus[] = [];
  let changes = 0;
  const session = new ScannerSession({
    url: "ws://scanner.lan/wire",
    storage,
    now: () => T0 + timers.now,
    createSocket: server.createSocket,
    timers,
    random: () => 0.999_999,
    onChange: () => {
      changes += 1;
    },
    onStatus: (status) => statuses.push(status),
    audio: { createDecoder: fakeDecoder, defer: (callback) => callback() },
  });
  session.setAudioRunning(true);
  session.start();
  return { server, timers, storage, statuses, session, changes: () => changes };
}

describe("ScannerSession", () => {
  it("says hello, subscribes to every call, and loads the system's settings", () => {
    const storage = new MemoryStorage();
    storage.set(`${STORAGE_PREFIX}${SYSTEM}`, JSON.stringify({ priorities: { 4101: 1 }, delaySeconds: 0 }));
    const { server, session } = rig({ storage });
    server.accept();
    assert.deepEqual(server.commands(), [{ type: "subscribe_all" }]);
    assert.equal(session.systemName, SYSTEM);
    assert.equal(session.scanner.priority(4101), 1);
    assert.equal(session.scanner.investigateAvailable(), true);
  });

  it("asks for audio only while its sound is on, on a new connection too", () => {
    const { server, timers, session } = rig();
    const none = { type: "subscribe", targets: [] };
    server.accept();
    session.setAudioRunning(true); // no change
    session.setAudioRunning(false);
    assert.deepEqual(server.commands(), [{ type: "subscribe_all" }, none]);
    server.drop();
    timers.advance(DEFAULT_BACKOFF.initialMs);
    server.accept();
    session.setAudioRunning(true);
    assert.deepEqual(server.commands(), [none, { type: "subscribe_all" }]);
  });

  it("assembles the talkgroup table from its parts, for its own system only", () => {
    const { server, session } = rig();
    server.accept();
    server.send({ type: "talkgroups", system: SYSTEM, part: 0, parts: 2, talkgroups: TABLE.slice(0, 1) });
    server.send({ type: "talkgroups", system: SYSTEM, part: 1, parts: 2, talkgroups: TABLE.slice(1) });
    server.send({ type: "talkgroups", system: "Elsewhere", part: 0, parts: 1, talkgroups: [] });
    assert.equal(session.scanner.label(4101), "Sheriff Dispatch");
    assert.equal(session.scanner.label(5201), "Fire Dispatch");
  });

  it("plays a call: selects it, decodes its audio into Replay and the live stream, then ends it", async () => {
    const { server, session } = rig();
    server.accept();
    server.send(callStart(1, 4101, T0));
    server.send(callStart(2, 5201, T0, "Elsewhere"));
    assert.equal(session.scanner.currentId, 1);
    assert.equal(session.scanner.calls.size, 1, "another system's call is not this scanner's");
    assert.equal(session.audio.liveCallId, 1);
    for (let sequence = 0; sequence < 12; sequence += 1) server.sendAudio(1, sequence, Uint8Array.of(50));
    server.sendAudio(2, 0, Uint8Array.of(90));
    await settle();
    const key = session.scanner.calls.get(1)?.key ?? "";
    assert.equal(session.store.forCall(key).length, 12);
    server.send(callEnd(1, T0 + 1000));
    await settle();
    assert.equal(session.scanner.recent[0]?.key, key);
    assert.equal(session.audio.liveCallId, null);
    const out = new Float32Array(12 * OPUS_FRAME_SAMPLES);
    session.audio.render(out);
    assert.ok(out.some((v) => Math.abs(v - 0.5) < 1e-6), "the ended call plays out");
    assert.ok(session.replayCall(key));
    assert.notEqual(session.audio.clip, null);
  });

  it("reconnects with backoff, resubscribes, and rebuilds calls from the server's replay", () => {
    const { server, timers, session, statuses } = rig();
    let inProgress: Event[] = [callStart(1, 4101, T0)];
    server.onAccept = () => {
      for (const event of inProgress) server.send(event);
    };
    server.accept();
    const key = session.scanner.calls.get(1)?.key;
    assert.equal(session.scanner.currentId, 1);
    server.drop();
    assert.equal(statuses.at(-1)?.state, "waiting");
    assert.equal(session.scanner.calls.size, 0, "calls are forgotten while down");
    assert.equal(session.scanner.investigateAvailable(), false);
    timers.advance(DEFAULT_BACKOFF.initialMs);
    assert.equal(server.sockets.length, 2);
    server.accept();
    assert.deepEqual(server.commands(), [{ type: "subscribe_all" }], "resubscribed on the new socket");
    assert.equal(session.scanner.calls.get(1)?.key, key, "the call in progress is the same call");
    assert.equal(session.scanner.currentId, 1);
    assert.equal(session.audio.liveCallId, 1);
    inProgress = [];
    server.drop();
    session.connection.retryNow();
    assert.equal(server.sockets.length, 3, "a wake-up retries at once");
  });

  it("investigates a call and shows the reply; a disconnect forgets the request", async () => {
    const { server, session, timers } = rig();
    server.accept();
    server.send(callStart(1, 4101, T0));
    const call = session.scanner.calls.get(1) ?? null;
    session.investigate(call);
    assert.deepEqual(server.commands().at(-1), { type: "investigate", call_id: 1 });
    assert.deepEqual(session.scanner.investigation(1), { state: "asking", reason: null });
    server.send({ type: "investigate_reply", call_id: 1, accepted: true, bundle: "b1", talkgroup: 4101 });
    await settle();
    assert.deepEqual(session.scanner.investigation(1), { state: "saved", reason: null });

    server.send(callStart(2, 5201, T0));
    session.investigate(session.scanner.calls.get(2) ?? null);
    server.drop();
    await settle();
    assert.equal(session.scanner.investigation(2), null);
    timers.advance(DEFAULT_BACKOFF.initialMs);
    server.systems = [{ name: SYSTEM }];
    server.accept();
    server.send(callStart(3, 5201, T0));
    session.investigate(session.scanner.calls.get(3) ?? null);
    assert.deepEqual(server.commands(), [{ type: "subscribe_all" }], "no buffer, no request");
  });

  it("saves settings per system after a user action", () => {
    const { server, session, storage } = rig();
    server.accept();
    session.act((now) => session.scanner.setPriority(5201, 2, now));
    const stored = JSON.parse(storage.get(`${STORAGE_PREFIX}${SYSTEM}`) ?? "{}") as { priorities?: unknown };
    assert.deepEqual(stored.priorities, { 5201: 2 });
  });

  it("moves on the moment a Delay runs out, and expires avoids on the tick", () => {
    const { server, session, timers, storage } = rig();
    server.accept();
    server.send(callStart(1, 4101, T0));
    server.send(callStart(2, 5201, T0 + 100));
    server.send(callEnd(1, T0 + 1000));
    assert.equal(session.scanner.currentId, null, "waiting for a reply on 4101");
    timers.advance(session.scanner.settings.delaySeconds * 1000 - 1);
    assert.equal(session.scanner.currentId, null);
    timers.advance(1);
    assert.equal(session.scanner.currentId, 2);

    session.act((now) => session.scanner.avoid(5201, "15m", now));
    assert.equal(session.scanner.currentId, null);
    for (let waited = 0; waited <= 15 * 60_000; waited += TICK_MS) {
      timers.advance(TICK_MS);
      server.heartbeat(); // a quiet server still says it is there
    }
    assert.equal(session.scanner.currentId, 2, "the avoid expired");
    const stored = JSON.parse(storage.get(`${STORAGE_PREFIX}${SYSTEM}`) ?? "{}") as { avoids?: unknown };
    assert.deepEqual(stored.avoids, {}, "and the expiry was saved");
  });

  it("an older server's hello names no system: every call is the scanner's", () => {
    const { server, session } = rig();
    server.systems = [];
    server.accept();
    assert.equal(session.systemName, "P25 system");
    server.send(callStart(1, 4101, T0, "anything"));
    assert.equal(session.scanner.currentId, 1);
  });

  it("follows the system it was given, even when the hello does not list it", () => {
    const server = new FakeServer([{ name: "Alpha" }, { name: SYSTEM }]);
    const session = new ScannerSession({
      url: "ws://scanner.lan/wire", storage: new MemoryStorage(), system: SYSTEM,
      createSocket: server.createSocket, timers: new FakeTimers(), now: () => T0,
    });
    session.start();
    server.accept();
    assert.equal(session.systemName, SYSTEM);
    server.send(callStart(1, 4101, T0, "Alpha"));
    server.send(callStart(2, 4101, T0));
    assert.deepEqual([...session.scanner.calls.keys()], [2]);
    server.systems = [{ name: "Alpha" }];
    server.drop();
    session.connection.retryNow();
    server.accept();
    server.send(callStart(3, 4101, T0, "Alpha"));
    assert.equal(session.scanner.calls.size, 0, "Alpha's calls are not this scanner's");
    session.stop();
  });

  it("stop closes the connection and the clock", () => {
    const { server, session, timers, changes } = rig();
    server.accept();
    session.stop();
    const before = changes();
    timers.advance(60_000);
    assert.equal(server.sockets.length, 1);
    assert.equal(changes(), before, "no more ticks");
  });
});

describe("the library in storage (#255)", () => {
  const table: Event = { type: "talkgroups", system: SYSTEM, part: 0, parts: 1, talkgroups: TABLE };
  const names = (storage: MemoryStorage) => loadLibrary(storage, SYSTEM)?.lists.map((list) => list.name);
  const add = (session: ScannerSession, name: string) => session.act((now) => session.scanner.changeLibrary((library) => addList(library, name).library, now));

  it("is not overwritten by another tab that only changed a setting, and that tab follows it", () => {
    const storage = new MemoryStorage();
    const a = rig({ storage });
    const b = rig({ storage });
    for (const { server } of [a, b]) {
      server.accept();
      server.send(table);
    }
    add(a.session, "Local");
    b.session.act((now) => b.session.scanner.avoid(4101, "15m", now));
    b.timers.advance(16 * 60_000);
    assert.deepEqual(names(storage), ["Local"]);
    b.session.storageChanged("something.else");
    assert.deepEqual(b.session.scanner.library.lists, []);
    b.session.storageChanged(LIBRARY_PREFIX + SYSTEM);
    add(b.session, "Wide");
    assert.deepEqual(names(storage), ["Local", "Wide"]);
  });

  it("is stored without a talkgroup table, and kept when one comes", () => {
    const { server, session, storage } = rig();
    server.accept();
    add(session, "Local");
    assert.deepEqual(names(storage), ["Local"]);
    server.send(table);
    assert.deepEqual(names(storage), ["Local"]);
    assert.deepEqual(session.scanner.library.departments.map((department) => department.name), ["Fire", "Sheriff"]);
  });
});
