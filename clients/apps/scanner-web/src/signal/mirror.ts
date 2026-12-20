// The inspected channel's mirror on the waterfall (#214).
//
// A zero-IF tuner's IQ imbalance (SDRplay) puts a faint image of every
// carrier at the same distance on the other side of the centre: a carrier
// drawn at d has its image at 2c − d on the nominal axis, d being the
// carrier where the LO error puts it. A channel transmitting at the
// inspected channel's image can leak into it. (The true alias, o − sign(o)·Fs,
// lands past the opposite band edge and never shows in the rows: signal
// feed §7.) Valid while the hardware LO is the nominal centre.

import type { ChannelRow, SignalInfo, SignalTable } from "@trunker/protocol";

import { bandEdges, carrierOnAxis } from "./axis.ts";

/** Half a 12.5 kHz channel: a carrier this close to the image is on it. */
export const CHANNEL_HALF_WIDTH_HZ = 6_250;

/** The inspected channel's image and whether anything transmits there. */
export type Mirror = {
  /** The image on the nominal axis, in Hz. */
  hz: number;
  /** Whether the image falls inside the spectrum rows. */
  inBand: boolean;
  /** The channel whose carrier sits on the image, if the engine knows one. */
  channel: ChannelRow | null;
  /** True when that channel carries a signal: a receiver runs on it, or the spectrum finds a carrier. */
  busy: boolean;
};

/** The image of a carrier at nominal `nominalHz`. */
export function imageHz(nominalHz: number, centerHz: number, loPpm: number | null): number {
  return 2 * centerHz - carrierOnAxis(nominalHz, loPpm);
}

/** Whether a channel row shows a signal now: a running receiver or a detected carrier. */
export function rowIsOnAir(row: ChannelRow): boolean {
  return row.role === "control" || row.role === "voice" || row.snr_db !== null;
}

/** The mirror of `inspectHz`, from the feed's own figures. */
export function mirrorOf(inspectHz: number, info: SignalInfo, table: SignalTable | null): Mirror {
  const loPpm = table?.receiver.lo_ppm ?? null;
  const hz = imageHz(inspectHz, info.center_hz, loPpm);
  const { lowHz, highHz } = bandEdges(info.spectrum);
  const channel =
    table?.rows.find((row) => Math.abs(carrierOnAxis(row.frequency_hz, loPpm) - hz) <= CHANNEL_HALF_WIDTH_HZ && row.frequency_hz !== inspectHz) ?? null;
  return { hz, inBand: hz >= lowHz && hz <= highHz, channel, busy: channel !== null && rowIsOnAir(channel) };
}
