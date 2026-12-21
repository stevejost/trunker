// The server's investigate buffer (#236) as the scanner sees it, ported
// from scanner.js (#252). Web protocol v1's hello carried
// `investigate: { enabled, window_s }`; trunker-wire's names it per system
// (`systems[].investigate.window_s`, absent when the system has none).

import type { Command, Hello, SystemInfo } from "@trunker/protocol";

/** Whether the scanner's system can save conversations, and how far back (seconds). */
export type InvestigateState = { enabled: boolean; windowSeconds: number };

/** Name shown for a server whose hello names no system (an older server). */
export const UNNAMED_SYSTEM = "P25 system";

/**
 * The system a scanner follows among those a hello lists: the one named
 * `name`, or the first when no name is given. Null when the hello lists
 * none (an older server) or not that one.
 */
export function helloSystem(hello: Hello, name?: string): SystemInfo | null {
  const systems = hello.systems ?? [];
  return (name === undefined ? systems[0] : systems.find((system) => system.name === name)) ?? null;
}

/**
 * The investigate buffer of `system` (see helloSystem): on when it offers
 * one with a positive whole `window_s`. Anything else is off, so an older
 * server, or one run with `--investigate-buffer 0`, disables the feature.
 */
export function parseInvestigate(system: SystemInfo | null | undefined): InvestigateState {
  const info = system && typeof system === "object" ? system.investigate : undefined;
  const window = info && typeof info === "object" && Number.isInteger(info.window_s) ? info.window_s : 0;
  const enabled = window > 0;
  return { enabled, windowSeconds: enabled ? window : 0 };
}

const isId = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;

/**
 * The command asking the server to save the conversation of call `callId`,
 * or null when its buffer is off or the id is not a call id. The server
 * answers this client alone with an `investigate_reply`.
 */
export function investigateRequest(investigate: InvestigateState, callId: unknown): Command | null {
  if (!investigate.enabled || !isId(callId)) return null;
  return { type: "investigate", call_id: callId };
}
