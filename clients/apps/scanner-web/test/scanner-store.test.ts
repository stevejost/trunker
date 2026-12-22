// The scanner screen's store: a ScannerSession on a socket the test drives,
// a fake output, timers run by hand. Volume and mute are saved under the
// vanilla page's keys and reach the output; the output's state reaches the
// session; the connection's status and retry; replay labels. Synthetic
// talkgroups and unit IDs only.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { MemoryStorage, OPUS_FRAME_SAMPLES, STORAGE_PREFIX, addList, emptyLibrary } from "@trunker/client-core";
import type { OpusCallDecoder, OpusDecoderOptions, SocketLike, Timers, TokenSource } from "@trunker/client-core";
import { FRAME_KIND, encodeFrame } from "@trunker/protocol";
import type { Event, Hello } from "@trunker/protocol";

import { PeakHold } from "../src/audio/pull.ts";
import { LAYOUT_KEY } from "../src/scanner/layout.ts";
import { ENDED_CARD_MS } from "../src/scanner/slots.ts";
import { ScannerStore } from "../src/scanner/store.ts";
import type { Output } from "../src/scanner/store.ts";

const T0 = Date.UTC(2026, 0, 15, 12, 0, 0);
const SYSTEM = "Synthetic";

/** A socket the test opens and feeds. */
class Socket implements SocketLike {
  binaryType = "blob";
  readyState = 0;
  sent: Uint8Array[] = [];
  onopen: ((event: unknown) => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onclose: ((event: { code: number; reason: string }) => void) | null = null;
  onerror: ((event: unknown) => void) | null = null;
  send(data: Uint8Array): void {
    this.sent.push(data);
  }
  close(): void {
    this.readyState = 3;
  }
  open(): void {
    this.readyState = 1;
    this.onopen?.({});
  }
  frame(kind: number, value: unknown): void {
    const bytes = encodeFrame(kind, new TextEncoder().encode(JSON.stringify(value)));
    this.onmessage?.({ data: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length) });
  }
  serverClose(): void {
    this.readyState = 3;
    this.onclose?.({ code: 1006, reason: "" });
  }
}

/** Timers that run only when advanced. */
class Clock implements Timers {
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

/** An output that starts when told and records its gain. */
class FakeOutput implements Output {
  running = false;
  readonly peaks = new PeakHold();
  gains: [number, boolean][] = [];
  fail: Error | null = null;
  start(): Promise<void> {
    if (this.fail !== null) return Promise.reject(this.fail);
    this.running = true;
    return Promise.resolve();
  }
  setGain(volume: number, muted: boolean): void {
    this.gains.push([volume, muted]);
  }
}

/** A decoder that turns each packet into a block at once. */
function decoder(options: OpusDecoderOptions): Promise<OpusCallDecoder> {
  return Promise.resolve({
    backend: "wasm",
    decode: () => options.onPcm(new Float32Array(OPUS_FRAME_SAMPLES).fill(0.25)),
    flush: () => Promise.resolve(),
    close: () => {},
  });
}

const hello: Hello = {
  protocol: "trunker",
  version: 1,
  audio: { codec: "opus", sample_rate: 8000, channels: 1, frame_ms: 20 },
  systems: [{ name: SYSTEM }],
};

function callStart(callId: number, talkgroup: number): Event {
  return { type: "call_start", call_id: callId, system: SYSTEM, talkgroup, source: 1000 + callId, frequency_hz: 851_012_500, slot: null, timestamp_ms: T0 };
}

function audio(socket: Socket, callId: number, sequence: number): void {
  const payload = new Uint8Array(13);
  const view = new DataView(payload.buffer);
  view.setBigUint64(0, BigInt(callId));
  view.setUint32(8, sequence);
  const bytes = encodeFrame(FRAME_KIND.audio, payload);
  socket.onmessage?.({ data: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.length) });
}

const settle = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

function rig(storage = new MemoryStorage(), tokens?: TokenSource) {
  const sockets: Socket[] = [];
  const clock = new Clock();
  const output = new FakeOutput();
  const store = new ScannerStore({
    url: "ws://scanner.lan/wire",
    storage,
    now: () => T0 + clock.now,
    output: () => output,
    ...(tokens === undefined ? {} : { tokens }),
    session: {
      createSocket: () => {
        const socket = new Socket();
        sockets.push(socket);
        return socket;
      },
      timers: clock,
      random: () => 0.5,
      audio: { createDecoder: decoder, defer: (callback) => callback() },
    },
  });
  let renders = 0;
  store.subscribe(() => (renders += 1));
  store.start();
  const socket = (): Socket => {
    const last = sockets.at(-1);
    if (last === undefined) throw new Error("no socket");
    return last;
  };
  return { store, clock, output, storage, socket, renders: () => renders };
}

describe("the scanner store", () => {
  it("saves volume and mute under the vanilla page's key and sets the output's gain", () => {
    const { store, socket, output, storage } = rig();
    socket().open();
    socket().frame(FRAME_KIND.hello, hello);
    store.setVolume(0.5);
    store.toggleMuted();
    assert.deepEqual(output.gains.at(-1), [0.5, true]);
    const saved = JSON.parse(storage.get(`${STORAGE_PREFIX}${SYSTEM}`) ?? "{}") as { volume: number; muted: boolean };
    assert.equal(saved.volume, 0.5);
    assert.equal(saved.muted, true);
  });

  it("takes the gain from the system's stored settings when the hello names it", () => {
    const storage = new MemoryStorage();
    storage.set(`${STORAGE_PREFIX}${SYSTEM}`, JSON.stringify({ volume: 0.3, muted: false }));
    const { socket, output } = rig(storage);
    socket().open();
    socket().frame(FRAME_KIND.hello, hello);
    assert.deepEqual(output.gains.at(-1), [0.3, false]);
  });

  it("keeps the picked list when a profile's merge gives it another id", async () => {
    const { store, socket } = rig(new MemoryStorage(), { token: async () => ({ token: "t", expiresInMs: null, subject: "user-1" }) });
    await settle();
    socket().open();
    socket().frame(FRAME_KIND.hello, hello);
    socket().frame(FRAME_KIND.event, { type: "signed_in", role: "listener" });
    socket().frame(FRAME_KIND.event, { type: "profile", version: 0, settings: null });
    store.act((now) => store.session.scanner.changeLibrary((library) => addList(library, "Mine").library, now));
    store.pick({ kind: "list", id: "#1" });
    const theirs = addList(emptyLibrary(), "Theirs").library;
    socket().frame(FRAME_KIND.event, { type: "profile", version: 1, settings: { version: 1, systems: { [SYSTEM]: { library: theirs } } } });
    assert.deepEqual(store.picked, { kind: "list", id: "#2" });
    assert.deepEqual(store.session.scanner.library.lists.map(({ id, name }) => [id, name]).toSorted(), [["#1", "Theirs"], ["#2", "Mine"]]);
    store.stop();
  });

  it("plays only once the output runs, and says why it could not start", async () => {
    const { store, output } = rig();
    assert.equal(store.session.audio.running, false);
    output.fail = new Error("no sound card");
    await store.startAudio();
    assert.equal(store.audioError, "no sound card");
    assert.equal(store.session.audio.running, false);
    output.fail = null;
    await store.startAudio();
    assert.equal(store.audioError, null);
    assert.equal(store.session.audio.running, true);
  });

  it("names what a replay plays until it ends", async () => {
    const { store, socket } = rig();
    await store.startAudio();
    socket().open();
    socket().frame(FRAME_KIND.hello, hello);
    socket().frame(FRAME_KIND.event, callStart(1, 4101));
    for (let sequence = 0; sequence < 5; sequence += 1) audio(socket(), 1, sequence);
    await settle();
    assert.equal(store.replayLast(), true);
    assert.equal(store.clipLabel, "the last 10 s of TG 4101");
    store.stopReplay();
    assert.equal(store.clipLabel, null);
    assert.equal(store.canReplay("nope"), false);
  });

  it("counts down to a reconnect, and retries at once when asked", () => {
    const { store, socket, clock, renders } = rig();
    const before = renders();
    socket().open();
    socket().serverClose();
    assert.equal(store.status.state, "waiting");
    assert.ok(store.retryAt !== null && store.retryAt > T0 + clock.now);
    assert.ok(renders() > before);
    const opened = store.status;
    store.retryNow();
    assert.equal(store.status.state, "connecting");
    assert.notDeepEqual(store.status, opened);
    assert.equal(store.retryAt, null);
  });

  it("keeps every active call's place when another one starts to play or ends, and through a reconnect", () => {
    const { store, socket, clock } = rig();
    const places = () => store.slots.slots.map((slot) => (slot.endedAt === null ? slot.call.id : "ended"));
    const end = (callId: number): Event => ({ type: "call_end", call_id: callId, reason: "terminator", frame_count: 1, timestamp_ms: T0 });
    socket().open();
    socket().frame(FRAME_KIND.hello, hello);
    for (const id of [1, 2, 3]) socket().frame(FRAME_KIND.event, callStart(id, 4100 + id));
    store.act((now) => store.session.scanner.listen(3, now));
    assert.deepEqual(places(), [1, 2, 3]);
    socket().frame(FRAME_KIND.event, end(1));
    assert.deepEqual(places(), ["ended", 2, 3]);
    clock.advance(ENDED_CARD_MS);
    socket().frame(FRAME_KIND.event, callStart(4, 4104));
    assert.deepEqual(places(), [4, 2, 3]);

    socket().serverClose();
    clock.advance(10 * ENDED_CARD_MS); // however long the outage, a lost connection ends no call
    assert.equal(store.connected, false);
    assert.deepEqual(places(), [4, 2, 3]);
    store.retryNow();
    socket().open();
    socket().frame(FRAME_KIND.hello, hello);
    // Call 3 ended meanwhile, so the replay leaves it out.
    for (const id of [2, 4]) socket().frame(FRAME_KIND.event, callStart(id, 4100 + id));
    assert.deepEqual(places(), [4, 2, "ended"]);
  });

  it("remembers which panels are collapsed", () => {
    const { store, storage, renders } = rig();
    const before = renders();
    store.setOpen("recent", false);
    assert.ok(renders() > before);
    assert.deepEqual(JSON.parse(storage.get(LAYOUT_KEY) ?? "null"), ["timing", "recent"]);
    const again = rig(storage).store.layout;
    assert.equal(again.isOpen("recent"), false);
    assert.equal(again.isOpen("lists"), true);
  });
});
