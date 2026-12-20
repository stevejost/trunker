// Number formatting for the signal screen. Every figure comes from the
// engine; a missing one (null) reads as an em dash, never as 0.

/** What a missing figure reads as. */
export const EM_DASH = "—";

/** True for a number that can be shown. */
export function present(value: number | null | undefined): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

/** `value` with `digits` decimals and an optional unit, or an em dash. */
export function fixed(value: number | null | undefined, digits: number, unit = ""): string {
  if (!present(value)) return EM_DASH;
  return withUnit(value.toFixed(digits), unit);
}

/** As `fixed`, with a sign on positive values (offsets, corrections). */
export function signed(value: number | null | undefined, digits: number, unit = ""): string {
  if (!present(value)) return EM_DASH;
  const text = value.toFixed(digits);
  // "-0.0" and "0.0" both read as 0.0, unsigned.
  const zero = Number(text) === 0;
  return withUnit(zero ? Math.abs(Number(text)).toFixed(digits) : value > 0 ? `+${text}` : text.replace("-", "−"), unit);
}

/** A count, or an em dash. */
export function count(value: number | null | undefined): string {
  return present(value) ? Math.round(value).toLocaleString("en-US") : EM_DASH;
}

/** Hertz as megahertz with `digits` decimals (4 shows a 6.25 kHz raster to 0.1 kHz). */
export function mhz(hz: number | null | undefined, digits = 4): string {
  return present(hz) ? (hz / 1e6).toFixed(digits) : EM_DASH;
}

/** A byte count in kB or MB. */
export function bytes(value: number): string {
  if (value >= 1e6) return `${(value / 1e6).toFixed(1)} MB`;
  return `${Math.round(value / 1e3)} kB`;
}

/** A duration in seconds as "45 s", "5 min" or "1 h 2 min". */
export function seconds(value: number): string {
  if (value < 60) return `${Math.round(value)} s`;
  const minutes = Math.round(value / 60);
  if (minutes < 60) return `${minutes} min`;
  const rest = minutes % 60;
  return rest === 0 ? `${Math.floor(minutes / 60)} h` : `${Math.floor(minutes / 60)} h ${rest} min`;
}

function withUnit(text: string, unit: string): string {
  return unit === "" ? text : `${text} ${unit}`;
}
