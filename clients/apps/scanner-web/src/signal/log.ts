// The receiver log: typed receiver events only (signal feed §3.6), no
// unit IDs and nothing from a user's library. The engine sends its backlog
// on each subscribe, so entries seen before a reconnect come again.

import type { LogEntry } from "@trunker/protocol";

import { mhz, signed } from "./format.ts";

/** Entries kept, as the engine's own ring. */
export const LOG_LIMIT = 256;

/** How an entry is coloured. */
export type LogTone = "warning" | "encrypted" | "normal" | "quiet";

function identity(entry: LogEntry): string {
  return [entry.timestamp_ms, entry.stream_ms, entry.kind, entry.frequency_hz ?? "", entry.count ?? ""].join("|");
}

/**
 * `incoming` (oldest first, as sent) merged into `entries` (newest first):
 * repeats dropped, newest first, at most LOG_LIMIT.
 */
export function mergeLog(entries: readonly LogEntry[], incoming: readonly LogEntry[]): LogEntry[] {
  const seen = new Set(entries.map(identity));
  const fresh = incoming.filter((entry) => {
    const key = identity(entry);
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  });
  return [...entries, ...fresh].sort((a, b) => b.timestamp_ms - a.timestamp_ms || b.stream_ms - a.stream_ms).slice(0, LOG_LIMIT);
}

/** The channel an entry names, or "receiver" (a receiver start names the capture centre, not a channel). */
export function logChannel(entry: LogEntry): string {
  return entry.frequency_hz === undefined || entry.kind === "started" ? "receiver" : mhz(entry.frequency_hz);
}

/** An entry in words. */
export function logText(entry: LogEntry): string {
  const times = entry.count !== undefined && entry.count > 1 ? ` (${entry.count} times in 10 s)` : "";
  switch (entry.kind) {
    case "started":
      return "Receiver started";
    case "cc_acquired":
      return "Control channel acquired";
    case "cc_lost":
      return `Control channel lost${times}`;
    case "cc_sync_reset":
      return `Control channel sync reset${times}`;
    case "voice_sync_lost":
      return `Voice sync lost${times}`;
    case "lo_correction": {
      const ppm = entry.ppm === undefined ? "" : `: ${signed(entry.ppm, 3, "ppm")}`;
      return `LO correction updated from the control channel${ppm}`;
    }
    case "encrypted_call": {
      const talkgroup = entry.talkgroup === undefined ? "" : ` on talkgroup ${entry.talkgroup}`;
      const algorithm = entry.algorithm_id === undefined ? "" : ` (algorithm 0x${entry.algorithm_id.toString(16).toUpperCase().padStart(2, "0")})`;
      return `Encrypted call${talkgroup}${algorithm}: labelled, no audio`;
    }
    case "voice_cap":
      return `Voice channel limit reached; a call was not followed${times}`;
    default:
      return String(entry.kind);
  }
}

/** An entry's colour. */
export function logTone(entry: LogEntry): LogTone {
  switch (entry.kind) {
    case "cc_lost":
    case "cc_sync_reset":
    case "voice_sync_lost":
    case "voice_cap":
      return "warning";
    case "encrypted_call":
      return "encrypted";
    case "started":
      return "quiet";
    default:
      return "normal";
  }
}

/** Wall-clock time of an entry, HH:MM:SS local. */
export function logTime(entry: LogEntry): string {
  const time = new Date(entry.timestamp_ms);
  return [time.getHours(), time.getMinutes(), time.getSeconds()].map((part) => String(part).padStart(2, "0")).join(":");
}
