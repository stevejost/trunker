// The loop readouts the inspect panel lists for each modulation, in the
// engine's units (TUNING.md, "Inspect"). Loops a modulation lacks are
// left out rather than shown as dashes.

import type { LoopReadouts, SignalModulation } from "@trunker/protocol";

import { fixed, signed } from "./format.ts";

/** One readout: which field, its label, unit and decimals. */
export type ReadoutSpec = { key: keyof LoopReadouts; label: string; unit: string; digits: number; signed: boolean; title: string };

export const READOUTS: Record<SignalModulation, readonly ReadoutSpec[]> = {
  cqpsk: [
    { key: "afc_offset_hz", label: "AFC offset", unit: "Hz", digits: 1, signed: true, title: "Carrier offset the AFC removes, relative to the receiver's tap" },
    { key: "carrier_residual_hz", label: "Costas residual", unit: "Hz", digits: 1, signed: true, title: "Residual carrier the Costas loop holds" },
    { key: "carrier_hz", label: "Carrier", unit: "Hz", digits: 1, signed: true, title: "AFC plus Costas residual" },
    { key: "timing_detector_rms_pct", label: "Timing detector rms", unit: "%", digits: 2, signed: false, title: "Of a symbol at the detector's slope: mostly its own pattern noise, not jitter" },
    { key: "timing_clipped_pct", label: "Timing clipped", unit: "%", digits: 2, signed: false, title: "Symbols whose timing error hit the clip" },
    { key: "agc_gain_db", label: "AGC gain", unit: "dB", digits: 1, signed: false, title: "Mean AGC gain at the symbols" },
    { key: "symbol_level_db", label: "Symbol level", unit: "dB", digits: 1, signed: true, title: "Mean differential product magnitude against the nominal pulse's" },
  ],
  c4fm: [
    { key: "c4fm_offset_hz", label: "Offset", unit: "Hz", digits: 1, signed: true, title: "Carrier offset from the slicer's centre" },
    { key: "c4fm_deviation_hz", label: "Outer deviation", unit: "Hz", digits: 0, signed: false, title: "From the slicer's thresholds; nominal 1800 Hz" },
  ],
};

/** A readout's value as text, an em dash when the engine sent null. */
export function readoutText(spec: ReadoutSpec, readouts: LoopReadouts | null): string {
  const value = readouts?.[spec.key] ?? null;
  return spec.signed ? signed(value, spec.digits, spec.unit) : fixed(value, spec.digits, spec.unit);
}
