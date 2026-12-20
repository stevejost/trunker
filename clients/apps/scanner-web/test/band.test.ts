// The band's maths: the frequency axis, ticks, the mirror, and the
// waterfall's bounded, linear-power memory and colours.

import assert from "node:assert/strict";
import { describe, it } from "node:test";

import type { ChannelRow, SpectrumAxis } from "@trunker/protocol";

import { bandEdges, carrierOnAxis, fractionOf, niceTicks, tickDecimals } from "../src/signal/axis.ts";
import { imageHz, mirrorOf } from "../src/signal/mirror.ts";
import {
  BELOW_FLOOR_DB,
  COLOUR_SPAN_DB,
  WATERFALL_STOPS,
  WaterfallHistory,
  WaterfallTier,
  buildPalette,
  colourIndex,
  levelPowers,
  levelToDb,
  percentileLevel,
  powerToLevel,
} from "../src/signal/waterfall.ts";
import { signalEvent } from "./fixtures.ts";

/** 6 MS/s, 2048 columns of 2250 Hz around 852.453125 MHz, as RUSH. */
const RUSH_AXIS: SpectrumAxis = { first_hz: 850_149_125, column_hz: 2250, columns: 2048, min_dbfs_hz: -150, step_db: 0.5, interval_ms: 200 };

describe("axis", () => {
  it("places frequencies across the rows", () => {
    assert.deepEqual(bandEdges(RUSH_AXIS), { lowHz: 850_149_125, highHz: 854_757_125 });
    assert.equal(fractionOf(850_149_125, RUSH_AXIS), 0);
    assert.equal(fractionOf(854_757_125, RUSH_AXIS), 1);
    assert.equal(fractionOf(852_453_125, RUSH_AXIS), 0.5);
  });

  it("moves a carrier by the LO error in ppm, or not at all without one", () => {
    assert.equal(carrierOnAxis(853_450_000, null), 853_450_000);
    assert.ok(Math.abs(carrierOnAxis(853_450_000, 0.5) - 853_450_426.725) < 1e-3);
  });

  it("picks round ticks and the decimals that tell them apart", () => {
    assert.deepEqual(niceTicks(850_149_125, 854_757_125, 9), [851_000_000, 852_000_000, 853_000_000, 854_000_000]);
    assert.deepEqual(niceTicks(850_149_125, 854_757_125, 11), [850_500_000, 851_000_000, 851_500_000, 852_000_000, 852_500_000, 853_000_000, 853_500_000, 854_000_000, 854_500_000]);
    assert.deepEqual(niceTicks(851_000_000, 851_100_000, 5), [851_000_000, 851_025_000, 851_050_000, 851_075_000, 851_100_000]);
    assert.deepEqual(niceTicks(1, 1, 5), []);
    assert.equal(tickDecimals(1_000_000), 0);
    assert.equal(tickDecimals(500_000), 1);
    assert.equal(tickDecimals(250_000), 2);
    assert.equal(tickDecimals(25_000), 3);
  });
});

describe("mirror", () => {
  it("is the carrier reflected about the centre, LO error included", () => {
    assert.equal(imageHz(852_737_500, 852_453_125, null), 852_168_750);
    assert.ok(Math.abs(imageHz(852_737_500, 852_453_125, 1) - (852_168_750 - 852.7375)) < 1e-3);
  });

  it("is busy when a channel on the image carries a signal, idle otherwise, and says when it is off the rows", () => {
    const info = signalEvent("signal_info", "info");
    const table = signalEvent("signal_table", "table");
    const row = (frequency_hz: number, role: ChannelRow["role"], snr_db: number | null): ChannelRow => ({ ...table.rows[1]!, frequency_hz, role, snr_db });
    // The fixture: centre 851.000, rows 4 columns wide from 848.696 MHz.
    const lo = { ...table, receiver: { ...table.receiver, lo_ppm: null } };
    const busy = mirrorOf(851_012_500, info, { ...lo, rows: [row(851_012_500, "voice", 15), row(850_987_500, "voice", 15)] });
    assert.equal(busy.hz, 850_987_500);
    assert.equal(busy.busy, true);
    assert.equal(busy.channel?.frequency_hz, 850_987_500);
    const idle = mirrorOf(851_012_500, info, { ...lo, rows: [row(850_987_500, "voice_idle", null)] });
    assert.equal(idle.busy, false);
    assert.equal(idle.channel?.frequency_hz, 850_987_500);
    assert.equal(mirrorOf(851_012_500, info, null).channel, null);
    assert.equal(mirrorOf(851_012_500, info, null).inBand, false, "the fixture's rows span 9 kHz");
  });
});

describe("waterfall", () => {
  const axis: SpectrumAxis = { ...RUSH_AXIS, columns: 2 };
  const ROW_MS = axis.interval_ms;
  const powers = levelPowers(axis);

  it("converts levels to power and back", () => {
    assert.equal(levelToDb(0, axis), -150);
    assert.equal(levelToDb(255, axis), -22.5);
    assert.equal(powerToLevel(powers[20]!, axis.step_db), 20);
    assert.equal(powerToLevel(0, axis.step_db), 0);
    assert.equal(powerToLevel(1e300, axis.step_db), 255);
  });

  it("averages a display row in linear power, not in dB", () => {
    const tier = new WaterfallTier(1000, 10, 2, ROW_MS);
    // Levels 0 and 20 (10 dB apart) average to 10·log10((1 + 10)/2) = 7.4 dB: level 15.
    tier.push(0, new Uint8Array([0, 0]), powers, axis.step_db);
    tier.push(50, new Uint8Array([20, 0]), powers, axis.step_db);
    assert.deepEqual([...tier.row(0, axis.step_db)!], [15, 0]);
    assert.equal(tier.length, 1);
  });

  it("keeps time in place across gaps, newest first, and at most `rows` rows", () => {
    const tier = new WaterfallTier(1000, 4, 1, ROW_MS);
    tier.push(0, new Uint8Array([10]), powers, axis.step_db);
    tier.push(500, new Uint8Array([30]), powers, axis.step_db);
    assert.deepEqual([0, 1, 2, 3].map((age) => tier.row(age, axis.step_db)?.[0] ?? null), [30, 0, 10, null]);
    for (let time = 750; time < 10_000; time += 250) tier.push(time, new Uint8Array([time % 200]), powers, axis.step_db);
    assert.equal(tier.length, 4);
    assert.equal(tier.row(4, axis.step_db), null);
  });

  it("holds the last row, not a gap, where rows are sparser than display rows", () => {
    // The 30 s tier: 150 ms display rows, spectrum rows every 200 ms.
    const tier = new WaterfallTier(30_000, 200, 1, ROW_MS);
    for (let time = 0; time < 6000; time += ROW_MS) tier.push(time, new Uint8Array([50]), powers, axis.step_db);
    const rows = Array.from({ length: tier.length }, (_, age) => tier.row(age, axis.step_db)?.[0]);
    assert.ok(rows.length >= 39, `about 6 s of 150 ms rows, got ${rows.length}`);
    assert.deepEqual(new Set(rows), new Set([50]), "no empty row at the engine's cadence");
    // A second with no rows is a real gap.
    tier.push(7200, new Uint8Array([50]), powers, axis.step_db);
    assert.ok([1, 2, 3, 4, 5, 6].some((age) => tier.row(age, axis.step_db)?.[0] === 0));
  });

  it("starts again when the stream time goes back (a restarted engine)", () => {
    const tier = new WaterfallTier(1000, 4, 1, ROW_MS);
    tier.push(5000, new Uint8Array([10]), powers, axis.step_db);
    tier.push(5300, new Uint8Array([10]), powers, axis.step_db);
    tier.push(100, new Uint8Array([40]), powers, axis.step_db);
    assert.equal(tier.length, 1);
    assert.equal(tier.row(0, axis.step_db)?.[0], 40);
  });

  it("keeps a tier per window, the latest row as a copy, and a noise floor", () => {
    const history = new WaterfallHistory(axis, 10);
    const frame = new Uint8Array([20, 200]);
    history.push(1000, frame);
    frame[0] = 99;
    assert.deepEqual([...history.latest!], [20, 200]);
    assert.equal(history.tiers["30s"].bucketMs, 3000);
    assert.equal(history.tiers["1h"].bucketMs, 360_000);
    assert.equal(history.floorLevel, 20);
  });

  it("finds the noise floor as a low percentile", () => {
    const levels = new Uint8Array(100).fill(40);
    levels.fill(200, 90);
    assert.equal(percentileLevel(levels, 0.2), 40);
  });

  it("colours from the background up through the board's stops", () => {
    const palette = buildPalette(WATERFALL_STOPS);
    // Little-endian RGBA words: 0xAABBGGRR.
    assert.equal(palette[0], 0xff0c0a0a);
    assert.equal(palette[255], 0xff47e0fd);
    assert.equal(colourIndex(40, 40, 0.5), Math.round((BELOW_FLOOR_DB / COLOUR_SPAN_DB) * 255));
    assert.equal(colourIndex(0, 40, 0.5), 0);
    assert.equal(colourIndex(255, 40, 0.5), 255);
  });
});
