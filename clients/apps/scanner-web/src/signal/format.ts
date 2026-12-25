// Number formatting for the signal screen. Every figure comes from the
// engine; a missing one (null) reads as an em dash, never as 0.

/** What a missing figure reads as. */
export const EM_DASH = "—";

/** True for a number that can be shown. */
export function present(value: number | null | undefined): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

/** The minus sign figures use (U+2212), not the hyphen. */
export const MINUS = "−";

/** `value` with `digits` decimals and an optional unit, or an em dash. */
export function fixed(value: number | null | undefined, digits: number, unit = ""): string {
  if (!present(value)) return EM_DASH;
  return withUnit(decimals(value, digits), unit);
}

/** As `fixed`, with a sign on positive values (offsets, corrections). */
export function signed(value: number | null | undefined, digits: number, unit = ""): string {
  if (!present(value)) return EM_DASH;
  const text = decimals(value, digits);
  return withUnit(value > 0 && Number(value.toFixed(digits)) !== 0 ? `+${text}` : text, unit);
}

/** `value` to `digits` decimals with a true minus; "-0.0" reads as 0.0. */
function decimals(value: number, digits: number): string {
  const text = value.toFixed(digits);
  if (Number(text) === 0) return Math.abs(Number(text)).toFixed(digits);
  return text.replace("-", MINUS);
}

/** A count, or an em dash. */
export function count(value: number | null | undefined): string {
  return present(value) ? Math.round(value).toLocaleString("en-US") : EM_DASH;
}

/** Hz a frequency needs 5 MHz decimals at: a channel on a 6.25 kHz raster (854.75625) is a multiple of it. */
const FIFTH_DECIMAL_HZ = 10;

/**
 * Hertz as megahertz with `digits` decimals; by default 4, or 5 for a
 * channel that needs them (854.75625). A computed frequency (a mirror,
 * a centre) keeps 4.
 */
export function mhz(hz: number | null | undefined, digits?: number): string {
  if (!present(hz)) return EM_DASH;
  if (digits !== undefined) return (hz / 1e6).toFixed(digits);
  const fifth = Number.isInteger(hz / FIFTH_DECIMAL_HZ) && (hz / FIFTH_DECIMAL_HZ) % 10 !== 0;
  return (hz / 1e6).toFixed(fifth ? 5 : 4);
}

/** A byte count in kB, MB or GB. */
export function bytes(value: number): string {
  if (value >= 1e9) return `${(value / 1e9).toFixed(1)} GB`;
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
