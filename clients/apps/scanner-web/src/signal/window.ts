// The feed's time windows (signal feed §3.1): their lengths, their
// buttons, and how the notes under the panels name them.

import type { SignalWindow } from "@trunker/protocol";

/** Length of each window in ms of stream time. */
export const WINDOW_MS: Record<SignalWindow, number> = { "30s": 30_000, "5m": 300_000, "1h": 3_600_000 };

/** The window selector's buttons, shortest first. */
export const WINDOWS: readonly { key: SignalWindow; label: string }[] = [
  { key: "30s", label: "30 s" },
  { key: "5m", label: "5 min" },
  { key: "1h", label: "1 h" },
];

/** "the last 5 min", for notes under the panels. */
export function windowPhrase(window: SignalWindow): string {
  return { "30s": "the last 30 s", "5m": "the last 5 min", "1h": "the last hour" }[window];
}
