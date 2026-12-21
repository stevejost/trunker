// Display formatting shared by every client, ported from scanner.js (#252).

/** Frequency in hertz as MHz with 4 decimals; a dash when unknown. */
export function formatMHz(hz: number | null): string {
  return hz !== null && Number.isFinite(hz) ? (hz / 1e6).toFixed(4) : "—";
}

/** Duration in ms as m:ss, or h:mm:ss from an hour on. */
export function formatDuration(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const seconds = String(total % 60).padStart(2, "0");
  const minutes = Math.floor(total / 60) % 60;
  const hours = Math.floor(total / 3600);
  return hours > 0 ? `${hours}:${String(minutes).padStart(2, "0")}:${seconds}` : `${minutes}:${seconds}`;
}
