// The band's frequency axis: where a frequency falls on the spectrum and
// waterfall, the tick marks under them, and where a channel's carrier
// actually sits. All frequencies in hertz.

import type { SpectrumAxis } from "@trunker/protocol";

/** Parts per million. */
const PER_MILLION = 1e-6;

/** Tick steps tried, as multiples of a power of ten. */
const TICK_MULTIPLES = [1, 2, 2.5, 5] as const;

/** Most decimals a megahertz tick label gets. */
const MAX_TICK_DECIMALS = 4;

/** Lower and upper edge of the spectrum rows, in Hz on the radio's nominal axis. */
export function bandEdges(axis: SpectrumAxis): { lowHz: number; highHz: number } {
  return { lowHz: axis.first_hz, highHz: axis.first_hz + axis.columns * axis.column_hz };
}

/** Where `hz` falls across the rows, 0 at the low edge and 1 at the high edge (outside: beyond). */
export function fractionOf(hz: number, axis: SpectrumAxis): number {
  const { lowHz, highHz } = bandEdges(axis);
  return (hz - lowHz) / (highHz - lowHz);
}

/** The centre frequency of column `column`. */
export function columnCentreHz(axis: SpectrumAxis, column: number): number {
  return axis.first_hz + (column + 0.5) * axis.column_hz;
}

/**
 * Where a channel's carrier sits on the nominal axis: the radio's LO error
 * moves every carrier by the same ppm (signal feed §3.1, `LoError`). With
 * no LO estimate yet, the nominal frequency.
 */
export function carrierOnAxis(nominalHz: number, loPpm: number | null): number {
  return loPpm === null ? nominalHz : nominalHz + nominalHz * loPpm * PER_MILLION;
}

/**
 * Evenly spaced round frequencies between `lowHz` and `highHz`, at most
 * `maxTicks` of them, the step 1, 2, 2.5 or 5 times a power of ten.
 */
export function niceTicks(lowHz: number, highHz: number, maxTicks: number): number[] {
  const span = highHz - lowHz;
  if (!(span > 0) || maxTicks < 2) return [];
  const rough = span / (maxTicks - 1);
  let power = 10 ** Math.floor(Math.log10(rough));
  let step = 0;
  while (step === 0) {
    step = (TICK_MULTIPLES.map((multiple) => multiple * power).find((candidate) => candidate >= rough) ?? 0);
    power *= 10;
  }
  const ticks: number[] = [];
  for (let tick = Math.ceil(lowHz / step) * step; tick <= highHz + step * 1e-9; tick += step) {
    ticks.push(Math.round(tick * 1e3) / 1e3);
  }
  return ticks;
}

/** Decimals a megahertz label needs to tell ticks `stepHz` apart. */
export function tickDecimals(stepHz: number): number {
  for (let decimals = 0; decimals < MAX_TICK_DECIMALS; decimals += 1) {
    const scaled = (stepHz / 1e6) * 10 ** decimals;
    if (Math.abs(scaled - Math.round(scaled)) < 1e-6) return decimals;
  }
  return MAX_TICK_DECIMALS;
}
