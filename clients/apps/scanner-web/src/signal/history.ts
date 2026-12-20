// Client-side memory of the inspected channel: its loop readouts over the
// time window (the "Loops over time" sparklines) and its latest decision
// points and eye traces (the constellation and eye keep a short trail).
// The engine sends neither history; both are bounded.

import type { EyeTrace, LoopReadouts, SignalModulation } from "@trunker/protocol";

/** Inspect events per second (signal feed §2.4). */
const INSPECT_PER_SECOND = 4;

/** Readouts kept per series: one hour of inspect events. */
export const SERIES_CAPACITY = 3_600 * INSPECT_PER_SECOND;

/** Constellation points kept: about four seconds' worth (64 per event). */
export const POINT_TRAIL = 1_024;

/** Eye traces kept: about four seconds' worth (25 per event). */
export const TRACE_TRAIL = 100;

/** Shortest time a sparkline spans, in ms, so the first seconds are not stretched across it. */
export const SPARKLINE_MIN_SPAN_MS = 10_000;

/**
 * The stream time a sparkline spans, ending at `nowMs`: the window, but
 * no further back than the oldest readout held (history starts at
 * inspection), and at least SPARKLINE_MIN_SPAN_MS.
 */
export function sparklineSpan(nowMs: number, windowMs: number, oldestMs: number | null): { fromMs: number; toMs: number } {
  const windowStart = nowMs - windowMs;
  const fromMs = oldestMs === null ? windowStart : Math.min(nowMs - SPARKLINE_MIN_SPAN_MS, Math.max(windowStart, oldestMs));
  return { fromMs, toMs: nowMs + 1 };
}

/** Timestamped values in a ring; null values are gaps. */
export class SeriesRing {
  readonly #times: Float64Array;
  readonly #values: Float64Array;
  #next = 0;
  #size = 0;

  constructor(capacity: number) {
    this.#times = new Float64Array(capacity);
    this.#values = new Float64Array(capacity);
  }

  /** Time of the oldest readout held, or null when empty. */
  get oldestMs(): number | null {
    if (this.#size === 0) return null;
    const capacity = this.#times.length;
    return this.#times[(this.#next - this.#size + capacity) % capacity] ?? null;
  }

  push(timeMs: number, value: number | null): void {
    this.#times[this.#next] = timeMs;
    this.#values[this.#next] = value ?? Number.NaN;
    this.#next = (this.#next + 1) % this.#times.length;
    this.#size = Math.min(this.#times.length, this.#size + 1);
  }

  clear(): void {
    this.#next = 0;
    this.#size = 0;
  }

  /**
   * The minimum and maximum of the values in each of `columns` equal
   * slices of [fromMs, toMs); NaN where a slice has none. A sparkline
   * draws one vertical stroke per column, so its cost is the width, not
   * the hour.
   */
  columns(fromMs: number, toMs: number, columns: number): { min: Float64Array; max: Float64Array } {
    const min = new Float64Array(columns).fill(Number.NaN);
    const max = new Float64Array(columns).fill(Number.NaN);
    const span = toMs - fromMs;
    const capacity = this.#times.length;
    for (let index = 0; index < this.#size; index += 1) {
      const slot = (this.#next - this.#size + index + capacity) % capacity;
      const time = this.#times[slot] ?? 0;
      const value = this.#values[slot] ?? Number.NaN;
      if (Number.isNaN(value) || time < fromMs || time >= toMs) continue;
      const column = Math.min(columns - 1, Math.floor(((time - fromMs) / span) * columns));
      const low = min[column] ?? Number.NaN;
      const high = max[column] ?? Number.NaN;
      min[column] = Number.isNaN(low) ? value : Math.min(low, value);
      max[column] = Number.isNaN(high) ? value : Math.max(high, value);
    }
    return { min, max };
  }
}

/** One sparkline: which readout and its label; the value reads as the readout's (`READOUTS`). */
export type LoopSeries = {
  key: keyof LoopReadouts;
  label: string;
  /** Stroke colour, from the board. */
  colour: string;
};

/** The sparklines of each modulation: the loops it runs (TUNING.md, "Inspect"). */
export const LOOP_SERIES: Record<SignalModulation, readonly LoopSeries[]> = {
  cqpsk: [
    { key: "afc_offset_hz", label: "Carrier offset the AFC removes", colour: "#67E8F9" },
    { key: "carrier_residual_hz", label: "Costas residual carrier", colour: "#FBBF24" },
    { key: "timing_detector_rms_pct", label: "Timing detector rms, of a symbol (mostly pattern noise)", colour: "#A5B4FC" },
    { key: "agc_gain_db", label: "AGC gain", colour: "#86EFAC" },
  ],
  c4fm: [
    { key: "c4fm_offset_hz", label: "Carrier offset from the slicer centre", colour: "#67E8F9" },
    { key: "c4fm_deviation_hz", label: "Outer deviation (nominal 1800)", colour: "#FBBF24" },
  ],
};

/** Every loop readout's series for the inspected channel. */
export class LoopHistory {
  readonly series = new Map<keyof LoopReadouts, SeriesRing>();

  push(streamMs: number, readouts: LoopReadouts): void {
    for (const key of Object.keys(readouts) as (keyof LoopReadouts)[]) {
      let ring = this.series.get(key);
      if (ring === undefined) {
        ring = new SeriesRing(SERIES_CAPACITY);
        this.series.set(key, ring);
      }
      ring.push(streamMs, readouts[key]);
    }
  }

  clear(): void {
    this.series.clear();
  }
}

/** The last `capacity` items pushed, oldest first. */
export class Trail<T> {
  readonly capacity: number;
  items: T[] = [];

  constructor(capacity: number) {
    this.capacity = capacity;
  }

  push(items: readonly T[]): void {
    this.items = this.items.concat(items).slice(-this.capacity);
  }

  clear(): void {
    this.items = [];
  }
}

/** Constellation points and eye traces of the inspected channel, and its shadow receiver's points. */
export type Trails = { points: Trail<[number, number]>; traces: Trail<EyeTrace>; shadowPoints: Trail<[number, number]> };

export function newTrails(): Trails {
  return { points: new Trail(POINT_TRAIL), traces: new Trail(TRACE_TRAIL), shadowPoints: new Trail(POINT_TRAIL) };
}

/** Empty every trail. */
export function clearTrails(trails: Trails): void {
  trails.points.clear();
  trails.traces.clear();
  trails.shadowPoints.clear();
}
