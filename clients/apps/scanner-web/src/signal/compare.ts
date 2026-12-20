// The shadow receiver against its reference twin (shadow receiver §2.4):
// both started on the same sample with the same seed, the twin with the
// live knobs, so any difference is the knobs'. The engine sends totals
// since the epoch; the rates are derived here.

import type { CompareSide, KnobValue, ShadowCompare, ShadowSession, SignalInspect } from "@trunker/protocol";

import { impairedPercent } from "./frames.ts";
import { count, fixed } from "./format.ts";

/** One line of the comparison: the twin's figure, the shadow's, and whether they differ. */
export type CompareLine = { label: string; reference: string; shadow: string; differs: boolean };

type Figure = { label: string; value: (side: CompareSide, spanS: number) => number | null; text: (value: number | null) => string };

const COMMON: readonly Figure[] = [
  { label: "Acquired after", value: (side) => side.acquired_ms, text: (value) => fixed(value, 0, "ms") },
  { label: "Symbols", value: (side) => side.symbols, text: count },
  { label: "MER", value: (side) => side.mer_db, text: (value) => fixed(value, 1, "dB") },
  { label: "Phase error", value: (side) => side.phase_error_deg, text: (value) => fixed(value, 2, "°") },
  { label: "Sync losses", value: (side) => side.sync_losses, text: count },
];

const CONTROL: readonly Figure[] = [
  { label: "TSBKs", value: (side) => side.tsbks, text: count },
  { label: "TSBKs per second", value: (side, spanS) => (side.tsbks === null || spanS <= 0 ? null : side.tsbks / spanS), text: (value) => fixed(value, 2) },
  { label: "CRC failures", value: (side) => side.crc_failures, text: count },
];

const VOICE: readonly Figure[] = [
  { label: "Frames clean", value: (side) => side.frames?.clean ?? null, text: count },
  { label: "Frames corrected", value: (side) => side.frames?.corrected ?? null, text: count },
  { label: "Frames repeated", value: (side) => side.frames?.repeated ?? null, text: count },
  { label: "Frames muted", value: (side) => side.frames?.muted ?? null, text: count },
  { label: "Frames lost", value: (side) => side.frames?.lost ?? null, text: count },
  { label: "Impaired", value: (side) => (side.frames === null ? null : impairedPercent(side.frames)), text: (value) => fixed(value, 2, "%") },
];

/** The comparison's lines: the common figures, then the control channel's or the voice channel's. */
export function compareLines(compare: ShadowCompare): CompareLine[] {
  const voice = compare.reference.frames !== null || compare.shadow.frames !== null;
  return [...COMMON, ...(voice ? VOICE : CONTROL)].map((figure) => {
    const reference = figure.value(compare.reference, compare.span_s);
    const shadow = figure.value(compare.shadow, compare.span_s);
    return { label: figure.label, reference: figure.text(reference), shadow: figure.text(shadow), differs: reference !== shadow };
  });
}

/** Who holds the session on the inspected channel, and its knobs. */
export type SessionView = { owner: "self" | "other" | "none"; overrides: readonly KnobValue[] };

/**
 * The session as this page sees it: its own (from the engine's `shadow`
 * replies), another client's (an inspect event carries a shadow this page
 * did not open), or none.
 */
export function sessionView(own: ShadowSession | null, inspect: SignalInspect | null, inspectHz: number | null): SessionView {
  if (own !== null && own.active && own.frequency_hz === inspectHz) return { owner: "self", overrides: own.overrides };
  const shadow = inspect?.frequency_hz === inspectHz ? inspect?.shadow : undefined;
  if (shadow !== undefined) return { owner: "other", overrides: shadow.overrides };
  return { owner: "none", overrides: [] };
}
