// The places of Active now and the collapsed panels: what moves (nothing),
// when a place is free, and what a missing, broken or blocked storage gives.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import { MemoryStorage } from "@trunker/client-core";
import type { ScannerCall } from "@trunker/client-core";

import { LAYOUT_KEY, Layout, parseLayout } from "../src/scanner/layout.ts";
import { CallSlots, ENDED_CARD_MS, emergencies, isFree } from "../src/scanner/slots.ts";

const T0 = Date.UTC(2026, 0, 15, 12, 0, 0);

const call = (id: number): ScannerCall => ({
  id, key: `${id}@${T0}`, talkgroup: 4100 + id, talkgroups: [4100 + id], source: null, frequencyHz: null, startMs: T0, emergency: false, encrypted: false,
});

function show(slots: CallSlots, now: number): (number | string)[] {
  return slots.slots.map((slot) => (slot.endedAt === null ? slot.call.id : isFree(slot, now) ? "free" : "ended"));
}

describe("the places of Active now", () => {
  it("ignores the order the calls come in", () => {
    const slots = new CallSlots();
    slots.update([call(1), call(2), call(3)], T0);
    slots.update([call(3), call(1), call(2)], T0);
    assert.deepEqual(show(slots, T0), [1, 2, 3]);
  });

  it("holds an ended call's place for a while, then gives it to the next new call", () => {
    const slots = new CallSlots();
    slots.update([call(1), call(2)], T0);
    slots.update([call(2)], T0);
    assert.deepEqual(show(slots, T0), ["ended", 2]);
    // Too soon to replace the card: a new call goes to the end.
    slots.update([call(2), call(3)], T0 + ENDED_CARD_MS - 1);
    assert.deepEqual(show(slots, T0 + ENDED_CARD_MS - 1), ["ended", 2, 3]);
    const later = T0 + ENDED_CARD_MS;
    slots.update([call(2), call(3)], later);
    assert.deepEqual(show(slots, later), ["free", 2, 3]);
    slots.update([call(4), call(2), call(3)], later);
    assert.deepEqual(show(slots, later), [4, 2, 3]);
  });

  it("drops free places only from the end", () => {
    const slots = new CallSlots();
    slots.update([call(1), call(2), call(3)], T0);
    slots.update([call(2)], T0);
    const later = T0 + ENDED_CARD_MS;
    slots.update([call(2)], later);
    assert.deepEqual(show(slots, later), ["free", 2]);
    slots.update([], later);
    slots.update([], later + ENDED_CARD_MS);
    assert.deepEqual(show(slots, later + ENDED_CARD_MS), []);
  });
});

describe("emergencies to show", () => {
  it("names a second emergency while the first is active, and each one once", () => {
    const slots = new CallSlots();
    const first = { ...call(1), emergency: true };
    slots.update([first, call(2)], T0);
    const one = emergencies(slots.slots, new Set());
    assert.equal(one.unshown, first.key);
    const third = { ...call(3), emergency: true };
    slots.update([first, call(2), third], T0);
    const two = emergencies(slots.slots, one.active);
    assert.equal(two.unshown, third.key);
    assert.equal(emergencies(slots.slots, two.active).unshown, null);
    slots.update([call(2), third], T0);
    assert.deepEqual([...emergencies(slots.slots, two.active).active], [third.key]);
  });
});

describe("the layout", () => {
  it("starts with only the timings collapsed, also when what is stored is broken", () => {
    for (const text of [null, "{", "7", '{"side":true}']) assert.deepEqual([...parseLayout(text)], ["timing"]);
    assert.deepEqual([...parseLayout('["recent","nonsense",3]')], ["recent"]);
    assert.deepEqual([...parseLayout("[]")], []);
  });

  it("saves every change", () => {
    const storage = new MemoryStorage();
    const layout = new Layout(storage);
    layout.setOpen("side", false);
    layout.setOpen("timing", true);
    assert.equal(storage.get(LAYOUT_KEY), '["side"]');
  });

  it("works for the visit when storage is blocked", () => {
    const blocked = (): never => {
      throw new Error("blocked");
    };
    const layout = new Layout({ get: blocked, set: blocked, remove: blocked });
    layout.setOpen("active", false);
    assert.equal(layout.isOpen("active"), false);
    assert.equal(layout.isOpen("lists"), true);
  });
});
