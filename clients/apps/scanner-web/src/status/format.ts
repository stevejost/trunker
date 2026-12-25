/** A data rate in bits per second as "190 kbps" or "1.2 Mbps"; a dash while it is not known. */
export function bitRate(value: number | null): string {
  if (value === null) return "–";
  return value >= 1e6 ? `${(value / 1e6).toFixed(1)} Mbps` : `${Math.round(value / 1e3)} kbps`;
}
