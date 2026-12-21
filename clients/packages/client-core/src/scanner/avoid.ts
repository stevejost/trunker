// Avoid durations, ported from scanner.js (#252).

/** Local hour at which an "Until tomorrow" avoid ends. */
export const MORNING_HOUR = 6;

const MINUTE_MS = 60 * 1000;

/** One avoid menu choice. `ms` is the duration; null means computed (tomorrow) or forever. */
export type AvoidOption = { key: string; label: string; ms: number | null };

/** Avoid menu choices, in menu order. */
export const AVOID_OPTIONS: readonly AvoidOption[] = [
  { key: "15m", label: "15 minutes", ms: 15 * MINUTE_MS },
  { key: "1h", label: "1 hour", ms: 60 * MINUTE_MS },
  { key: "4h", label: "4 hours", ms: 240 * MINUTE_MS },
  { key: "tomorrow", label: "Until tomorrow", ms: null },
  { key: "always", label: "Always", ms: null },
];

/** The next local MORNING_HOUR:00 strictly after `now`, in epoch ms. */
export function nextMorning(now: number): number {
  const date = new Date(now);
  date.setHours(MORNING_HOUR, 0, 0, 0);
  if (date.getTime() <= now) {
    date.setDate(date.getDate() + 1);
    date.setHours(MORNING_HOUR, 0, 0, 0);
  }
  return date.getTime();
}

/** Expiry time in epoch ms for an avoid choice, or null for Always. Throws on an unknown key. */
export function avoidExpiry(key: string, now: number): number | null {
  if (key === "always") return null;
  if (key === "tomorrow") return nextMorning(now);
  const option = AVOID_OPTIONS.find((candidate) => candidate.key === key);
  if (!option || option.ms === null) throw new Error(`unknown avoid choice: ${key}`);
  return now + option.ms;
}
