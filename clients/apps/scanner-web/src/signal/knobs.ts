// The developer tuning panel's logic: which knobs the inspected channel
// offers, grouped by loop, how a slider maps onto a knob's range, and what
// a refusal means. Knob names, units (in `doc`), ranges and live values
// all come from the engine's `info.knobs`; nothing here invents a knob.

import type { Knob, KnobSet, KnobValue, LoopProfile, SignalRefusal } from "@trunker/protocol";

/** Positions of a knob's slider: coarse enough that one arrow key step changes a three-digit value. */
export const SLIDER_STEPS = 200;

/** Significant digits a real knob's value is sent and shown with. */
const SIGNIFICANT_DIGITS = 3;

/** Values smaller than this (and not 0) are shown in exponent form. */
const EXPONENT_BELOW = 1e-3;

/** Group names of the registry's key prefixes: the loop each knob belongs to. */
const GROUP_LABELS: Record<string, string> = {
  costas: "Carrier loop (Costas)",
  gardner: "Timing loop (Gardner)",
  agc: "AGC",
  afc: "AFC",
  rx_filter: "Receive filter",
  c4fm: "C4FM slicer",
};

/** Knobs of one loop, in the engine's order. */
export type KnobGroup = { key: string; label: string; knobs: Knob[] };

/** The knobs of the inspected receiver's profile; none from a server that cannot tune. */
export function knobsFor(knobs: KnobSet | undefined, profile: LoopProfile): Knob[] {
  return knobs?.[profile] ?? [];
}

/** Knobs grouped by their key's prefix, groups in order of first appearance. */
export function groupKnobs(knobs: readonly Knob[]): KnobGroup[] {
  const groups: KnobGroup[] = [];
  for (const knob of knobs) {
    const key = knob.param.split(".")[0] ?? knob.param;
    let group = groups.find((candidate) => candidate.key === key);
    if (group === undefined) {
      group = { key, label: GROUP_LABELS[key] ?? key, knobs: [] };
      groups.push(group);
    }
    group.knobs.push(knob);
  }
  return groups;
}

/** Whether a knob's slider runs on a log scale: only with a positive minimum. */
function isLog(knob: Knob): boolean {
  return knob.scale === "log" && knob.min > 0;
}

/** A knob value's slider position, 0 to SLIDER_STEPS. */
export function knobToPosition(knob: Knob, value: number): number {
  const clamped = Math.min(knob.max, Math.max(knob.min, value));
  if (knob.max === knob.min) return 0;
  const share = isLog(knob)
    ? Math.log(clamped / knob.min) / Math.log(knob.max / knob.min)
    : (clamped - knob.min) / (knob.max - knob.min);
  return Math.round(share * SLIDER_STEPS);
}

/** The value at a slider position, rounded as the knob takes values. */
export function positionToKnob(knob: Knob, position: number): number {
  const share = Math.min(1, Math.max(0, position / SLIDER_STEPS));
  const value = isLog(knob) ? knob.min * (knob.max / knob.min) ** share : knob.min + share * (knob.max - knob.min);
  return roundKnobValue(knob, value);
}

/**
 * A value as the knob takes it: whole for integers (odd steps are the
 * engine's to refuse), 0 or 1 for flags, three significant digits for
 * reals; always inside the range.
 */
export function roundKnobValue(knob: Knob, value: number): number {
  let rounded: number;
  if (knob.kind === "flag") rounded = value >= 0.5 ? 1 : 0;
  else if (knob.kind === "integer") rounded = Math.round(value);
  else rounded = value === 0 ? 0 : Number(value.toPrecision(SIGNIFICANT_DIGITS));
  return Math.min(knob.max, Math.max(knob.min, rounded));
}

/** A knob value for display. */
export function formatKnobValue(knob: Knob, value: number): string {
  if (knob.kind === "flag") return value >= 0.5 ? "on (1)" : "off (0)";
  if (knob.kind === "integer") return Math.round(value).toLocaleString("en-US");
  if (value !== 0 && Math.abs(value) < EXPONENT_BELOW) return value.toExponential(SIGNIFICANT_DIGITS - 1).replace(/\.?0+e/, "e");
  return String(Number(value.toPrecision(SIGNIFICANT_DIGITS + 1)));
}

/** A knob's value in a session: its override, or the live value. */
export function knobValue(knob: Knob, overrides: readonly KnobValue[]): { value: number; overridden: boolean } {
  const override = overrides.find((candidate) => candidate.param === knob.param);
  return override === undefined ? { value: knob.live, overridden: false } : { value: override.value, overridden: true };
}

/** The tune a refusal answers, for a message that names it. */
export type PendingTune = { param: string; value: number } | null;

/** What a refusal means, in words; `tune` is the request it most likely answers. */
export function refusalText(reason: SignalRefusal | string, tune: PendingTune): string {
  const asked = tune === null ? "That change" : `${tune.param} = ${tune.value}`;
  switch (reason) {
    case "not_enabled":
      return "The signal feed is not enabled on this server.";
    case "busy":
      return "The engine already serves as many signal clients as it allows. Close another signal page, then retry.";
    case "out_of_band":
      return "That frequency is outside the receiver's usable band, so it cannot be inspected. The band feed continues.";
    case "no_inspection":
      return "Inspect a channel first: tuning acts on the inspected channel's shadow receiver.";
    case "unknown_param":
      return `${asked} was refused: this decode's receiver has no such knob.`;
    case "out_of_range":
      return `${asked} was refused: outside the knob's safe range, or inconsistent with the other knobs (filter edges at least 500 Hz apart, timing loop damping at least 0.3, an odd tap count).`;
    case "shadow_busy":
      return "Another client owns the shadow receiver session. Its readouts show here; it can be tuned again once that client resets or leaves.";
    default:
      return `The engine refused the request (${reason}).`;
  }
}
