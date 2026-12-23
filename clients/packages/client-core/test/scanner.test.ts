// The scanner logic, ported test for test from crates/p25/web/test/scanner.test.mjs
// (#252), on trunker-wire's events. Tests added here are marked "(new)".
// Synthetic talkgroups and unit IDs only.

import assert from "node:assert/strict";
import { test } from "node:test";

import { WireError, decodeAudio, decodeFrame, encodeFrame, frameFromMessage, FRAME_KIND } from "@trunker/protocol";
import type { Event, SystemInfo, TalkgroupInfo } from "@trunker/protocol";

import {
  OTHER_DEPARTMENT,
  addList,
  reorderList,
  updateList,
  AudioStore,
  DEFAULT_DELAY_SECONDS,
  MemoryStorage,
  STORAGE_PREFIX,
  RECENT_LIMIT,
  Scanner,
  avoidExpiry,
  callTalkgroups,
  defaultSettings,
  formatDuration,
  formatMHz,
  helloSystem,
  investigateRequest,
  loadSettings,
  nextMorning,
  parseInvestigate,
  parseSettings,
  saveSettings,
} from "../src/index.ts";
import type { KeyValueStorage, ScannerCall } from "../src/index.ts";

const T0 = Date.UTC(2026, 0, 15, 12, 0, 0);

function entry(talkgroup: number, alpha_tag: string, category: string, tag: string): TalkgroupInfo {
  return { talkgroup, alpha_tag, description: "", tag, category, mode: "D" };
}

const TABLE: TalkgroupInfo[] = [
  entry(4101, "Sheriff Dispatch", "Sheriff", "Law Dispatch"),
  entry(4102, "Sheriff Tac 2", "Sheriff", "Law Tac"),
  entry(5201, "Fire Dispatch", "Fire", "Fire Dispatch"),
  entry(5205, "Fire Tac 5", "Fire", "Fire Tac"),
];

/** A scanner with the reply delay off, so a call's end moves on at once. */
function scanner(): Scanner {
  const s = new Scanner({ ...defaultSettings(), delaySeconds: 0 });
  s.setTalkgroups(TABLE);
  return s;
}

/** Turn Everything off and make scan lists, all on, by name and departments; returns their ids by name. */
function withLists(s: Scanner, lists: Record<string, string[]>): Record<string, string> {
  const ids: Record<string, string> = {};
  s.changeLibrary((library) => {
    let next = { ...library, everything: false };
    for (const [name, departments] of Object.entries(lists)) {
      const added = addList(next, name);
      ids[name] = added.id;
      next = updateList(added.library, added.id, { departments, enabled: true });
    }
    return next;
  }, T0);
  return ids;
}

function start(s: Scanner, callId: number, talkgroup: number, at: number, extra: Record<string, unknown> = {}): boolean {
  const event = {
    type: "call_start", call_id: callId, system: "Synthetic", talkgroup, source: 1000 + callId,
    frequency_hz: 851_012_500, slot: null, timestamp_ms: at, emergency: false, encrypted: false,
    priority: null, ...extra,
  };
  return s.handleEvent(event as Event, at);
}

function end(s: Scanner, callId: number, at: number): boolean {
  return s.handleEvent({ type: "call_end", call_id: callId, reason: "timeout", frame_count: 10, timestamp_ms: at }, at);
}

/** An event the scanner should tolerate though its type says otherwise. */
const loose = (value: unknown): Event => value as Event;

/** Active call `id`, which must exist. */
function call(s: Scanner, id: number): ScannerCall {
  const found = s.calls.get(id);
  assert.ok(found, `call ${id} is active`);
  return found;
}

test("nothing playing: the first playable call starts", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  assert.equal(s.currentId, 1);
});

test("selection order: emergency, then P1, then P2, then earliest start", () => {
  const s = scanner();
  s.setPriority(4101, 2, T0);
  s.setPriority(5205, 1, T0);
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 10);
  start(s, 3, 5205, T0 + 20);
  start(s, 4, 4102, T0 + 30, { emergency: true });
  assert.deepEqual(s.activeCalls().map((c) => c.id), [4, 3, 2, 1]);
  // Emergency preempted everything.
  assert.equal(s.currentId, 4);
  end(s, 4, T0 + 40);
  assert.equal(s.currentId, 3, "P1 next");
  end(s, 3, T0 + 50);
  assert.equal(s.currentId, 2, "then P2");
  end(s, 2, T0 + 60);
  assert.equal(s.currentId, 1, "then the rest");
});

test("earliest start wins among equals, regardless of arrival order", () => {
  const s = scanner();
  start(s, 1, 4101, T0 + 500);
  start(s, 2, 5201, T0 + 100);
  start(s, 3, 5205, T0 + 300);
  assert.equal(s.currentId, 1, "first arrival plays: no preemption among equals");
  end(s, 1, T0 + 600);
  assert.equal(s.currentId, 2);
});

test("P1 preempts a non-priority call; P2 does not", () => {
  const s = scanner();
  s.setPriority(4101, 1, T0);
  s.setPriority(4102, 2, T0);
  start(s, 1, 5201, T0);
  start(s, 2, 4102, T0 + 10);
  assert.equal(s.currentId, 1, "P2 waits");
  start(s, 3, 4101, T0 + 20);
  assert.equal(s.currentId, 3, "P1 preempts");
});

test("P1 does not preempt a P2 call or an emergency", () => {
  const s = scanner();
  s.setPriority(4101, 1, T0);
  s.setPriority(4102, 2, T0);
  start(s, 1, 4102, T0);
  start(s, 2, 4101, T0 + 10);
  assert.equal(s.currentId, 1);
  const e = scanner();
  e.setPriority(4101, 1, T0);
  start(e, 1, 5201, T0, { emergency: true });
  start(e, 2, 4101, T0 + 10);
  assert.equal(e.currentId, 1);
});

test("marking the waiting talkgroup P1 preempts at once", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 10);
  s.setPriority(4101, 1, T0 + 20);
  assert.equal(s.currentId, 2);
});

test("emergency shows an alert until acknowledged, even after the call ends", () => {
  const s = scanner();
  start(s, 1, 4102, T0, { emergency: true });
  assert.equal(s.alerts.size, 1);
  end(s, 1, T0 + 1000);
  assert.equal(s.alerts.size, 1);
  s.acknowledge();
  assert.equal(s.alerts.size, 0);
});

test("call_update turning on emergency raises the alert and preempts", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  start(s, 2, 4102, T0 + 10);
  assert.equal(s.currentId, 1);
  s.handleEvent({ type: "call_update", call_id: 2, emergency: true }, T0 + 20);
  assert.equal(s.currentId, 2);
  assert.equal(s.alerts.size, 1);
});

test("hold: new calls on the held talkgroup play, others do not", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  assert.ok(s.setMode("hold", T0 + 10));
  assert.equal(s.holdTalkgroup, 5201);
  start(s, 2, 4101, T0 + 20);
  end(s, 1, T0 + 30);
  assert.equal(s.currentId, null, "other talkgroup is not played while holding");
  start(s, 3, 5201, T0 + 40);
  assert.equal(s.currentId, 3);
  s.setMode("scan", T0 + 50);
  end(s, 3, T0 + 60);
  assert.equal(s.currentId, 2, "scan resumes");
});

test("hold ignores priority on other talkgroups", () => {
  const s = scanner();
  s.setPriority(4101, 1, T0);
  start(s, 1, 5201, T0);
  s.setMode("hold", T0);
  start(s, 2, 4101, T0 + 10);
  assert.equal(s.currentId, 1);
});

test("hold with nothing ever heard is refused", () => {
  const s = scanner();
  assert.equal(s.setMode("hold", T0), false);
  assert.equal(s.mode, "scan");
});

test("hold-busting: an emergency on another talkgroup plays, then hold resumes", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  s.setMode("hold", T0);
  start(s, 2, 4102, T0 + 10, { emergency: true });
  assert.equal(s.currentId, 2);
  assert.equal(s.mode, "hold");
  end(s, 2, T0 + 20);
  assert.equal(s.currentId, 1, "back on the held talkgroup");
});

test("continue: stops the call, skips its talkgroup for the window, then allows it", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 10);
  s.continueScan(T0 + 1000);
  assert.equal(s.currentId, 2);
  end(s, 2, T0 + 2000);
  start(s, 3, 5201, T0 + 3000);
  assert.equal(s.currentId, null, "talkgroup 5201 is inside its skip window; call 1 is dismissed");
  s.tick(T0 + 5999);
  assert.equal(s.currentId, null);
  s.tick(T0 + 6000);
  assert.equal(s.currentId, 3, "new call on 5201 plays after 5 s");
  assert.ok(s.calls.has(1));
  end(s, 3, T0 + 7000);
  assert.equal(s.currentId, null, "the continued call itself stays dismissed");
});

test("continue uses the configured window and leaves hold", () => {
  const s = scanner();
  s.setContinueSeconds(2);
  start(s, 1, 5201, T0);
  s.setMode("hold", T0);
  s.continueScan(T0);
  assert.equal(s.mode, "scan");
  assert.ok(s.isSkipped(5201, T0 + 1999));
  assert.ok(!s.isSkipped(5201, T0 + 2000));
  s.setContinueSeconds(500);
  assert.equal(s.settings.continueSeconds, 60);
  s.setContinueSeconds("x");
  assert.equal(s.settings.continueSeconds, 5);
});

test("avoid: stops the playing talkgroup and expires on its own", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 10);
  s.avoid(5201, "15m", T0 + 20);
  assert.equal(s.currentId, 2);
  assert.deepEqual(s.avoidedList(T0 + 20).map((a) => a.talkgroup), [5201]);
  end(s, 2, T0 + 30);
  assert.equal(s.currentId, null);
  assert.equal(s.tick(T0 + 20 + 15 * 60_000 - 1), false);
  assert.equal(s.currentId, null);
  assert.equal(s.tick(T0 + 20 + 15 * 60_000), true, "expiry reported so settings get saved");
  assert.deepEqual(s.avoidedList(T0 + 20 + 15 * 60_000), []);
  assert.equal(s.currentId, 1);
});

test("avoid always never expires; unavoid restores", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  s.avoid(5201, "always", T0);
  s.tick(T0 + 365 * 86_400_000);
  assert.equal(s.currentId, null);
  assert.deepEqual(s.avoidedList(T0).map((a) => a.expiresAt), [null]);
  s.unavoid(5201, T0);
  assert.equal(s.currentId, 1);
});

test("avoid choices compute their expiry", () => {
  assert.equal(avoidExpiry("15m", T0), T0 + 15 * 60_000);
  assert.equal(avoidExpiry("1h", T0), T0 + 3_600_000);
  assert.equal(avoidExpiry("4h", T0), T0 + 4 * 3_600_000);
  assert.equal(avoidExpiry("always", T0), null);
  assert.equal(avoidExpiry("tomorrow", T0), nextMorning(T0));
  assert.throws(() => avoidExpiry("forever", T0));
});

test("until tomorrow is the next 06:00 local", () => {
  const evening = new Date(2026, 5, 10, 22, 30).getTime();
  assert.equal(nextMorning(evening), new Date(2026, 5, 11, 6, 0).getTime());
  const night = new Date(2026, 5, 10, 2, 0).getTime();
  assert.equal(nextMorning(night), new Date(2026, 5, 10, 6, 0).getTime());
  const six = new Date(2026, 5, 10, 6, 0).getTime();
  assert.equal(nextMorning(six), new Date(2026, 5, 11, 6, 0).getTime());
});

test("encrypted calls are listed but never played, not even by Listen", () => {
  const s = scanner();
  s.setPriority(4101, 1, T0);
  start(s, 1, 4101, T0, { encrypted: true, emergency: true });
  assert.equal(s.currentId, null);
  assert.equal(s.activeCalls().length, 1);
  assert.equal(s.listen(1, T0), false);
  assert.equal(s.currentId, null);
});

test("a playing call that turns encrypted stops at once", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  assert.ok(s.listen(1, T0));
  s.handleEvent({ type: "call_update", call_id: 1, encrypted: true }, T0 + 10);
  assert.equal(s.currentId, null);
});

test("unticked scan lists are not played; Other holds unknown talkgroups", () => {
  const s = scanner();
  const fire = withLists(s, { Fire: ["Fire"], Unplaced: [OTHER_DEPARTMENT] });
  assert.equal(s.deptName(9999), OTHER_DEPARTMENT);
  s.setListEnabled(fire["Fire"]!, false, T0);
  start(s, 1, 5201, T0);
  assert.equal(s.currentId, null);
  start(s, 2, 9999, T0 + 10);
  assert.equal(s.currentId, 2);
  s.setListEnabled(fire["Unplaced"]!, false, T0 + 20);
  assert.equal(s.currentId, null, "unticking the playing list stops it");
  s.setListEnabled(fire["Fire"]!, true, T0 + 30);
  assert.equal(s.currentId, 1);
});

test("listen is a manual pick: it plays a call, resists P1, not emergency", () => {
  const s = scanner();
  s.setPriority(4101, 1, T0);
  start(s, 1, 5201, T0);
  start(s, 2, 5205, T0 + 10);
  assert.ok(s.listen(2, T0 + 20));
  assert.equal(s.currentId, 2);
  assert.equal(s.mode, "scan", "listen is not hold");
  start(s, 3, 4101, T0 + 30);
  assert.equal(s.currentId, 2);
  start(s, 4, 4102, T0 + 40, { emergency: true });
  assert.equal(s.currentId, 4);
});

test("listen while holding plays that call to its end, then the hold resumes", () => {
  const s = new Scanner({ ...defaultSettings(), delaySeconds: 2 });
  s.setTalkgroups(TABLE);
  start(s, 1, 5201, T0);
  s.setMode("hold", T0);
  start(s, 2, 4101, T0 + 10);
  s.listen(2, T0 + 20);
  assert.equal(s.currentId, 2);
  assert.ok(s.isVisiting());
  assert.equal(s.holdTalkgroup, 5201);
  end(s, 1, T0 + 30);
  start(s, 3, 5201, T0 + 40);
  assert.equal(s.currentId, 2, "the held talkgroup does not cut the picked call off");
  end(s, 2, T0 + 50);
  assert.equal(s.currentId, 3, "back to the hold at once, with no Delay on the picked talkgroup");
  assert.equal(s.isVisiting(), false);
  end(s, 3, T0 + 60);
  start(s, 4, 4101, T0 + 70);
  s.tick(T0 + 5000);
  assert.equal(s.currentId, null, "the picked talkgroup's next call is outside the hold again");
});

test("listen while holding: the hold's talkgroup stays the one Hold, Replay and Hold dept. mean", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  s.setMode("hold", T0);
  start(s, 2, 4101, T0 + 10);
  s.listen(2, T0 + 20);
  end(s, 1, T0 + 30);
  end(s, 2, T0 + 40);
  assert.equal(s.holdCandidate(), 5201);
  assert.equal(s.deptCandidate(), "Fire");
});

test("skip on a picked call returns to the hold; releasing the hold keeps the call", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  s.setMode("hold", T0);
  start(s, 2, 4101, T0 + 10);
  s.listen(2, T0 + 20);
  s.continueScan(T0 + 30);
  assert.equal(s.mode, "hold");
  assert.equal(s.currentId, 1);
  s.continueScan(T0 + 40);
  assert.equal(s.mode, "scan", "skip on the held talkgroup still ends the hold");

  const r = scanner();
  start(r, 1, 5201, T0);
  r.setMode("hold", T0);
  start(r, 2, 4101, T0 + 10);
  r.listen(2, T0 + 20);
  end(r, 1, T0 + 25);
  r.setMode("scan", T0 + 30);
  assert.equal(r.currentId, 2);
  end(r, 2, T0 + 40);
  assert.equal(r.holdCandidate(), 4101, "it played last");
});

test("reconnect rebuilds calls from the snapshot", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  s.resetCalls();
  assert.equal(s.calls.size, 0);
  assert.equal(s.currentId, null);
  start(s, 1, 5201, T0);
  assert.equal(s.currentId, 1);
});

test("unknown events, unknown fields and malformed frames are ignored", () => {
  const s = scanner();
  assert.equal(s.handleEvent(loose({ type: "site_status", call_id: 3 }), T0), false);
  assert.equal(s.handleEvent(loose({ type: "call_start" }), T0), false);
  assert.equal(s.handleEvent(loose(null), T0), false);
  assert.equal(s.handleEvent(loose({ type: "call_end", call_id: 77 }), T0), false);
  assert.ok(start(s, 1, 5201, T0, { future_field: { nested: true } }));
  assert.equal((call(s, 1) as Record<string, unknown>)["future_field"], undefined);
});

test("call_update sets the unit; recent keeps the last 50 newest first", () => {
  const s = scanner();
  start(s, 1, 5201, T0, { source: null });
  assert.equal(call(s, 1).source, null);
  s.handleEvent({ type: "call_update", call_id: 1, source: 1234 }, T0 + 10);
  assert.equal(call(s, 1).source, 1234);
  for (let id = 2; id < 2 + RECENT_LIMIT + 5; id += 1) start(s, id, 4101, T0);
  for (let id = 1; id < 2 + RECENT_LIMIT + 5; id += 1) end(s, id, T0 + 1000 + id);
  assert.equal(s.recent.length, RECENT_LIMIT);
  const newest = s.recent[0];
  assert.ok(newest);
  assert.equal(newest.id, RECENT_LIMIT + 6);
  assert.equal(s.duration(newest, T0 + 99_999), 1000 + RECENT_LIMIT + 6);
});

test("labels fall back to TG n", () => {
  const s = scanner();
  assert.equal(s.label(4101), "Sheriff Dispatch");
  assert.equal(s.label(7777), "TG 7777");
});

test("live duration follows the server clock", () => {
  const s = scanner();
  const skew = 3000; // server clock 3 s ahead of the page
  s.handleEvent(loose({ type: "call_start", call_id: 1, talkgroup: 5201, timestamp_ms: T0 + skew }), T0);
  assert.equal(s.duration(call(s, 1), T0 + 4000), 4000);
});

test("settings parse tolerates garbage and round-trips", () => {
  assert.deepEqual(parseSettings("not json"), defaultSettings());
  assert.deepEqual(parseSettings("null"), defaultSettings());
  const s = scanner();
  s.setPriority(4101, 1, T0);
  s.avoid(5201, "always", T0);
  s.avoid(5205, "1h", T0);
  s.settings.disabledLists = ["Fire"];
  s.setContinueSeconds(8);
  const back = parseSettings(JSON.stringify(s.settings));
  assert.deepEqual(back, s.settings);
  const odd = parseSettings(JSON.stringify({ priorities: { 1: 7 }, avoids: { 2: "x" }, volume: 4 }));
  assert.deepEqual(odd.priorities, {});
  assert.deepEqual(odd.avoids, {});
  assert.equal(odd.volume, 1);
});

test("formatting", () => {
  assert.equal(formatMHz(851_012_500), "851.0125");
  assert.equal(formatDuration(0), "0:00");
  assert.equal(formatDuration(65_400), "1:05");
  assert.equal(formatDuration(3_725_000), "1:02:05");
});

/** A one-sample block holding `n`: enough to tell blocks apart. */
const block = (n: number): Float32Array => Float32Array.of(n);
const values = (blocks: Float32Array[]): number[] => blocks.map((b) => b[0] ?? Number.NaN);

test("audio store drops the oldest blocks past its cap and replays by talkgroup", () => {
  const store = new AudioStore(5);
  store.add("1", 5201, block(1));
  store.add("1", 5201, block(2));
  store.add("2", 4101, block(3));
  store.add("3", 5201, block(4));
  store.add("3", 5201, block(5));
  store.add("3", 5201, block(6));
  assert.equal(store.total, 5);
  assert.deepEqual(values(store.forCall("1")), [2]);
  store.add("2", 4101, block(7));
  assert.ok(!store.has("1"));
  assert.deepEqual(values(store.lastOfTalkgroup(5201, 2)), [5, 6]);
  assert.deepEqual(values(store.lastOfTalkgroup(5201, 10)), [4, 5, 6]);
  assert.deepEqual(values(store.forCall("2")), [3, 7]);
});

// ---------- reconnects ----------

/** Route one decoded block the way the session does: only for a known clear call. */
function deliver(s: Scanner, store: AudioStore, callId: number, value: number): boolean {
  const found = s.audioCall(callId);
  if (found) store.add(found.key, found.talkgroup, block(value));
  return found !== null;
}

test("a decoder restart reusing a call id does not merge audio or Recent rows", () => {
  const s = scanner();
  const store = new AudioStore();
  start(s, 1, 4101, T0);
  deliver(s, store, 1, 11);
  end(s, 1, T0 + 1000);
  // The decoder restarts: call ids begin at 1 again.
  s.resetCalls();
  start(s, 1, 5201, T0 + 60_000);
  deliver(s, store, 1, 22);
  end(s, 1, T0 + 61_000);

  const [newer, older] = s.recent;
  assert.ok(newer && older);
  assert.notEqual(newer.key, older.key);
  assert.equal(newer.talkgroup, 5201);
  assert.deepEqual(values(store.forCall(newer.key)), [22]);
  assert.deepEqual(values(store.forCall(older.key)), [11]);
  assert.deepEqual(values(store.lastOfTalkgroup(4101, 10)), [11]);
  assert.deepEqual(values(store.lastOfTalkgroup(5201, 10)), [22]);
});

test("a reconnect to the same decoder keeps a call in progress as one call", () => {
  const s = scanner();
  const store = new AudioStore();
  start(s, 1, 4101, T0);
  deliver(s, store, 1, 11);
  const { key } = call(s, 1);
  s.resetCalls();
  start(s, 1, 4101, T0); // the reconnect replays the original start
  deliver(s, store, 1, 12);
  assert.equal(call(s, 1).key, key);
  assert.deepEqual(values(store.forCall(key)), [11, 12]);
});

test("an acknowledged emergency is not raised again by a reconnect snapshot", () => {
  const s = scanner();
  start(s, 1, 4102, T0, { emergency: true });
  s.acknowledge();
  s.resetCalls();
  start(s, 1, 4102, T0, { emergency: true });
  assert.equal(s.alerts.size, 0);
  start(s, 2, 5201, T0 + 10, { emergency: true });
  assert.equal(s.alerts.size, 1, "a new emergency still raises it");
});

// ---------- audio frames ----------

/** A trunker-wire audio frame: call id bytes (u64 BE), sequence (u32 BE), then the Opus packet. */
function audioFrame(idBytes: number[], sequence: number, packet: number[]): Uint8Array {
  const payload = new Uint8Array(12 + packet.length);
  payload.set(idBytes, 0);
  new DataView(payload.buffer).setUint32(8, sequence);
  payload.set(packet, 12);
  return encodeFrame(FRAME_KIND.audio, payload);
}

test("audio frame layout matches the server: big-endian id and sequence, then the Opus packet", () => {
  // Web protocol v1 sent little-endian PCM; trunker-wire sends one Opus
  // packet per frame after a big-endian header (crates/wire/src/message.rs).
  const bytes = audioFrame([0, 1, 2, 3, 4, 5, 6, 7], 0x0a0b0c0d, [0xfe, 0xff]);
  assert.deepEqual([...bytes.subarray(13, 17)], [0x0a, 0x0b, 0x0c, 0x0d]);
  const message = decodeFrame(frameFromMessage(bytes));
  assert.equal(message.kind, "audio");
  if (message.kind !== "audio") return;
  assert.equal(message.audio.call_id, 0x0001020304050607);
  assert.equal(message.audio.sequence, 0x0a0b0c0d);
  assert.deepEqual([...message.audio.data], [0xfe, 0xff]);
});

test("malformed audio frames are rejected", () => {
  const code = (payload: Uint8Array): string | null => {
    try {
      decodeAudio(payload);
      return null;
    } catch (error) {
      return error instanceof WireError ? error.code : String(error);
    }
  };
  assert.equal(code(new Uint8Array(11)), "audio_too_short", "shorter than the header");
  const payload = (idBytes: number[]): Uint8Array => audioFrame(idBytes, 0, [0]).subarray(5);
  assert.equal(code(payload([1, 2, 3, 4, 5, 6, 7, 8])), "call_id_too_large", "beyond 2^53");
  assert.equal(code(payload([0, 0x20, 0, 0, 0, 0, 0, 0])), "call_id_too_large", "2^53");
  assert.equal(decodeAudio(payload([0, 0x1f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])).call_id, Number.MAX_SAFE_INTEGER);
  // A text message, or a frame that will not decode, closes the connection
  // (test/connection.test.ts) where v1 skipped the message.
});

test("audio is routed only to known clear calls", () => {
  const s = scanner();
  assert.equal(s.audioCall(1), null, "unknown call");
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0, { encrypted: true });
  assert.equal(s.audioCall(1)?.talkgroup, 5201);
  assert.equal(s.audioCall(2), null, "encrypted call");
  s.handleEvent({ type: "call_update", call_id: 1, encrypted: true }, T0 + 10);
  assert.equal(s.audioCall(1), null, "call turned encrypted");
  s.handleEvent({ type: "call_update", call_id: 1, encrypted: false }, T0 + 20);
  assert.equal(s.audioCall(1)?.talkgroup, 5201, "call proved clear again");
});

/** A scanner with the default reply delay. */
function delayed(): Scanner {
  const s = new Scanner(defaultSettings());
  s.setTalkgroups(TABLE);
  return s;
}

test("delay defaults to 2 s and parses within 0-30", () => {
  assert.equal(DEFAULT_DELAY_SECONDS, 2);
  assert.equal(defaultSettings().delaySeconds, 2);
  assert.equal(parseSettings('{"delaySeconds": 99}').delaySeconds, 30);
  assert.equal(parseSettings('{"delaySeconds": -4}').delaySeconds, 0);
  assert.equal(parseSettings('{"delaySeconds": "x"}').delaySeconds, 2);
});

test("delay: after a call ends the scanner waits for a reply on its talkgroup", () => {
  const s = delayed();
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 100);
  end(s, 1, T0 + 1000);
  assert.equal(s.currentId, null, "other calls wait during the delay");
  assert.deepEqual(s.waiting(T0 + 1000)?.talkgroups, [5201]);
  start(s, 3, 5201, T0 + 2500);
  assert.equal(s.currentId, 3, "the reply plays");
  assert.equal(s.waiting(T0 + 2500), null);
});

test("delay runs out, then the scanner moves on", () => {
  const s = delayed();
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 100);
  end(s, 1, T0 + 1000);
  s.tick(T0 + 2999);
  assert.equal(s.currentId, null);
  s.tick(T0 + 3000);
  assert.equal(s.currentId, 2);
});

test("during the delay an emergency or a P1 talkgroup cuts in; P2 waits", () => {
  const s = delayed();
  s.setPriority(4102, 2, T0);
  s.setPriority(4101, 1, T0);
  start(s, 1, 5201, T0);
  end(s, 1, T0 + 1000);
  start(s, 2, 4102, T0 + 1100);
  assert.equal(s.currentId, null, "P2 waits");
  start(s, 3, 4101, T0 + 1200);
  assert.equal(s.currentId, 3, "P1 cuts in");

  const e = delayed();
  start(e, 1, 5201, T0);
  end(e, 1, T0 + 1000);
  start(e, 2, 4102, T0 + 1100, { emergency: true });
  assert.equal(e.currentId, 2, "emergency cuts in");
});

test("continue during the delay ends it and skips that talkgroup", () => {
  const s = delayed();
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 100);
  end(s, 1, T0 + 1000);
  s.continueScan(T0 + 1200);
  assert.equal(s.currentId, 2);
  assert.ok(s.isSkipped(5201, T0 + 1300));
});

test("delay 0 is off; avoiding the waiting talkgroup ends the delay", () => {
  const s = delayed();
  s.setDelaySeconds(0, T0);
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 100);
  end(s, 1, T0 + 1000);
  assert.equal(s.currentId, 2);

  const a = delayed();
  start(a, 1, 5201, T0);
  start(a, 2, 4101, T0 + 100);
  end(a, 1, T0 + 1000);
  a.avoid(5201, "15m", T0 + 1100);
  assert.equal(a.currentId, 2);
});

test("a reconnect clears the delay; a call that never played starts none", () => {
  const s = delayed();
  start(s, 1, 5201, T0);
  end(s, 1, T0 + 1000);
  s.resetCalls();
  assert.equal(s.waiting(T0 + 1100), null);

  const n = delayed();
  start(n, 1, 5201, T0);
  start(n, 2, 4101, T0 + 100);
  end(n, 2, T0 + 500);
  assert.equal(n.currentId, 1, "only the playing call starts a delay");
});

test("during the delay after an emergency, a new emergency still cuts in", () => {
  const s = delayed();
  start(s, 1, 5201, T0, { emergency: true });
  end(s, 1, T0 + 1000);
  start(s, 2, 4101, T0 + 1100, { emergency: true });
  assert.equal(s.currentId, 2);
});

test("waiting() has no side effects; reselect ends the delay", () => {
  const s = delayed();
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 100);
  end(s, 1, T0 + 1000);
  assert.equal(s.waiting(T0 + 5000), null, "expired");
  assert.notEqual(s.wait, null, "but not cleared by asking");
  s.tick(T0 + 5000);
  assert.equal(s.wait, null);
  assert.equal(s.currentId, 2);
});

test("an emptied delay field keeps the setting; Listen during a delay plays at once", () => {
  const s = delayed();
  s.setDelaySeconds("", T0);
  assert.equal(s.settings.delaySeconds, 2);
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 100);
  end(s, 1, T0 + 1000);
  s.listen(2, T0 + 1100);
  assert.equal(s.currentId, 2);
  assert.equal(s.waiting(T0 + 1100), null);
});

test("hold dept.: every talkgroup in the department plays, others do not", () => {
  const s = scanner();
  start(s, 1, 5201, T0); // Fire Dispatch
  assert.ok(s.setMode("dept", T0 + 10));
  assert.equal(s.mode, "dept");
  assert.equal(s.holdDept, "Fire");
  start(s, 2, 4101, T0 + 20); // Sheriff
  start(s, 3, 5205, T0 + 30); // Fire Tac 5
  end(s, 1, T0 + 40);
  assert.equal(s.currentId, 3, "the tac channel in the same department plays, the sheriff does not");
  end(s, 3, T0 + 50);
  assert.equal(s.currentId, null);
  s.setMode("scan", T0 + 60);
  assert.equal(s.currentId, 2, "scan resumes");
  assert.equal(s.holdDept, null);
});

test("hold dept.: refused with nothing heard or for a talkgroup with no category", () => {
  const s = scanner();
  assert.equal(s.setMode("dept", T0), false);
  start(s, 1, 9999, T0);
  assert.equal(s.deptCandidate(), null);
  assert.equal(s.setMode("dept", T0), false);
  assert.equal(s.mode, "scan");
});

test("hold dept.: an emergency elsewhere busts it, then the hold resumes", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  s.setMode("dept", T0);
  start(s, 2, 4102, T0 + 10, { emergency: true });
  assert.equal(s.currentId, 2);
  assert.equal(s.mode, "dept");
  end(s, 2, T0 + 20);
  assert.equal(s.currentId, 1);
});

test("hold dept.: Continue skips the talkgroup but keeps the department hold", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  s.setMode("dept", T0);
  start(s, 2, 4101, T0 + 10);
  start(s, 3, 5205, T0 + 20);
  s.continueScan(T0 + 30);
  assert.equal(s.mode, "dept");
  assert.equal(s.currentId, 3, "next in the department, not the sheriff");
  assert.ok(s.isSkipped(5201, T0 + 31));
});

test("hold dept.: switching between Hold and Hold dept. swaps the hold", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  s.setMode("dept", T0);
  s.setMode("hold", T0 + 1);
  assert.equal(s.mode, "hold");
  assert.equal(s.holdDept, null);
  assert.equal(s.holdTalkgroup, 5201);
  s.setMode("dept", T0 + 2);
  assert.equal(s.holdTalkgroup, null);
  assert.equal(s.holdDept, "Fire");
});

test("hold dept.: listen outside the department returns to it; inside it, the reply delay applies", () => {
  const s = new Scanner({ ...defaultSettings(), delaySeconds: 2 });
  s.setTalkgroups(TABLE);
  start(s, 1, 5201, T0);
  s.setMode("dept", T0);
  start(s, 2, 4101, T0 + 10);
  s.listen(2, T0 + 20);
  assert.equal(s.currentId, 2);
  assert.equal(s.holdDept, "Fire");
  start(s, 3, 4102, T0 + 30);
  end(s, 2, T0 + 40);
  assert.equal(s.currentId, 1, "back to fire, not another sheriff talkgroup");
  start(s, 4, 5205, T0 + 50);
  s.listen(4, T0 + 60);
  assert.equal(s.isVisiting(), false, "the same department");
  end(s, 4, T0 + 70);
  assert.equal(s.currentId, null, "delay waits on 5205");
  s.tick(T0 + 2070);
  assert.equal(s.currentId, 1);
});

// ---------- supergroup patches (#174) ----------

// A synthetic patch: supergroup 4102 (Sheriff Tac 2, Sheriff) with member
// 5205 (Fire Tac 5, Fire). As on SRRCS, the supergroup is one of the members.
const SUPERGROUP = 4102;
const MEMBERS = [4102, 5205];

/** A call granted on the supergroup while the patch is active. */
function patched(s: Scanner, callId: number, at: number, extra: Record<string, unknown> = {}): boolean {
  return start(s, callId, SUPERGROUP, at, { patched_talkgroups: MEMBERS, ...extra });
}

test("patch: a call's talkgroups are its supergroup, then the other members", () => {
  assert.deepEqual(callTalkgroups(4102, [4102, 5205]), [4102, 5205]);
  assert.deepEqual(callTalkgroups(5205, [4102, 5205]), [5205, 4102], "the granted talkgroup first");
  assert.deepEqual(callTalkgroups(4102, undefined), [4102], "unpatched, or an older server");
  assert.deepEqual(callTalkgroups(4102, []), [4102]);
  assert.deepEqual(callTalkgroups(4013, [4013]), [4013], "a one-member patch is a plain call");
  assert.deepEqual(callTalkgroups(4102, [5205, "x", -1, 5205, null]), [4102, 5205], "junk and repeats dropped");
  assert.deepEqual(callTalkgroups(4102, "nope"), [4102]);
  const s = scanner();
  patched(s, 1, T0);
  start(s, 2, 4101, T0);
  assert.deepEqual(call(s, 1).talkgroups, [4102, 5205]);
  assert.deepEqual(call(s, 2).talkgroups, [4101]);
  assert.equal(call(s, 1).talkgroup, SUPERGROUP, "the call keeps its own talkgroup");
});

test("patch: the label names the supergroup, then the members, falling back to IDs", () => {
  const s = scanner();
  assert.equal(s.callLabel([4102, 5205]), "Sheriff Tac 2 + Fire Tac 5");
  assert.equal(s.callLabel([4101]), "Sheriff Dispatch", "an unpatched call is labelled as before");
  assert.equal(s.callLabel([7001, 7002]), "TG 7001 + TG 7002");
  assert.equal(s.callDetail([4102, 7002]), "Sheriff Tac 2 (TG 4102) + TG 7002 (TG 7002)");
  assert.equal(s.callDetail([4101]), "Sheriff Dispatch (TG 4101)");
});

test("patch: hold on a member plays the supergroup call, not other talkgroups", () => {
  const s = scanner();
  start(s, 1, 5205, T0);
  s.setMode("hold", T0 + 10);
  assert.equal(s.holdTalkgroup, 5205);
  end(s, 1, T0 + 20);
  start(s, 2, SUPERGROUP, T0 + 30);
  assert.equal(s.currentId, null, "the supergroup unpatched is another talkgroup");
  patched(s, 3, T0 + 40);
  assert.equal(s.currentId, 3, "the patched call carries the held member");
});

test("patch: hold on the supergroup keeps playing its patched calls", () => {
  const s = scanner();
  patched(s, 1, T0);
  s.setMode("hold", T0);
  assert.equal(s.holdTalkgroup, SUPERGROUP);
  end(s, 1, T0 + 10);
  patched(s, 2, T0 + 20);
  assert.equal(s.currentId, 2);
});

test("patch: hold dept. plays a patched call when any of its talkgroups is in the department", () => {
  const s = scanner();
  start(s, 1, 5201, T0); // Fire Dispatch
  s.setMode("dept", T0);
  end(s, 1, T0 + 10);
  start(s, 2, SUPERGROUP, T0 + 20);
  assert.equal(s.currentId, null, "Sheriff Tac 2 alone is not Fire");
  patched(s, 3, T0 + 30);
  assert.equal(s.currentId, 3, "patched with Fire Tac 5");
});

test("patch: Hold dept. takes the department of the first member that has one", () => {
  const s = scanner();
  start(s, 1, 7001, T0, { patched_talkgroups: [7001, 5201] }); // no category, then Fire
  assert.equal(s.deptCandidate(), "Fire");
  assert.ok(s.setMode("dept", T0));
  assert.equal(s.holdDept, "Fire");
  end(s, 1, T0 + 10);
  assert.equal(s.deptCandidate(), "Fire", "from the call that played last");
  start(s, 2, 4101, T0 + 20);
  s.listen(2, T0 + 30);
  assert.ok(s.isVisiting());
  start(s, 3, 7001, T0 + 40, { patched_talkgroups: [7001, 5205] });
  s.listen(3, T0 + 50);
  assert.equal(s.isVisiting(), false, "a patched call with a member in the department is inside the hold");
});

test("patch: avoiding any of its talkgroups keeps a patched call silent", () => {
  const s = scanner();
  s.avoid(5205, "always", T0);
  patched(s, 1, T0);
  assert.equal(s.currentId, null, "a member's avoid stops the patched call");
  start(s, 2, 4101, T0 + 10);
  assert.equal(s.currentId, 2);

  const g = scanner();
  patched(g, 1, T0);
  assert.equal(g.currentId, 1);
  g.avoid(SUPERGROUP, "always", T0);
  assert.equal(g.currentId, null, "avoiding the supergroup stops it");
  start(g, 2, 5205, T0 + 10);
  assert.equal(g.currentId, 2, "the member's own calls still play");
});

test("patch: Avoid on a patched call avoids its supergroup and stops it, even after Listen", () => {
  const s = scanner();
  patched(s, 1, T0);
  start(s, 2, 4101, T0 + 10);
  s.listen(1, T0 + 20);
  const playing = s.current();
  assert.ok(playing);
  s.avoid(playing.talkgroup, "1h", T0 + 30);
  assert.deepEqual(s.avoidedList(T0 + 30).map((a) => a.talkgroup), [SUPERGROUP]);
  assert.equal(s.currentId, 2);
  patched(s, 3, T0 + 40);
  start(s, 4, 5205, T0 + 50);
  end(s, 2, T0 + 60);
  assert.equal(s.currentId, 4, "the member's own calls still play");
});

test("patch: an unticked list skips the call only when every talkgroup's list is unticked", () => {
  const s = scanner();
  const ids = withLists(s, { Sheriff: ["Sheriff"], Fire: ["Fire"] });
  s.setListEnabled(ids["Sheriff"]!, false, T0);
  patched(s, 1, T0);
  assert.equal(s.currentId, 1, "Fire is ticked");
  s.setListEnabled(ids["Fire"]!, false, T0 + 10);
  assert.equal(s.currentId, null);
});

test("patch: a member's priority applies to the patched call", () => {
  const s = scanner();
  s.setPriority(5205, 1, T0);
  start(s, 1, 4101, T0);
  patched(s, 2, T0 + 10);
  assert.equal(s.currentId, 2, "P1 on a member preempts a non-priority call");
  assert.equal(s.rank(call(s, 2)), 1);
  start(s, 3, SUPERGROUP, T0 + 20);
  assert.equal(s.rank(call(s, 3)), 3, "the supergroup alone has no priority");
});

test("patch: the best priority among the talkgroups counts, for preempting and being preempted", () => {
  const s = scanner();
  s.setPriority(SUPERGROUP, 2, T0);
  s.setPriority(5205, 1, T0);
  assert.equal(s.callPriority(MEMBERS), 1);
  assert.equal(s.callPriority([4101]), 0);
  s.setPriority(5205, 0, T0);
  assert.equal(s.callPriority(MEMBERS), 2);

  const p = scanner();
  p.setPriority(5205, 2, T0);
  p.setPriority(4101, 1, T0);
  patched(p, 1, T0);
  start(p, 2, 4101, T0 + 10);
  assert.equal(p.currentId, 1, "P1 does not preempt a call with a P2 member");
});

test("patch: emergency alerts unless one of its talkgroups is avoided; it busts a hold as before", () => {
  const s = scanner();
  patched(s, 1, T0, { emergency: true });
  assert.equal(s.alerts.size, 1);
  assert.deepEqual(s.alerts.get(call(s, 1).key)?.talkgroups, MEMBERS);
  const m = scanner();
  m.avoid(5205, "always", T0);
  patched(m, 1, T0, { emergency: true });
  assert.equal(m.alerts.size, 0, "a member's avoid silences the patched emergency");
  assert.equal(m.currentId, null);
  const a = scanner();
  a.avoid(SUPERGROUP, "always", T0);
  patched(a, 1, T0, { emergency: true });
  assert.equal(a.alerts.size, 0);
  assert.equal(a.currentId, null);

  const h = scanner();
  start(h, 1, 5201, T0);
  h.setMode("hold", T0);
  patched(h, 2, T0 + 10, { emergency: true });
  assert.equal(h.currentId, 2);
});

test("patch: Continue skips every talkgroup of the patched call", () => {
  const s = scanner();
  patched(s, 1, T0);
  s.continueScan(T0 + 100);
  assert.ok(s.isSkipped(SUPERGROUP, T0 + 200));
  assert.ok(s.isSkipped(5205, T0 + 200));
  patched(s, 2, T0 + 300);
  assert.equal(s.currentId, null, "the next transmission of the patch is skipped");
  s.tick(T0 + 5100);
  assert.equal(s.currentId, 2);
});

test("patch: during the delay a reply on any of the call's talkgroups plays", () => {
  const s = delayed();
  patched(s, 1, T0);
  start(s, 2, 4101, T0 + 100);
  end(s, 1, T0 + 1000);
  assert.deepEqual(s.waiting(T0 + 1000)?.talkgroups, MEMBERS);
  start(s, 3, 5205, T0 + 1500); // the patch has ended; the member replies on its own
  assert.equal(s.currentId, 3);

  const u = delayed();
  start(u, 1, 5205, T0);
  start(u, 2, 4101, T0 + 100);
  end(u, 1, T0 + 1000);
  patched(u, 3, T0 + 1500);
  assert.equal(u.currentId, 3, "a patched call carrying the waited-on talkgroup is a reply");
});

test("patch: avoiding any of its talkgroups ends the delay", () => {
  const s = delayed();
  patched(s, 1, T0);
  start(s, 2, 4101, T0 + 100);
  end(s, 1, T0 + 1000);
  assert.notEqual(s.waiting(T0 + 1000), null);
  s.avoid(5205, "15m", T0 + 1100);
  assert.equal(s.currentId, 2, "avoiding a member ends the delay");
});

test("patch: patch events are ignored; Recent keeps the call's talkgroups", () => {
  const s = scanner();
  const event = { system: "Synthetic", supergroup: SUPERGROUP, members: MEMBERS, timestamp_ms: T0 };
  assert.equal(s.handleEvent({ type: "patch_started", ...event }, T0), false);
  assert.equal(s.handleEvent({ type: "patch_ended", ...event }, T0), false);
  assert.equal(s.calls.size, 0);
  patched(s, 1, T0);
  end(s, 1, T0 + 1000);
  assert.deepEqual(s.recent[0]?.talkgroups, MEMBERS);
});

test("clear-the-air events are ignored; the beep calls play as calls", () => {
  const s = scanner();
  const event = { system: "Synthetic", talkgroup: 4101, timestamp_ms: T0 };
  assert.equal(s.handleEvent({ type: "clear_the_air_started", ...event, beeps: 1 }, T0), false);
  assert.equal(s.handleEvent({ type: "clear_the_air_ended", ...event, beeps: 3 }, T0), false);
  assert.equal(s.calls.size, 0);
  assert.ok(start(s, 1, 4101, T0));
  assert.equal(s.currentId, 1);
});

const BUFFERED: SystemInfo = { name: "Synthetic", investigate: { window_s: 120 } };

test("investigate: the hello turns the feature on only when the server says so", () => {
  const s = scanner();
  assert.equal(s.investigateAvailable(), false, "off before any hello");
  s.setInvestigate(BUFFERED);
  assert.equal(s.investigateAvailable(), true);
  assert.deepEqual(s.investigate, { enabled: true, windowSeconds: 120 });
  s.setInvestigate(null);
  assert.equal(s.investigateAvailable(), false, "off while disconnected");
  const systems: unknown[] = [
    { name: "Synthetic" },
    { name: "Synthetic", investigate: { window_s: 0 } },
    { name: "Synthetic", investigate: { window_s: -120 } },
    { name: "Synthetic", investigate: { window_s: 1.5 } },
    { name: "Synthetic", investigate: { window_s: "120" } },
    { name: "Synthetic", investigate: null },
    null,
  ];
  for (const system of systems) {
    assert.deepEqual(parseInvestigate(system as SystemInfo), { enabled: false, windowSeconds: 0 }, JSON.stringify(system));
  }
});

test("investigate: a request is built only when the server can save", () => {
  const on = parseInvestigate({ name: "Synthetic", investigate: { window_s: 60 } });
  assert.deepEqual(investigateRequest(on, 7), { type: "investigate", call_id: 7 });
  assert.equal(investigateRequest(parseInvestigate({ name: "Synthetic" }), 7), null);
  assert.equal(investigateRequest(on, -1), null);
  assert.equal(investigateRequest(on, "7"), null);
});

test("investigate: a call is asked for once; a refusal can be retried", () => {
  const s = scanner();
  start(s, 1, 5201, T0);
  const asked = call(s, 1);
  assert.equal(s.canInvestigate(asked), false, "buffer off before the hello");
  assert.equal(s.askInvestigate(asked), null);
  s.setInvestigate(BUFFERED);
  assert.equal(s.canInvestigate(asked), true);
  assert.deepEqual(s.askInvestigate(asked), { type: "investigate", call_id: 1 });
  assert.deepEqual(s.investigation(1), { state: "asking", reason: null });
  assert.equal(s.askInvestigate(asked), null, "no second request while asking");
  assert.equal(s.handleInvestigateReply({ call_id: 1, accepted: false, reason: "busy" }), true);
  assert.deepEqual(s.investigation(1), { state: "refused", reason: "busy" });
  assert.notEqual(s.askInvestigate(asked), null, "a refused save can be asked for again");
  s.handleInvestigateReply({ call_id: 1, accepted: true, bundle: "b" });
  assert.deepEqual(s.investigation(1), { state: "saved", reason: null });
  assert.equal(s.canInvestigate(asked), false, "saved once is enough");
});

test("investigate: encrypted calls, stray replies and reconnects", () => {
  const s = scanner();
  s.setInvestigate(BUFFERED);
  start(s, 1, 5201, T0, { encrypted: true });
  assert.equal(s.canInvestigate(call(s, 1)), false, "encrypted calls are never saved");
  assert.equal(s.canInvestigate(null), false);
  assert.equal(s.handleInvestigateReply({ call_id: 9, accepted: true }), false, "a reply to nothing asked for is ignored");
  start(s, 2, 5202, T0);
  s.askInvestigate(call(s, 2));
  s.setInvestigate(null);
  assert.equal(s.investigation(2), null, "a disconnect forgets the saves asked for");
  assert.equal(s.canInvestigate(call(s, 2)), false, "and the buffer is off until the next hello");
});

// ---------- trunker-wire inputs (new) ----------

test("(new) the hello's systems: the named one, else the first; none from an older server", () => {
  const hello = { protocol: "trunker", version: 1, audio: { codec: "opus", sample_rate: 8000, channels: 1, frame_ms: 20 } };
  const two = { ...hello, systems: [{ name: "Alpha" }, BUFFERED] };
  assert.equal(helloSystem(two)?.name, "Alpha");
  assert.equal(helloSystem(two, "Synthetic"), BUFFERED);
  assert.equal(helloSystem(two, "Other"), null);
  assert.equal(helloSystem(hello), null);
  assert.equal(helloSystem({ ...hello, systems: [] }), null);
});

test("(new) talkgroup parts: part 0 starts a new table, later parts add to it", () => {
  const s = new Scanner();
  const part = (index: number, parts: number, talkgroups: TalkgroupInfo[]) =>
    ({ system: "Synthetic", part: index, parts, talkgroups });
  s.addTalkgroups(part(0, 2, TABLE.slice(0, 2)));
  assert.deepEqual([...s.talkgroups.keys()], [4101, 4102]);
  assert.equal(s.libraryReady, false, "a partial table makes no library");
  s.addTalkgroups(part(1, 2, TABLE.slice(2)));
  assert.deepEqual([...s.talkgroups.keys()], [4101, 4102, 5201, 5205]);
  assert.equal(s.label(5205), "Fire Tac 5");
  assert.deepEqual(s.library.departments.map((department) => department.name), ["Fire", "Sheriff"]);
  s.addTalkgroups(part(0, 1, [entry(6001, "Public Works", "City", "Public Works")]));
  assert.deepEqual([...s.talkgroups.keys()], [6001], "a new part 0 replaces the table");
});

test("(new) empty table fields fall back as missing ones did", () => {
  const s = new Scanner();
  s.setTalkgroups([entry(4101, "  ", "", "")]);
  assert.equal(s.label(4101), "TG 4101");
  assert.equal(s.deptOf(4101), null);
});

test("(new) settings are stored per system under the vanilla page's key", () => {
  const storage = new MemoryStorage();
  const settings = { ...defaultSettings(), priorities: { 4101: 1 as const }, muted: true };
  assert.equal(saveSettings(storage, "Synthetic", settings), true);
  assert.equal(storage.get(`${STORAGE_PREFIX}Synthetic`), JSON.stringify(settings));
  assert.equal(STORAGE_PREFIX, "trunker.scanner.v1.");
  assert.deepEqual(loadSettings(storage, "Synthetic"), settings);
  assert.deepEqual(loadSettings(storage, "Other"), defaultSettings(), "another system starts from defaults");
  assert.deepEqual(loadSettings(storage, null), defaultSettings());
});

test("(new) blocked storage: defaults, and settings last for the visit", () => {
  const blocked: KeyValueStorage = {
    get: () => {
      throw new Error("blocked");
    },
    set: () => {
      throw new Error("full");
    },
    remove: () => {
      throw new Error("blocked");
    },
  };
  assert.deepEqual(loadSettings(blocked, "Synthetic"), defaultSettings());
  assert.equal(saveSettings(blocked, "Synthetic", defaultSettings()), false);
});

test("(new) waiting calls play in the scan lists' order, after priority, and cut nothing off", () => {
  const s = scanner();
  const ids = withLists(s, { Near: ["Sheriff"], Far: ["Fire"] });
  start(s, 1, 5201, T0);
  start(s, 2, 5205, T0 + 10);
  start(s, 3, 4101, T0 + 20);
  assert.equal(s.currentId, 1, "the nearer list does not cut into a playing call");
  end(s, 1, T0 + 30);
  assert.equal(s.currentId, 3, "it plays next, though the other call is older");
  s.setPriority(5205, 2, T0);
  assert.deepEqual(s.activeCalls().map((c) => c.id), [2, 3], "a priority goes before the lists' order");
  s.setPriority(5205, 0, T0);
  s.changeLibrary((library) => reorderList(library, ids["Far"]!, -1), T0);
  assert.deepEqual(s.activeCalls().map((c) => c.id), [2, 3], "moving a list up counts at once");
  s.setListEnabled(ids["Far"]!, false, T0);
  assert.deepEqual(s.activeCalls().map((c) => c.id), [3, 2], "a list that is off gives no place");
  s.setEverything(true, T0);
  assert.deepEqual(s.activeCalls().map((c) => c.id), [2, 3], "Everything: the oldest first");
});

test("(new) a talkgroup in several lists takes the highest that is on, and a patched call its best member's", () => {
  const s = scanner();
  withLists(s, { Near: ["Sheriff"], Wide: ["Fire", "Sheriff"] });
  assert.deepEqual([[4101], [5201], [5201, 4101], [9999]].map((talkgroups) => s.listRank(talkgroups)), [0, 1, 0, 2]);
});

test("(new) the Delay still holds for a reply when a nearer list has a call waiting", () => {
  const s = new Scanner({ ...defaultSettings(), delaySeconds: 2 });
  s.setTalkgroups(TABLE);
  withLists(s, { Near: ["Sheriff"], Far: ["Fire"] });
  start(s, 1, 5201, T0);
  start(s, 2, 4101, T0 + 10);
  end(s, 1, T0 + 100);
  assert.equal(s.currentId, null);
  start(s, 3, 5201, T0 + 500);
  assert.equal(s.currentId, 3, "the reply");
});
