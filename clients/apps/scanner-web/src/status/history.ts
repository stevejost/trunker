// The last day of a gateway, as the Status screen draws it: its samples
// (one a minute) put on the clock, and the axes of the graphs.

import type { GatewayHistory } from "@trunker/protocol";

/** Over how long to draw, and how long each point covers, in ms. */
export const RANGES = {
  hour: { label: "Last hour", ms: 3_600_000, point: 60_000 },
  day: { label: "Last day", ms: 86_400_000, point: 300_000 },
} as const;

export type Range = keyof typeof RANGES;

/** How long a row of the table covers, in ms. */
const HOUR_MS = 3_600_000;

/** Time between labels under the graphs, in ms: at most this many labels fit. */
const TICK_STEPS_MS = [900_000, 1_800_000, HOUR_MS, 3 * HOUR_MS, 6 * HOUR_MS, 12 * HOUR_MS];

/** What the server did over some time that ended at `at`, in epoch ms. */
export type Point = {
  at: number;
  /** How long it covers, in ms. */
  ms: number;
  bytes: number;
  /** The most connections with their sound on in any sample. */
  audio: number;
  /** The most connections in any sample. */
  connections: number;
};

/** What a point sent, in bits per second. */
export const pointRate = (point: Point): number => (point.bytes * 8_000) / point.ms;

/** The samples, oldest first, when the last was taken at `lastAt` (epoch ms). */
export function samplesOf(history: GatewayHistory, lastAt: number): Point[] {
  const last = history.sent_bytes.length - 1;
  return history.sent_bytes.map((bytes, index) => ({
    at: lastAt - (last - index) * history.step_ms,
    ms: history.step_ms,
    bytes,
    audio: history.audio[index] ?? 0,
    connections: history.connections[index] ?? 0,
  }));
}

/** The samples joined into points of up to `ms`, split where the clock is a multiple of it. */
function joined(samples: readonly Point[], ms: number): Point[] {
  const points: Point[] = [];
  let slot = NaN;
  for (const sample of samples) {
    const last = points.at(-1);
    // By the sample's middle, so that a boundary never falls on one.
    const its = Math.floor((sample.at - sample.ms / 2) / ms);
    if (last === undefined || its !== slot) points.push({ ...sample });
    else {
      last.at = sample.at;
      last.ms += sample.ms;
      last.bytes += sample.bytes;
      last.audio = Math.max(last.audio, sample.audio);
      last.connections = Math.max(last.connections, sample.connections);
    }
    slot = its;
  }
  return points;
}

/** The points to draw for `range`, up to `now`. */
export function pointsOf(samples: readonly Point[], range: Range, now: number): Point[] {
  const { ms, point } = RANGES[range];
  return joined(samples.filter((sample) => sample.at > now - ms), point);
}

/** The hours of the last day, newest first. */
export function hoursOf(samples: readonly Point[]): Point[] {
  return joined(samples, HOUR_MS).toReversed();
}

/** The top of an axis that must show `max`: 1, 2 or 4 times a power of ten, at least `least`. */
export function axisTop(max: number, least: number): number {
  const wanted = Math.max(max, least);
  const power = 10 ** Math.floor(Math.log10(wanted));
  return ([1, 2, 4].find((times) => times * power >= wanted) ?? 10) * power;
}

/** Round clock times (epoch ms) from `from` to `to` to label, at most `most` of them. */
export function timeTicks(from: number, to: number, most: number): number[] {
  const step = TICK_STEPS_MS.find((ms) => (to - from) / ms <= most) ?? HOUR_MS * 24;
  const ticks: number[] = [];
  // From the local hour before, as time zones differ by parts of an hour.
  const start = new Date(from);
  start.setMinutes(0, 0, 0);
  for (let at = start.getTime(); at <= to; at += Math.min(step, HOUR_MS)) {
    const round = step <= HOUR_MS || new Date(at).getHours() % (step / HOUR_MS) === 0;
    if (at >= from && round) ticks.push(at);
  }
  return ticks;
}

/** A time of day such as "14:05" or "2:05 PM", as the browser writes it. */
export function clock(at: number): string {
  return new Date(at).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

/** The index of the point nearest to `at`, or null without points. */
export function nearest(points: readonly Point[], at: number): number | null {
  let best: number | null = null;
  let least = Infinity;
  points.forEach((point, index) => {
    const distance = Math.abs(point.at - at);
    if (distance < least) [least, best] = [distance, index];
  });
  return best;
}
