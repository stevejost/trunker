// The Status screen's graphs: the server's samples on the clock.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { GatewayHistory } from "@trunker/protocol";

import { axisTop, hoursOf, nearest, pointRate, pointsOf, samplesOf, timeTicks } from "../src/status/history.ts";

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
/** A round hour in every time zone that is whole hours from UTC. */
const NOON = Date.UTC(2026, 11, 25, 12);

/** `minutes` samples: the n-th has n connections and n × 100 bytes. */
function history(minutes: number): GatewayHistory {
  const numbers = Array.from({ length: minutes }, (_, index) => index + 1);
  return { step_ms: MINUTE, age_ms: 0, connections: numbers, audio: numbers.map((n) => n - 1), sent_bytes: numbers.map((n) => n * 100) };
}

describe("a gateway's history", () => {
  it("puts the last sample at its time and the others a step apart before it", () => {
    const samples = samplesOf(history(3), NOON);
    assert.deepEqual(samples.map(({ at }) => at), [NOON - 2 * MINUTE, NOON - MINUTE, NOON]);
    assert.deepEqual(samples[0], { at: NOON - 2 * MINUTE, ms: MINUTE, bytes: 100, audio: 0, connections: 1 });
  });

  it("draws the last hour by the minute and the day in five minutes", () => {
    const samples = samplesOf(history(90), NOON);
    const hour = pointsOf(samples, "hour", NOON);
    assert.equal(hour.length, 60);
    assert.equal(hour[0]?.connections, 31);
    const day = pointsOf(samples, "day", NOON);
    assert.equal(day.length, 18);
    assert.deepEqual(day.at(-1), { at: NOON, ms: 5 * MINUTE, bytes: 44_000, audio: 89, connections: 90 });
    assert.equal(pointRate({ at: 0, ms: MINUTE, bytes: 75_000, audio: 0, connections: 0 }), 10_000);
  });

  it("adds up to the same by the hour, newest first", () => {
    const hours = hoursOf(samplesOf(history(90), NOON + 10 * MINUTE));
    assert.deepEqual(hours.map(({ at, ms }) => [(at - NOON) / MINUTE, ms / MINUTE]), [[10, 10], [0, 60], [-60, 20]]);
    assert.equal(hours.reduce((sum, { bytes }) => sum + bytes, 0), (90 * 91 * 100) / 2);
    assert.deepEqual(hoursOf([]), []);
  });

  it("gives axes round ends", () => {
    const tops = [0, 2, 3, 5, 11].map((max) => axisTop(max, 2));
    assert.deepEqual(tops, [2, 2, 4, 10, 20]);
    assert.equal(axisTop(1_130_000, 100_000), 2_000_000);
  });

  it("labels round times, no more than fit", () => {
    for (const [span, most] of [[HOUR, 4], [HOUR, 1], [24 * HOUR, 12], [24 * HOUR, 3]] as const) {
      const [from, to] = [NOON + 7 * MINUTE - span, NOON + 7 * MINUTE];
      const ticks = timeTicks(from, to, most);
      assert.ok(ticks.length >= 1 && ticks.length <= most + 1, `${ticks.length} of ${most}`);
      assert.ok(ticks.every((tick) => tick >= from && tick <= to && new Date(tick).getMinutes() % 15 === 0));
    }
  });

  it("finds the point nearest to the pointer", () => {
    const samples = samplesOf(history(3), NOON);
    assert.deepEqual([0, NOON - 70_000, NOON + HOUR].map((at) => nearest(samples, at)), [0, 1, 2]);
    assert.equal(nearest([], NOON), null);
  });
});
