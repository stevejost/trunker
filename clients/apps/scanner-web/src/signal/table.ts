// The channel table's view logic: filters and how a row's role reads.
// Every figure is the engine's; rows carry no unit IDs and nothing from a
// user's library, so a talkgroup reads as its number.

import type { ChannelRow, SignalTable } from "@trunker/protocol";

import { fixed } from "./format.ts";

/** The table's filters, as on the board. */
export type ChannelFilter = "all" | "busy" | "impaired";

/** The "Impaired" filter's threshold, in percent of voice frames. */
export const IMPAIRED_THRESHOLD_PCT = 1;

/** Filter labels, in button order. */
export const CHANNEL_FILTERS: readonly { key: ChannelFilter; label: string }[] = [
  { key: "all", label: "All" },
  { key: "busy", label: "Busy" },
  { key: "impaired", label: `Impaired > ${IMPAIRED_THRESHOLD_PCT}%` },
];

/** Whether a receiver runs on the channel now. */
export function isBusy(row: ChannelRow): boolean {
  return row.role === "control" || row.role === "voice";
}

/** The rows a filter keeps, by frequency. */
export function filterRows(rows: readonly ChannelRow[], filter: ChannelFilter): ChannelRow[] {
  const kept = rows.filter((row) => {
    if (filter === "busy") return isBusy(row);
    if (filter === "impaired") return row.impaired_pct !== null && row.impaired_pct > IMPAIRED_THRESHOLD_PCT;
    return true;
  });
  return kept.sort((a, b) => a.frequency_hz - b.frequency_hz);
}

/** The tag a role shows, and its tone (a colour in the component). */
export type RoleTone = "control" | "alternate" | "voice" | "encrypted" | "idle";

/**
 * How a row's role reads: a short tag and a description. The tag already
 * says voice or idle, so the description is short enough for one line.
 */
export function roleView(row: ChannelRow): { tag: string; tone: RoleTone; text: string } {
  const talkgroup = row.talkgroup === null ? null : `Talkgroup ${row.talkgroup}`;
  const encrypted = row.encrypted ? `encrypted${row.algorithm_id === null ? "" : ` (algorithm 0x${hex(row.algorithm_id)})`}, silent` : null;
  switch (row.role) {
    case "control":
      return { tag: "CC", tone: "control", text: row.tsbk_per_s === undefined ? "Control channel" : `Control channel · ${fixed(row.tsbk_per_s, 1)} TSBK/s` };
    case "alternate_control":
      return { tag: "ALT", tone: "alternate", text: "Alternate control channel" };
    case "voice":
      if (row.encrypted) return { tag: "ENC", tone: "encrypted", text: join([talkgroup ?? "Voice", encrypted]) };
      return { tag: "VOICE", tone: "voice", text: talkgroup ?? "Voice" };
    case "voice_idle":
      return { tag: "IDLE", tone: "idle", text: join([talkgroup === null ? "Idle" : `Last talkgroup ${row.talkgroup}`, encrypted && "encrypted"]) };
    default:
      return { tag: "?", tone: "idle", text: String(row.role) };
  }
}

/** The control channel's row, if the table has one. */
export function controlRow(table: SignalTable | null): ChannelRow | null {
  return table?.rows.find((row) => row.role === "control") ?? null;
}

function hex(value: number): string {
  return value.toString(16).toUpperCase().padStart(2, "0");
}

function join(parts: readonly (string | null)[]): string {
  return parts.filter((part): part is string => part !== null && part !== "").join(" · ");
}
