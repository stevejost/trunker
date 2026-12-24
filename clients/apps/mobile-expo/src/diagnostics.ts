// Why the sound stopped, when it did: the native log (Diagnostics.java; a
// minute's fields are MinuteReport's) read back in words. The log holds
// times, states and counts: no server, address, token, talkgroup or unit.

/** How often the app reports itself, in ms. */
export const BEAT_MS = 5_000;

/** JavaScript that has not reported for this long was frozen, in ms: several beats. */
const FROZEN_MS = 30_000;

/** The CPU slept when the clock that stops in sleep fell behind by this much in a minute, in ms. */
const SLEPT_MS = 5_000;

/** Connections lost in one run that a change of network or a restarted server explains. */
const FEW_RECONNECTS = 3;

/** One line of the log. */
export type LogEntry = { t: number; e: string } & Record<string, unknown>;

/** The log's lines; a line cut off by a full disk or a killed process is skipped. */
export function parseLog(log: string): LogEntry[] {
  return log.split("\n").flatMap((line) => {
    try {
      const entry: unknown = JSON.parse(line);
      const fields = entry as Partial<LogEntry> | null;
      return typeof fields === "object" && typeof fields?.t === "number" && typeof fields.e === "string" ? [fields as LogEntry] : [];
    } catch {
      return [];
    }
  });
}

/** What the log says about the last time the scanner played, and what to try. */
export function verdict(entries: readonly LogEntry[], ios: boolean): string {
  const from = entries.findLastIndex((entry) => entry.e === "start");
  if (from === -1) return "The scanner has not played since the log began.";
  const after = entries.slice(from + 1);
  const to = after.findIndex((entry) => entry.e === "stop" || entry.e === "app");
  const run = to === -1 ? after : after.slice(0, to);
  const end = to === -1 ? null : (after[to] ?? null);
  const minutes = run.filter((entry) => entry.e === "minute");

  const system = ios ? "iOS" : "Android";
  const battery = ios ? "" : " Allow unrestricted battery use, and look at the phone maker's own battery settings.";

  // The next start of the app says why this one ended.
  if (end?.e === "app") return `${system} ended the app while it played (${String(end["exit"] ?? "no reason given")}).${battery}`;
  if (end?.["why"] === "signed out") return "You were signed out while it played: by Sign out, or because the sign-in provider no longer accepts this device's sign-in. Sign in and start audio again.";
  if (end?.["why"] === "sound failed") return "The device did not let the sound start.";
  if (minutes.some((entry) => number(entry, "sleptMs") > SLEPT_MS)) return `The device slept while the scanner played.${battery}`;
  if (minutes.some((entry) => number(entry, "lateMs") > FROZEN_MS)) return `${system} froze the app while it played.`;
  if (minutes.some((entry) => number(entry, "beatAgeMs") > FROZEN_MS)) return "The scanner was frozen while the app ran on.";
  if (minutes.some((entry) => entry["audio"] !== "running" || number(entry, "samples") === 0)) return "The scanner ran on, but its sound stopped.";
  const lost = number(minutes.at(-1), "reconnects") - number(minutes[0], "reconnects");
  if (lost > FEW_RECONNECTS) return `The scanner and its sound ran on, but the connection was lost ${lost} times.`;
  const why = end === null ? "It is playing now, or was when the log ends." : `It ended with: ${String(end["why"] ?? "")}.`;
  return `No fault in the last ${minutes.length} min of playing. ${why}`;
}

function number(entry: LogEntry | undefined, field: string): number {
  const value = entry?.[field];
  return typeof value === "number" ? value : 0;
}

/** Measures how late the app's timers run, and counts lost connections. */
export class Heart {
  /** Connections lost since the start. */
  reconnects = 0;
  readonly #now: () => number;
  #due: number;
  #wire = "";

  constructor(now: () => number) {
    this.#now = now;
    this.#due = now() + BEAT_MS;
  }

  /** The connection's state changed, or not. */
  wire(state: string): void {
    if (state === "waiting" && this.#wire !== "waiting") this.reconnects += 1;
    this.#wire = state;
  }

  /** How late the beat is whose timer just ran, in ms. */
  beat(): number {
    const now = this.#now();
    const lateMs = Math.max(0, Math.round(now - this.#due));
    this.#due = now + BEAT_MS;
    return lateMs;
  }
}
