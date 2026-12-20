// Canvas drawings of the inspected channel: constellation, eye diagram and
// sparklines, at the engine's scales (signal feed §2.3).

import { C4FM_LEVEL_UNIT, CONSTELLATION_UNIT, EYE_SAMPLES_PER_TRACE, EYE_UNITS_PER_LEVEL } from "@trunker/protocol";
import type { EyeTrace, SignalModulation } from "@trunker/protocol";

import type { SeriesRing } from "../signal/history.ts";

const PLOT_BACKGROUND = "#0F0F12";
const GRID = "#27272A";
const GUIDE = "#3F3F46";

/** Constellation units from the centre to the plot's edge: twice the CQPSK ring. */
const CONSTELLATION_HALF_SPAN = 2 * CONSTELLATION_UNIT;

/** Soft levels from the eye's centre line to its edge. */
const EYE_HALF_SPAN_LEVELS = 4.5;

/** Bins per soft level of the C4FM level histogram. */
const HISTOGRAM_BINS_PER_LEVEL = 10;

/** Longest gap between readouts a sparkline bridges, in ms of stream time. */
const SPARKLINE_JOIN_MS = 2_000;

function background(context: CanvasRenderingContext2D, width: number, height: number): void {
  context.fillStyle = PLOT_BACKGROUND;
  context.fillRect(0, 0, width, height);
}

function hline(context: CanvasRenderingContext2D, y: number, width: number, colour: string, dash: number[] = []): void {
  context.strokeStyle = colour;
  context.setLineDash(dash);
  context.beginPath();
  context.moveTo(0, Math.round(y) + 0.5);
  context.lineTo(width, Math.round(y) + 0.5);
  context.stroke();
  context.setLineDash([]);
}

function vline(context: CanvasRenderingContext2D, x: number, height: number, colour: string, dash: number[] = []): void {
  context.strokeStyle = colour;
  context.setLineDash(dash);
  context.beginPath();
  context.moveTo(Math.round(x) + 0.5, 0);
  context.lineTo(Math.round(x) + 0.5, height);
  context.stroke();
  context.setLineDash([]);
}

/**
 * Decision points, newest drawn brightest. CQPSK: `[I, Q]` normalised to
 * a ring of CONSTELLATION_UNIT. C4FM sends I only (21 per soft level), so
 * it is drawn as a histogram of levels.
 */
export function drawConstellation(
  context: CanvasRenderingContext2D,
  width: number,
  height: number,
  points: readonly (readonly [number, number])[],
  modulation: SignalModulation,
  colour: string,
): void {
  background(context, width, height);
  if (modulation === "c4fm") {
    drawLevelHistogram(context, width, height, points, colour);
    return;
  }
  const size = Math.min(width, height);
  const scale = (size / 2 - 6) / CONSTELLATION_HALF_SPAN;
  const cx = width / 2;
  const cy = height / 2;
  context.strokeStyle = GRID;
  context.lineWidth = 1;
  context.setLineDash([3, 4]);
  context.beginPath();
  context.arc(cx, cy, CONSTELLATION_UNIT * scale, 0, 2 * Math.PI);
  context.stroke();
  context.setLineDash([]);
  hline(context, cy, width, GRID);
  vline(context, cx, height, GRID);
  context.fillStyle = colour;
  points.forEach(([i, q], index) => {
    context.globalAlpha = 0.25 + (0.5 * (index + 1)) / points.length;
    context.fillRect(cx + i * scale - 1, cy - q * scale - 1, 2, 2);
  });
  context.globalAlpha = 1;
}

function drawLevelHistogram(
  context: CanvasRenderingContext2D,
  width: number,
  height: number,
  points: readonly (readonly [number, number])[],
  colour: string,
): void {
  const bins = new Float64Array(2 * EYE_HALF_SPAN_LEVELS * HISTOGRAM_BINS_PER_LEVEL);
  for (const [i] of points) {
    const bin = Math.floor((i / C4FM_LEVEL_UNIT + EYE_HALF_SPAN_LEVELS) * HISTOGRAM_BINS_PER_LEVEL);
    if (bin >= 0 && bin < bins.length) bins[bin] = (bins[bin] ?? 0) + 1;
  }
  const most = Math.max(1, ...bins);
  const x = (level: number) => ((level + EYE_HALF_SPAN_LEVELS) / (2 * EYE_HALF_SPAN_LEVELS)) * width;
  for (const level of [-3, -1, 1, 3]) vline(context, x(level), height, GUIDE, [3, 3]);
  context.fillStyle = colour;
  const barWidth = width / bins.length;
  bins.forEach((value, bin) => {
    const barHeight = (value / most) * (height - 8);
    context.fillRect(bin * barWidth, height - barHeight, Math.max(1, barWidth - 0.5), barHeight);
  });
}

/** Eye traces, each centred on its decision instant (the dashed line). */
export function drawEye(context: CanvasRenderingContext2D, width: number, height: number, traces: readonly EyeTrace[], colour: string): void {
  background(context, width, height);
  const centre = (EYE_SAMPLES_PER_TRACE - 1) / 2;
  const x = (sample: number) => ((sample + centre + 0.5) / EYE_SAMPLES_PER_TRACE) * width;
  const y = (units: number) => height / 2 - (units / EYE_UNITS_PER_LEVEL / EYE_HALF_SPAN_LEVELS) * (height / 2);
  for (const level of [-3, -1, 1, 3]) hline(context, y(level * EYE_UNITS_PER_LEVEL), width, GRID);
  vline(context, x(0), height, GUIDE, [3, 3]);
  context.strokeStyle = colour;
  context.globalAlpha = 0.22;
  context.lineWidth = 1;
  for (const trace of traces) {
    // The decision instant is `offset` hundredths of a sample from the centre sample.
    const shift = trace.offset / 100;
    context.beginPath();
    trace.samples.forEach((units, index) => {
      const px = x(index - centre - shift);
      if (index === 0) context.moveTo(px, y(units));
      else context.lineTo(px, y(units));
    });
    context.stroke();
  }
  context.globalAlpha = 1;
}

/** A series over [fromMs, toMs): one min–max stroke per pixel column, scaled to its own range. */
export function drawSparkline(
  context: CanvasRenderingContext2D,
  width: number,
  height: number,
  ring: SeriesRing | undefined,
  fromMs: number,
  toMs: number,
  colour: string,
): void {
  background(context, width, height);
  hline(context, height / 2, width, GRID);
  if (ring === undefined || toMs <= fromMs) return;
  const columns = Math.max(1, Math.floor(width));
  const { min, max } = ring.columns(fromMs, toMs, columns);
  let low = Number.POSITIVE_INFINITY;
  let high = Number.NEGATIVE_INFINITY;
  for (let column = 0; column < columns; column += 1) {
    const a = min[column] ?? Number.NaN;
    const b = max[column] ?? Number.NaN;
    if (!Number.isNaN(a)) low = Math.min(low, a);
    if (!Number.isNaN(b)) high = Math.max(high, b);
  }
  if (!Number.isFinite(low)) return;
  const pad = Math.max((high - low) * 0.1, 1e-9);
  const y = (value: number) => height - 2 - ((value - (low - pad)) / (high - low + 2 * pad)) * (height - 4);
  // Columns closer than SPARKLINE_JOIN_MS are joined; a longer gap (no
  // receiver, nobody subscribed) stays a gap.
  const joinColumns = (SPARKLINE_JOIN_MS / (toMs - fromMs)) * columns;
  context.strokeStyle = colour;
  context.lineWidth = 1.5;
  context.beginPath();
  let previous = Number.NEGATIVE_INFINITY;
  for (let column = 0; column < columns; column += 1) {
    const a = min[column] ?? Number.NaN;
    const b = max[column] ?? Number.NaN;
    if (Number.isNaN(a) || Number.isNaN(b)) continue;
    const x = (column / columns) * width + 0.5;
    if (column - previous <= joinColumns + 1) context.lineTo(x, y((a + b) / 2));
    else context.moveTo(x, y((a + b) / 2));
    context.moveTo(x, y(a) + 0.75);
    context.lineTo(x, y(b) - 0.75);
    context.moveTo(x, y((a + b) / 2));
    previous = column;
  }
  context.stroke();
}

