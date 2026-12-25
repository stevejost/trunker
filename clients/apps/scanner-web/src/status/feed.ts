// The gateway's status, asked for every few seconds while the Status
// screen shows. The server only counts up; the rates are made here, from
// the last half minute of answers. The last day comes from the server too,
// once a minute. Nothing is kept once the screen closes.

import type { Timers } from "@trunker/client-core";
import type { ConnectionStatus, GatewayHistory, GatewayStatus } from "@trunker/protocol";

import { samplesOf } from "./history.ts";
import type { Point } from "./history.ts";

/** How often the server is asked, in ms. */
export const ASK_MS = 5_000;

/** Rates are averaged over at most this long, in ms: calls come and go within seconds. */
export const RATE_WINDOW_MS = 30_000;

/** Every how many times the history is asked for too: once a minute, as it grows. */
export const HISTORY_ASKS = 12;

export type StatusFeedOptions = {
  /** Ask the server, if it can be asked now. */
  send: (command: "gateway_status_get" | "gateway_history_get") => void;
  /** The local clock, in epoch ms. */
  now: () => number;
  onChange: () => void;
  timers?: Timers;
};

const SYSTEM_TIMERS: Timers = {
  set: (callback, ms) => setTimeout(callback, ms),
  clear: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
};

/** Bits per second, from bytes counted over `ms`; null when that says nothing. */
function rate(bytes: number, ms: number): number | null {
  return ms > 0 && bytes >= 0 ? (bytes * 8_000) / ms : null;
}

export class StatusFeed {
  /** The server has no status to give: it is too old, or the user is no admin. */
  unsupported = false;
  /** The answers of the last RATE_WINDOW_MS, oldest first. */
  #answers: GatewayStatus[] = [];
  #timer: unknown = null;
  /** The last day's samples, oldest first; null before the server's answer. */
  samples: readonly Point[] | null = null;
  /** Times the server was asked since that answer. */
  #asked = 0;
  readonly #options: StatusFeedOptions;
  readonly #timers: Timers;

  constructor(options: StatusFeedOptions) {
    this.#options = options;
    this.#timers = options.timers ?? SYSTEM_TIMERS;
  }

  /** The last answer; null before the first. */
  get latest(): GatewayStatus | null {
    return this.#answers.at(-1) ?? null;
  }

  start(): void {
    this.stop();
    this.#ask();
  }

  stop(): void {
    if (this.#timer !== null) this.#timers.clear(this.#timer);
    this.#timer = null;
    this.#answers = [];
    this.samples = null;
    this.unsupported = false;
  }

  /** The server's answer; null when it has none to give. */
  take(status: GatewayStatus | null): void {
    if (this.#timer === null) return; // the screen closed meanwhile
    this.unsupported = status === null;
    if (status === null) this.#answers = [];
    else {
      const since = status.uptime_ms - RATE_WINDOW_MS;
      // A server that runs for less long than before was restarted.
      if (status.uptime_ms < (this.latest?.uptime_ms ?? 0)) this.samples = null;
      this.#answers = [...this.#answers.filter((old) => old.uptime_ms >= since && old.uptime_ms < status.uptime_ms), status];
    }
    this.#options.onChange();
  }

  /** The server's answer about the last day. */
  takeHistory(history: GatewayHistory): void {
    if (this.#timer === null) return;
    this.samples = samplesOf(history, this.#options.now() - history.age_ms);
    this.#asked = 0;
    this.#options.onChange();
  }

  /** What the server sends to everyone, in bits per second; null until it is known. */
  get sentRate(): number | null {
    return this.#rate((status) => status.sent_bytes);
  }

  /** What the server gets from the receiver, in bits per second; null until it is known, or without one. */
  get receivedRate(): number | null {
    return this.#rate((status) => status.engine?.received_bytes ?? null);
  }

  /** What one connection is sent, in bits per second. */
  connectionRate(connection: ConnectionStatus): number | null {
    const old = this.#answers[0]?.connections.find(({ id }) => id === connection.id);
    const { latest } = this;
    // Not there at first: it began at nothing, within the window.
    if (old === undefined) return rate(connection.sent_bytes, connection.connected_ms);
    if (latest === null || this.#answers.length < 2) return null;
    return rate(connection.sent_bytes - old.sent_bytes, connection.connected_ms - old.connected_ms);
  }

  #rate(count: (status: GatewayStatus) => number | null): number | null {
    const [first] = this.#answers;
    const { latest } = this;
    if (first === undefined || latest === null) return null;
    const [from, to] = [count(first), count(latest)];
    return from === null || to === null ? null : rate(to - from, latest.uptime_ms - first.uptime_ms);
  }

  #ask(): void {
    this.#options.send("gateway_status_get");
    if (this.samples === null || this.#asked >= HISTORY_ASKS) this.#options.send("gateway_history_get");
    this.#asked += 1;
    this.#timer = this.#timers.set(() => this.#ask(), ASK_MS);
  }
}
