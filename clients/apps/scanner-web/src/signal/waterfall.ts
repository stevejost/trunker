// The waterfall's memory: the engine sends a spectrum row 5 times a second
// and never history (signal feed §2.4), so the client keeps it. One tier
// per time window, each a fixed number of display rows: a row of the
// 30 s tier is 150 ms of signal, of the 1 h tier 18 s. Incoming rows are
// averaged into the current display row in linear power (never in dB), so
// memory stays bounded: three tiers of 200 rows of at most 2048 columns
// are 1.2 MB whatever the window.

import type { SignalWindow, SpectrumAxis } from "@trunker/protocol";

import { WINDOW_MS } from "./window.ts";

/** Display rows in each tier: the waterfall's height in rows. */
export const WATERFALL_ROWS = 200;

/**
 * Spectrum row intervals (the axis' `interval_ms`, 200 ms) between two
 * rows past which the rows between are missing. A shorter step that skips
 * a display row (the 30 s tier's are 150 ms) is the cadence, not a gap.
 */
export const GAP_ROW_INTERVALS = 2;

/** Linear power of each level byte, relative to level 0: 10^(step·q/10). */
export function levelPowers(axis: SpectrumAxis): Float64Array {
  const powers = new Float64Array(256);
  for (let level = 0; level < 256; level += 1) powers[level] = 10 ** ((axis.step_db * level) / 10);
  return powers;
}

/** The level byte of a linear power relative to level 0, rounded and clamped. */
export function powerToLevel(power: number, stepDb: number): number {
  if (!(power > 0)) return 0;
  return Math.max(0, Math.min(255, Math.round((10 * Math.log10(power)) / stepDb)));
}

/** dBFS/Hz of a level byte. */
export function levelToDb(level: number, axis: SpectrumAxis): number {
  return axis.min_dbfs_hz + axis.step_db * level;
}

/**
 * The level below which `share` of a row's columns lie: with 0.2, the
 * noise floor of a band that is mostly empty.
 */
export function percentileLevel(levels: Uint8Array, share: number): number {
  const histogram = new Uint32Array(256);
  for (const level of levels) histogram[level] = (histogram[level] ?? 0) + 1;
  const target = share * levels.length;
  let seen = 0;
  for (let level = 0; level < 256; level += 1) {
    seen += histogram[level] ?? 0;
    if (seen > target) return level;
  }
  return 255;
}

/** One window's display rows, newest first, averaged from the incoming rows. */
export class WaterfallTier {
  readonly rows: number;
  readonly columns: number;
  /** Stream time each display row covers, in ms. */
  readonly bucketMs: number;
  /** Stream time between two rows past which the rows between are missing, in ms. */
  readonly gapMs: number;
  readonly #ring: Uint8Array;
  readonly #sum: Float64Array;
  #count = 0;
  #bucket: number | null = null;
  #lastStreamMs = 0;
  #newest = -1;
  #filled = 0;
  #partial: Uint8Array | null = null;

  /** `intervalMs`: the engine's spectrum row period (the axis' `interval_ms`). */
  constructor(windowMs: number, rows: number, columns: number, intervalMs: number) {
    this.rows = rows;
    this.columns = columns;
    this.bucketMs = windowMs / rows;
    this.gapMs = GAP_ROW_INTERVALS * intervalMs;
    this.#ring = new Uint8Array(rows * columns);
    this.#sum = new Float64Array(columns);
  }

  /** Add a row taken at `streamMs`. `powers` maps its levels to linear power. */
  push(streamMs: number, levels: Uint8Array, powers: Float64Array, stepDb: number): void {
    const bucket = Math.floor(streamMs / this.bucketMs);
    if (this.#bucket !== null && bucket < this.#bucket) this.clear();
    if (this.#bucket !== null && bucket > this.#bucket) {
      this.#commit(stepDb);
      // Display rows no row fell in keep time in place: empty when nobody
      // measured (a real gap), else the row before held, since rows can
      // be sparser than display rows.
      const missing = streamMs - this.#lastStreamMs > this.gapMs;
      const skipped = Math.min(this.rows, bucket - this.#bucket - 1);
      for (let skip = 0; skip < skipped; skip += 1) this.#store(missing ? new Uint8Array(this.columns) : this.#newestRow());
    }
    this.#bucket = bucket;
    this.#lastStreamMs = streamMs;
    const columns = Math.min(this.columns, levels.length);
    for (let column = 0; column < columns; column += 1) {
      this.#sum[column] = (this.#sum[column] ?? 0) + (powers[levels[column] ?? 0] ?? 0);
    }
    this.#count += 1;
    this.#partial = null;
  }

  /** Display rows held, counting the one being averaged. */
  get length(): number {
    return Math.min(this.rows, this.#filled + (this.#count > 0 ? 1 : 0));
  }

  /**
   * Display row `age`, 0 the newest: the row still being averaged, then
   * the finished rows. Null past the oldest.
   */
  row(age: number, stepDb: number): Uint8Array | null {
    if (this.#count > 0) {
      if (age === 0) return this.#partialRow(stepDb);
      age -= 1;
    }
    if (age < 0 || age >= this.#filled || age >= this.rows - (this.#count > 0 ? 1 : 0)) return null;
    const slot = (this.#newest - age + this.rows) % this.rows;
    return this.#ring.subarray(slot * this.columns, (slot + 1) * this.columns);
  }

  clear(): void {
    this.#ring.fill(0);
    this.#sum.fill(0);
    this.#count = 0;
    this.#bucket = null;
    this.#lastStreamMs = 0;
    this.#newest = -1;
    this.#filled = 0;
    this.#partial = null;
  }

  #partialRow(stepDb: number): Uint8Array {
    if (this.#partial === null) {
      const row = new Uint8Array(this.columns);
      for (let column = 0; column < this.columns; column += 1) row[column] = powerToLevel((this.#sum[column] ?? 0) / this.#count, stepDb);
      this.#partial = row;
    }
    return this.#partial;
  }

  #commit(stepDb: number): void {
    if (this.#count === 0) return;
    this.#store(this.#partialRow(stepDb));
    this.#sum.fill(0);
    this.#count = 0;
    this.#partial = null;
  }

  /** A copy of the newest finished row (empty before the first). */
  #newestRow(): Uint8Array {
    if (this.#newest < 0) return new Uint8Array(this.columns);
    return this.#ring.slice(this.#newest * this.columns, (this.#newest + 1) * this.columns);
  }

  #store(row: Uint8Array): void {
    this.#newest = (this.#newest + 1) % this.rows;
    this.#ring.set(row, this.#newest * this.columns);
    this.#filled = Math.min(this.rows, this.#filled + 1);
  }
}

/** The three windows' tiers, the latest raw row and a running noise floor. */
export class WaterfallHistory {
  readonly axis: SpectrumAxis;
  readonly tiers: Record<SignalWindow, WaterfallTier>;
  readonly #powers: Float64Array;
  /** The latest row as sent, 200 ms of signal. */
  latest: Uint8Array | null = null;
  latestStreamMs: number | null = null;
  /** A slow average of each row's 20th percentile level: the noise floor. */
  floorLevel: number | null = null;

  constructor(axis: SpectrumAxis, rows = WATERFALL_ROWS) {
    this.axis = axis;
    this.#powers = levelPowers(axis);
    this.tiers = {
      "30s": new WaterfallTier(WINDOW_MS["30s"], rows, axis.columns, axis.interval_ms),
      "5m": new WaterfallTier(WINDOW_MS["5m"], rows, axis.columns, axis.interval_ms),
      "1h": new WaterfallTier(WINDOW_MS["1h"], rows, axis.columns, axis.interval_ms),
    };
  }

  push(streamMs: number, levels: Uint8Array): void {
    // The view into the frame is copied: the frame's buffer is not ours to keep.
    this.latest = levels.slice(0, this.axis.columns);
    this.latestStreamMs = streamMs;
    for (const tier of Object.values(this.tiers)) tier.push(streamMs, levels, this.#powers, this.axis.step_db);
    const floor = percentileLevel(this.latest, 0.2);
    this.floorLevel = this.floorLevel === null ? floor : 0.9 * this.floorLevel + 0.1 * floor;
  }
}

/** Colour stops from the board's legend, weak to strong, as [level share, RGB]. */
export const WATERFALL_STOPS: readonly (readonly [number, number])[] = [
  [0, 0x0a0a0c],
  [0.2, 0x1e3a8a],
  [0.5, 0x0891b2],
  [0.75, 0x67e8f9],
  [1, 0xfde047],
];

/**
 * 256 colours from `stops`, as little-endian RGBA words for a Uint32Array
 * view of ImageData (bytes R, G, B, A in memory).
 */
export function buildPalette(stops: readonly (readonly [number, number])[]): Uint32Array {
  const palette = new Uint32Array(256);
  for (let index = 0; index < 256; index += 1) {
    const share = index / 255;
    const upper = stops.findIndex(([at]) => at >= share);
    const [toAt, to] = stops[Math.max(0, upper)] ?? [1, 0];
    const [fromAt, from] = stops[Math.max(0, upper - 1)] ?? [0, 0];
    const mix = toAt > fromAt ? (share - fromAt) / (toAt - fromAt) : 1;
    const channel = (shift: number) => Math.round(((from >> shift) & 0xff) + (((to >> shift) & 0xff) - ((from >> shift) & 0xff)) * mix);
    palette[index] = (0xff << 24) | (channel(0) << 16) | (channel(8) << 8) | channel(16);
  }
  return palette;
}

/**
 * Levels shown from the floor up: 35 dB of colour above the noise floor.
 * Carriers stand 25 to 35 dB above it in dBFS/Hz, so the strong colours
 * are reached (the board's scale spans about 34 dB).
 */
export const COLOUR_SPAN_DB = 35;

/** Levels below the floor still coloured, so the noise itself shows. */
export const BELOW_FLOOR_DB = 3;

/** The palette index of `level`, scaled from just under the floor across COLOUR_SPAN_DB. */
export function colourIndex(level: number, floorLevel: number, stepDb: number): number {
  const fromLevel = floorLevel - BELOW_FLOOR_DB / stepDb;
  const share = (level - fromLevel) / (COLOUR_SPAN_DB / stepDb);
  return Math.max(0, Math.min(255, Math.round(share * 255)));
}
